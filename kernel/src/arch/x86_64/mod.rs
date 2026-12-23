//! x86_64 architecture implementation.

pub mod ap_trampoline;
pub mod apic;
pub(crate) mod boot_policy;
pub mod cpu;
pub mod fpu;
pub mod gdt;
pub mod idt;
pub mod ioapic;
pub mod iommu;
mod nx_policy;
pub mod pci;
pub mod serial;
pub mod smp;

use super::{Architecture, KernelCtx, UserEntry};
use core::arch::asm;
use core::sync::atomic::{AtomicU64, Ordering};

/// The kernel PML4 physical address (set during paging init).
static KERNEL_PML4: AtomicU64 = AtomicU64::new(0);

/// The GDT (statically allocated).
static mut GDT: gdt::Gdt = gdt::Gdt::empty();

// `aios_syscall_dispatch` (defined in syscall.rs) is called by symbol name
// from the syscall entry assembly below, so it needs no Rust declaration:
// nothing in Rust code takes its address, and the linker resolves the symbol.
extern "C" {
    /// Restore a saved kernel context. `(ctx, code, cr3) -> !`.
    fn aios_resume_kernel(ctx: *const KernelCtx, code: u64, cr3: u64) -> !;
    /// Enter Ring 3. `(ctx, entry) -> u64`, the exit code the process reported.
    fn aios_jump_user(ctx: *mut KernelCtx, entry: *const UserEntry) -> u64;
}

// Syscall entry assembly — uses global_asm for correct SYSCALL/SYSRET.
//
// SYSCALL entry state (Intel SDM Vol 2, SYSCALL):
//   RCX = user RIP (return address)    R11 = user RFLAGS
//   RAX = syscall number               RDI/RSI/RDX/R10/R8/R9 = arguments
//   RSP = the user stack — SYSCALL does *not* switch stacks, so the user RSP
//         must be saved here before switching to a kernel stack.
//   Interrupts are off (IA32_FMASK clears IF and TF).
//
// Invariants enforced below:
// - No general register is written before it has been pushed. The user RSP is
//   stashed and the kernel stack is loaded with GS-relative memory operands,
//   which need no scratch register. (An earlier revision fetched the CpuLocal
//   pointer with `rdmsr`, which destroys RAX, RCX, RDX and R12: RCX is the
//   user return RIP and RAX the syscall number, so SYSRETQ returned to the MSR
//   number 0xC0000101 and the dispatcher saw a garbage operation.)
// - R9 is argument a5; it is never the user RSP.
// - The frame is built on the per-CPU syscall stack, never on the user stack.
// - DF is cleared before any kernel copy runs.
// - SYSRETQ runs only when the return RIP and RSP are canonical userspace
//   addresses and the user-controlled flags are sanitized; an unsafe frame
//   terminates the process instead of resuming it.
core::arch::global_asm!(
    r#"
    .text
    .global syscall_entry
    .align 16

syscall_entry:
    swapgs                          # GS.base = this CPU's CpuLocal

    # Record that GS is now the kernel CpuLocal. Paths that abandon the
    # epilogue (SYS_EXIT, a rejected return, a fault while copying user
    # memory) read this to restore the balance.
    mov qword ptr gs:[{in_syscall_off}], 1

    # Save the user RSP and switch to this CPU's syscall stack. Both are single
    # instructions with GS-relative memory operands, so nothing is clobbered
    # before it is saved.
    mov gs:[{user_rsp_off}], rsp
    mov rsp, gs:[{rstack_off}]

    # Refuse to run on an unusable stack instead of corrupting memory below it.
    test rsp, rsp
    jz .syscall_no_stack

    cld                             # a user-set DF must not affect kernel copies

    # Re-enable interrupts for the body of the syscall. SYSCALL cleared IF on
    # entry (IA32_FMASK), which would make every syscall an uninterruptible
    # region: a long syscall could delay the timer indefinitely and a Stage A2
    # scheduler could never preempt inside one.
    #
    # This is safe *because* of how the IRQ path is built:
    #   - every IRQ gate runs on IST1, so an interrupt never pushes onto the
    #     syscall stack being built below, nor onto a user RSP;
    #   - the IRQ path never executes `swapgs` and never dereferences GS, so the
    #     in-window GS state (kernel CpuLocal) and the `in_syscall` flag are
    #     undisturbed — see `apic_irq_dispatch`.
    # GS has already been exchanged in and the kernel stack is loaded, so the
    # window is consistent before the first interrupt can land.
    sti

    # Save all 15 GPRs in SyscallFrame layout order: rax at offset 0, r15 at
    # offset 112 (the last push lands at the lowest address).
    push r15
    push r14
    push r13
    push r12
    push rbp
    push rbx
    push r9
    push r8
    push r10
    push rdx
    push rsi
    push rdi
    push r11
    push rcx
    push rax

    # 15 pushes = 120 bytes (8 mod 16). sub 40 aligns RSP to 16 and reserves
    # the 32-byte Microsoft x64 shadow space; the frame starts at [rsp + 40].
    sub rsp, 40
    lea rcx, [rsp + 40]             # arg1 (RCX) = &SyscallFrame
    call aios_syscall_dispatch

    # Return value goes into the frame's rax slot so `pop rax` yields it.
    add rsp, 40
    mov [rsp], rax

    # ---- return validation --------------------------------------------------
    #
    # Done *before* the pops, and deliberately so. SYSRETQ reloads only RIP
    # (from RCX), RFLAGS (from R11), CS and SS: every other register it hands
    # back to userspace is whatever the pops below restore. A register written
    # after the pops is therefore handed straight back to the caller, which is
    # exactly what the previous revision did — it used R8 as scratch for the
    # two range checks and returned from every syscall with R8 holding the
    # user RSP.
    #
    # Here, by contrast, every GPR is still a kernel-side value that the pops
    # are about to overwrite from the frame, so all of them are fair game.
    #
    # The frame slots are: [rsp+0] rax (return value), [rsp+8] rcx (user RIP),
    # [rsp+16] r11 (user RFLAGS).

    # Reject a kernel-space or non-canonical return RIP: bits 63:47 must be
    # zero for a userspace address under 4-level paging.
    mov r8, [rsp + 8]
    shr r8, 47
    test r8, r8
    jnz .syscall_reject_return

    # The same check for the user RSP saved on entry.
    mov r8, gs:[{user_rsp_off}]
    shr r8, 47
    test r8, r8
    jnz .syscall_reject_return

    # Sanitize user-controlled flags in the saved RFLAGS slot: drop IOPL
    # (13:12), NT (14) and RF (16).
    and qword ptr [rsp + 16], 0xfffffffffffe8fff

    # Restore in exact reverse order of the pushes above. From here on no GPR
    # may be touched: the only thing left is the SYSRETQ itself.
    pop rax
    pop rcx
    pop r11
    pop rdi
    pop rsi
    pop rdx
    pop r10
    pop r8
    pop r9
    pop rbx
    pop rbp
    pop r12
    pop r13
    pop r14
    pop r15

    mov qword ptr gs:[{in_syscall_off}], 0
    mov rsp, gs:[{user_rsp_off}]
    swapgs
    sysretq

.syscall_reject_return:
    # Unsafe return frame: SYSRETQ or IRETQ would fault in kernel mode, so
    # terminate the faulting process instead. Leave `in_syscall` set: the Rust
    # handler uses it to undo the swapgs before abandoning the window.
    # RSP still points at the frame, so the rejected RIP is its rcx slot.
    # Never returns.
    mov rcx, [rsp + 8]
    mov rsp, gs:[{rstack_off}]
    call aios_syscall_reject_return
    hlt
    jmp .syscall_reject_return

.syscall_no_stack:
    hlt
    jmp .syscall_no_stack
"#,
    user_rsp_off = const core::mem::offset_of!(crate::percpu::CpuLocal, user_rsp),
    rstack_off = const core::mem::offset_of!(crate::percpu::CpuLocal, syscall_rstack),
    in_syscall_off = const core::mem::offset_of!(crate::percpu::CpuLocal, in_syscall),
);

/// SYSRET's selector base, i.e. the value that belongs in `IA32_STAR[63:48]`.
///
/// SYSRET loads `CS = STAR[63:48] + 16` and `SS = STAR[63:48] + 8`
/// (Intel SDM Vol 2, SYSRET), so the base is `USER_DS - 8` — equivalently
/// `USER_CS - 16`. The GDT deliberately places `USER_DS` (0x1B) immediately
/// before `USER_CS` (0x23) for exactly this reason.
const SYSRET_SEL_BASE: u64 = (gdt::USER_DS - 8) as u64;

/// Verify the syscall MSRs match what the entry path and the GDT require.
///
/// Runs at the end of `init_syscall`. A mismatch is reported at boot rather
/// than surfacing later as a corrupted first syscall or a bad SYSRET, which is
/// far harder to diagnose.
///
/// Keep this deliberately stack-lean: `init_syscall` runs on the early boot
/// stack before `load_cr3`, and `kprintln!` allocates its format buffer on the
/// stack. Several simultaneous formatted calls here overflowed that stack and
/// corrupted the first process exit, so the result is reported as a single
/// line with a bitmask instead of one message per check.
fn verify_syscall_msrs(entry: u64) {
    const IA32_EFER: u32 = 0xC0000080;
    const IA32_STAR: u32 = 0xC0000081;
    const IA32_LSTAR: u32 = 0xC0000082;
    const IA32_FMASK: u32 = 0xC0000084;

    // Failure bits, reported as one mask.
    const BAD_EFER_SCE: u32 = 1 << 0;
    const BAD_LSTAR: u32 = 1 << 1;
    const BAD_SYSRET_SEL: u32 = 1 << 2;
    const BAD_SYSCALL_SEL: u32 = 1 << 3;
    const BAD_FMASK: u32 = 1 << 4;

    const EFER_SCE: u64 = 1 << 0;
    const RFLAGS_IF: u64 = 1 << 9;
    const RFLAGS_TF: u64 = 1 << 8;

    unsafe fn read_msr(msr: u32) -> u64 {
        let lo: u32;
        let hi: u32;
        // SAFETY: reading a fixed architectural MSR number into two u32 halves.
        unsafe {
            asm!(
                "rdmsr",
                in("ecx") msr,
                out("eax") lo,
                out("edx") hi,
                options(nomem, nostack)
            );
        }
        ((hi as u64) << 32) | (lo as u64)
    }

    unsafe {
        let efer = read_msr(IA32_EFER);
        let star = read_msr(IA32_STAR);
        let lstar = read_msr(IA32_LSTAR);
        let fmask = read_msr(IA32_FMASK);

        // Decode STAR the way the hardware does (Intel SDM Vol 2):
        //   SYSCALL: CS = STAR[47:32] & 0xFFFC,  SS = STAR[47:32] + 8
        //   SYSRET:  CS = STAR[63:48] + 16,      SS = STAR[63:48] + 8
        // Reading the raw halves instead — as this did before — reports the
        // two bases as if they were the selectors, which lets a swapped or
        // off-by-16 STAR verify clean.
        let syscall_base = (star >> 32) & 0xFFFF;
        let sysret_base = (star >> 48) & 0xFFFF;
        let syscall_cs = syscall_base & 0xFFFC;
        let syscall_ss = syscall_base + 8;
        let sysret_cs = sysret_base + 16;
        let sysret_ss = sysret_base + 8;

        let mut bad = 0u32;
        if efer & EFER_SCE == 0 {
            bad |= BAD_EFER_SCE;
        }
        if lstar != entry {
            bad |= BAD_LSTAR;
        }
        if sysret_cs != gdt::USER_CS as u64 || sysret_ss != gdt::USER_DS as u64 {
            bad |= BAD_SYSRET_SEL;
        }
        if syscall_cs != gdt::KERNEL_CS as u64 || syscall_ss != gdt::KERNEL_DS as u64 {
            bad |= BAD_SYSCALL_SEL;
        }
        if fmask & (RFLAGS_IF | RFLAGS_TF) != (RFLAGS_IF | RFLAGS_TF) {
            bad |= BAD_FMASK;
        }

        if bad == 0 {
            crate::kprintln!(
                "syscall msr: verified LSTAR=0x{:x} FMASK=0x{:x}",
                lstar,
                fmask
            );
        } else {
            crate::kprintln!("syscall msr: VERIFICATION FAILED mask=0x{:x}", bad);
        }
    }
}

/// The BSP's IST1 stack top, as installed in the static GDT's TSS.
///
/// Every IRQ gate uses IST index 1, so interrupt delivery never touches the
/// interrupted stack — but it does depend on this value being non-zero. The
/// bring-up code checks it before enabling interrupts rather than discovering
/// the omission as a double fault on the first timer tick.
pub fn bsp_ist1() -> u64 {
    // SAFETY: `GDT` is a mutable static owned by this module and the BSP is the
    // only CPU that ever runs before SMP bring-up installs per-CPU GDTs.
    unsafe {
        (*core::ptr::addr_of_mut!(GDT))
            .tss()
            .map(|t| t.ist1)
            .unwrap_or(0)
    }
}

/// IST2 top of the BSP's static boot TSS, or 0 when no IST2 was installed.
pub fn bsp_ist2() -> u64 {
    // SAFETY: `GDT` is a mutable static owned by this module and the BSP is the
    // only CPU that ever runs before SMP bring-up installs per-CPU GDTs.
    unsafe {
        (*core::ptr::addr_of_mut!(GDT))
            .tss()
            .map(|t| t.ist2)
            .unwrap_or(0)
    }
}

/// Pages for the BSP's dedicated early double-fault (`#DF`, IST3) stack.
/// Sized to 4 pages (16 KiB) for `ExceptionFrame`, `logger::emit_fatal`, and
/// `graphics::paint_fatal_exception` without resizing `IST1` or `IST2`.
const BSP_DF_IST_PAGES: u64 = 4;

/// Raw-serial refusal emitted if the BSP `#DF` IST3 stack cannot be installed.
const BSP_DF_IST_REFUSAL: &[u8] =
    b"[BOOT] ERROR: BSP double-fault IST3 stack allocation failed; halting\n";

/// IST3 top of the BSP's static boot TSS (early `#DF`), or 0 when absent.
pub fn bsp_ist3() -> u64 {
    // SAFETY: `GDT` is a mutable static owned by this module and the BSP is the
    // only CPU that ever runs before SMP bring-up installs per-CPU GDTs.
    unsafe {
        (*core::ptr::addr_of_mut!(GDT))
            .tss()
            .map(|t| t.ist3)
            .unwrap_or(0)
    }
}

pub struct X8664;

impl X8664 {
    /// Stop this CPU by making every interrupt unroutable and let the resulting
    /// triple fault end the run. QEMU is launched with `-no-reboot`
    /// (xtask/src/qemu.rs:373), so the fault reads as the guest exiting on its
    /// own. A console reaches it from the `reboot` and `shutdown` arms
    /// (`kernel/src/shell.rs:226` and `kernel/src/shell.rs:230`, the only two
    /// callers); the boot suite no longer exits, so only an operator ends it.
    ///
    /// `shutdown()` and `reboot()` share this because their old bodies were
    /// byte-identical. Under `-no-reboot` a guest has no way to ask for a real
    /// restart, so `reboot()` was never one; whether it should be is a contract
    /// question for `arch::Architecture`, not something this change decides.
    ///
    /// Private and inherent rather than a new member of `arch::Architecture`:
    /// the trait's two entry points are the contract, and this is one
    /// implementation's way of keeping them from drifting apart again.
    ///
    /// The IDTR goes through `load_idt`, the path that installs the real IDT, so
    /// its zeros are this function's own. The previous form was
    /// `xor ax, ax; lidt [rsp - 2]`, which stores nothing: LIDT takes two bytes
    /// of limit and eight of base from whatever sat below the stack pointer. A
    /// `-d int` trace of a clean boot showed the result --
    /// `IDT= 000000001d97b9b9 00000000` on the minimal profile at 9e69728 and
    /// `IDT= 00000001400789b9 00000000` on smp8 at 1604079, against
    /// `IDT= 000000001da55df0 00000fff` on every healthy tick of the same boot.
    /// A live kernel address as the base of a "null" descriptor, and a different
    /// one per profile: limit 0 held by coincidence of stack content, and a
    /// non-zero happenstance would route `int 0` into a live gate and leave the
    /// guest running until the harness's inactivity deadline fired.
    fn power_off() -> ! {
        Self::load_idt(0, 0);
        // SAFETY: `int 0` is the interrupt this function exists to make
        // unroutable. Vector 0's descriptor spans bytes 0..8 of an IDT whose
        // limit is 0, so its delivery is beyond the limit and raises #GP(0);
        // #GP's vector 13 is beyond the limit too, which raises #DF; #DF's
        // vector 8 is beyond the limit as well, and an undeliverable double
        // fault is the triple fault. No `nomem`/`nostack`: this block reads its
        // descriptor from memory, and fault delivery writes to the stack on its
        // way down. The block may fall through only if the fault did not
        // happen, so the spin loop below stays reachable and this stays `-> !`.
        unsafe {
            asm!("int 0");
        }
        loop {
            core::hint::spin_loop();
        }
    }
}

/// Establish BSP no-execute enforcement before constructing or loading NX mappings.
/// Failures return fixed raw-serial diagnostics; no formatting or allocation is used.
pub fn enable_bsp_nx() -> Result<(), &'static [u8]> {
    const IA32_EFER: u32 = 0xC000_0080;
    let max_extended_leaf = cpu::max_extended_leaf();
    let extended_edx = if max_extended_leaf >= 0x8000_0001 {
        cpu::cpuid(0x8000_0001, 0).edx
    } else {
        0
    };
    let (lo, hi): (u32, u32);
    // SAFETY: EFER exists in the x86-64 execution environment, including on
    // CPUs without NX. No NX bit is written until the feature policy admits it.
    unsafe {
        asm!(
            "rdmsr",
            in("ecx") IA32_EFER,
            out("eax") lo,
            out("edx") hi,
            options(nomem, nostack)
        );
    }
    let current = ((hi as u64) << 32) | lo as u64;
    let Some(enabled) = nx_policy::efer_with_nxe(max_extended_leaf, extended_edx, current) else {
        return Err(b"[BOOT] ERROR: CPU lacks NX; refusing NX page tables\n");
    };
    // SAFETY: CPUID admitted NX; preserve all EFER bits and set only NXE.
    unsafe {
        asm!(
            "wrmsr",
            in("ecx") IA32_EFER,
            in("eax") enabled as u32,
            in("edx") (enabled >> 32) as u32,
            options(nostack)
        );
    }
    // Read the architectural MSR again; a requested bit is not proof it stuck.
    if !crate::mm::vmm::nx_enabled() {
        return Err(b"[BOOT] ERROR: EFER.NXE readback failed; refusing NX page tables\n");
    }
    Ok(())
}

impl Architecture for X8664 {
    fn name() -> &'static str {
        "x86_64"
    }

    fn initialize() {
        serial::init();
    }

    fn serial_read_byte() -> Option<u8> {
        serial::read_byte()
    }

    fn serial_write(what: &str) {
        serial::write_str(what);
    }

    fn serial_write_byte(byte: u8) {
        crate::logger::emit_bytes(&[byte]);
    }

    fn shutdown() -> ! {
        Self::power_off()
    }

    fn reboot() -> ! {
        Self::power_off()
    }

    fn init_gdt(kernel_stack_top: u64) {
        unsafe {
            // Close the interrupt window before it opens.
            //
            // UEFI hands control over with IF=1. This function swaps the
            // firmware GDT for ours, but the IDT is not swapped until
            // `init_idt` runs afterwards. Between the two, an interrupt is
            // dispatched through the *firmware* IDT, whose gates name a code
            // selector (0x38) that our GDT does not define — 0x38 lands on the
            // first byte of the TSS, not on a descriptor. The CPU raises
            // #GP(0x38); it is delivered through the same broken IDT, so it
            // escalates to #DF and then to a triple fault. Nothing prints: our
            // exception handlers are not installed yet, and QEMU's
            // `-no-reboot` turns the reset into exit code 0, so the harness
            // records a clean exit with zero test results.
            //
            // Traced on smp8 with `AIOS_QEMU_DEBUG` (2026-09-05):
            //   Servicing hardware INT=0x20
            //   v=0d e=0038 ... CS=0008 GDT=0x1400e9958 IDT=0x7ee92018 RFL=0x206
            //   check_exception old: 0xffffffff new 0xd
            //   check_exception old: 0xd new 0xd
            //   v=08 e=0000                                  <- #DF
            //   check_exception old: 0x8 new 0xd
            //   Triple fault
            //
            // Interrupts stay off from here until the kernel enables them
            // deliberately (the scheduler's `sti`); nothing in between runs
            // with them expected on.
            core::arch::asm!("cli", options(nomem, nostack));
            let gdt = &mut *core::ptr::addr_of_mut!(GDT);
            if let Some(tss) = gdt.tss() {
                tss.set_kernel_stack(kernel_stack_top);
                // Reserve an image-free IST1 stack so BSP IRQ handlers (timer /
                // I/O APIC test) never run on the firmware stack, which QEMU may
                // place overlapping the loaded image's .text.
                const BSP_IST_PAGES: u64 = 2;
                if let Some(bottom) = crate::mm::alloc_frame_range(BSP_IST_PAGES) {
                    tss.set_ist1(bottom.start + BSP_IST_PAGES * crate::mm::PAGE_SIZE);
                } else {
                    crate::halt_post_exit(boot_policy::Refusal::BspIst1.message());
                }
                // IST2 backs the exception gates (they run as interrupt gates
                // on IST2 so a Ring-3 fault never builds its frame over the
                // suspended scheduler-loop stack). The BSP keeps the static
                // boot TSS, so it needs its own IST2 here or the first user
                // fault on the BSP loads a zero IST2 and triple-faults.
                if let Some(bottom) = crate::mm::alloc_frame_range(BSP_IST_PAGES) {
                    tss.set_ist2(bottom.start + BSP_IST_PAGES * crate::mm::PAGE_SIZE);
                } else {
                    crate::halt_post_exit(boot_policy::Refusal::BspIst2.message());
                }
                // Dedicated IST3 stack for `#DF` (vector 8) on the early boot
                // IDT so a stack overflow or `#DF` between `arch::init_idt` and
                // `smp::setup_shared_idt` switches onto a known-good stack
                // instead of triple-faulting. Allocated before `gdt.load()` and
                // before `init_idt` installs the `#DF` gate; `IST1`/`IST2` stay
                // unchanged.
                if let Some(top) = crate::mm::alloc_frame_range(BSP_DF_IST_PAGES)
                    .and_then(|bottom| {
                        bottom.start.checked_add(BSP_DF_IST_PAGES * crate::mm::PAGE_SIZE)
                    })
                    .filter(|&top| top != 0)
                {
                    tss.ist3 = top;
                } else {
                    crate::halt_post_exit(BSP_DF_IST_REFUSAL);
                }
            } else {
                crate::halt_post_exit(boot_policy::Refusal::BspTss.message());
            }
            // TSS is embedded at the end of the GDT struct; its base address
            // must point to the actual TSS data, not the start of the GDT.
            let tss_addr = core::ptr::addr_of!(GDT) as *const () as u64
                + core::mem::offset_of!(gdt::Gdt, tss) as u64;
            gdt.set_tss_base(tss_addr);
            gdt.load();
            // Reload kernel data segments after loading our GDT.
            gdt::reload_kernel_segments();

            // Gate 5C diagnostics: dump the 16 TSS-descriptor bytes as the CPU
            // will read them, plus the TSS address the descriptor must encode.
            // A wrong byte order here puts a non-canonical base in TR and every
            // IST delivery then #GP(0)s during the push. Bytes 8..12 are the
            // base's bits 63:32 and must read 01 00 00 00 for an address in
            // the low 4 GiB..64 GiB range.
            let desc_bytes =
                core::slice::from_raw_parts((core::ptr::addr_of!(GDT) as *const u8).add(40), 16);
            crate::kprintln!(
                "gdt: tss desc @0x{:x} = {:02x?} (tss_addr=0x{:x})",
                (core::ptr::addr_of!(GDT) as *const u8 as u64) + 40,
                desc_bytes,
                tss_addr
            );
        }
        KERNEL_PML4.store(crate::mm::kernel_pml4(), Ordering::SeqCst);
    }

    fn load_idt(idt_base: u64, idt_limit: u16) {
        let desc = idt::IdtDescriptor {
            limit: idt_limit,
            base: idt_base,
        };
        unsafe {
            asm!(
                "lidt [{}]",
                in(reg) &desc as *const idt::IdtDescriptor,
                options(nostack)
            );
        }
    }

    fn init_idt() {
        use idt::Idt;
        static mut IDT: Idt = Idt::empty();
        let handler = idt::exception_common_addr();
        unsafe {
            core::arch::asm!("cli", options(nomem, nostack));
            // Refuse to install a `#DF` IST3 gate without a live IST3 stack:
            // delivering `#DF` through a zero TSS.ist3 would triple-fault.
            if bsp_ist3() == 0 {
                crate::halt_post_exit(BSP_DF_IST_REFUSAL);
            }
            for vector in 0..32u8 {
                let offset = vector as usize * 16;
                let stub_addr = core::ptr::addr_of_mut!(idt::STUBS).cast::<u8>().add(offset) as u64;
                let stub_bytes = idt::make_exception_stub(vector, stub_addr, handler);
                crate::kprintln!(
                    "IDT[{}]: stub=0x{:x} handler=0x{:x} bytes={:02x?}",
                    vector,
                    stub_addr,
                    handler,
                    &stub_bytes[..]
                );
                core::ptr::copy_nonoverlapping(
                    stub_bytes.as_ptr(),
                    core::ptr::addr_of_mut!(idt::STUBS).cast::<u8>().add(offset),
                    16,
                );
                (*core::ptr::addr_of_mut!(IDT)).set_boot_exception(
                    vector,
                    stub_addr,
                    gdt::KERNEL_CS,
                );
            }
            let base = &raw const IDT as *const Idt as u64;
            let limit = (core::mem::size_of::<Idt>() - 1) as u16;
            crate::kprintln!("IDT: base=0x{:x} limit={}", base, limit);
            Self::load_idt(base, limit);
        }
    }

    fn enable_interrupts() {
        unsafe {
            asm!("sti", options(nomem, nostack));
        }
    }

    fn disable_interrupts() {
        unsafe {
            asm!("cli", options(nomem, nostack));
        }
    }

    fn halt() {
        unsafe {
            asm!("hlt", options(nomem, nostack));
        }
    }

    fn init_syscall(entry: u64) {
        const IA32_EFER: u32 = 0xC0000080;
        const EFER_SCE: u64 = 1 << 0;
        const IA32_STAR: u32 = 0xC0000081;
        const IA32_LSTAR: u32 = 0xC0000082;
        const IA32_FMASK: u32 = 0xC0000084;
        const IA32_KERNEL_GS_BASE: u32 = 0xC0000102;
        const IA32_GS_BASE: u32 = 0xC0000101;
        const RFLAGS_IF: u64 = 1 << 9;
        const RFLAGS_TF: u64 = 1 << 8;

        unsafe {
            // Read and set EFER.SCE.
            let efer: u64;
            asm!("rdmsr", in("ecx") IA32_EFER, out("eax") efer, out("edx") _, options(nomem, nostack));
            asm!(
                "wrmsr",
                in("ecx") IA32_EFER,
                in("eax") (efer | EFER_SCE) as u32,
                in("edx") ((efer | EFER_SCE) >> 32) as u32,
                options(nomem, nostack)
            );

            // IA32_STAR layout (Intel SDM Vol 2, SYSCALL/SYSRET):
            //   Bits 47:32: SYSCALL's selector base — CS = base & 0xFFFC,
            //               SS = base + 8.  Must be KERNEL_CS (0x08) so the
            //               entry lands in a DPL-0 *code* segment with
            //               KERNEL_DS (0x10) as SS.
            //   Bits 63:48: SYSRET's selector base — CS = base + 16,
            //               SS = base + 8.  Must be USER_DS - 8 so the return
            //               lands in USER_CS (0x23) with USER_DS (0x1B).
            //   Bits 31:0:  unused by the hardware.
            //
            // The previous value swapped the two bases, so SYSCALL loaded
            // KERNEL_DS — a *data* descriptor — into CS and SYSRET loaded
            // USER_DS into CS with KERNEL_DS as SS. QEMU/TCG tolerates a data
            // segment in CS; silicon raises #GP on the descriptor-type check.
            let star: u64 = (SYSRET_SEL_BASE << 48) | ((gdt::KERNEL_CS as u64) << 32);

            asm!("wrmsr", in("ecx") IA32_STAR, in("eax") (star & 0xFFFFFFFF) as u32, in("edx") (star >> 32) as u32, options(nomem, nostack));
            asm!("wrmsr", in("ecx") IA32_LSTAR, in("eax") entry as u32, in("edx") (entry >> 32) as u32, options(nomem, nostack));
            crate::kprintln!("syscall entry: 0x{entry:x}", entry = entry);
            // FMASK is the set of RFLAGS bits SYSCALL clears on entry. IF and
            // TF are the obvious two; NT, IOPL and RF are here for the same
            // reason `apic_irq_common` and `exception_common` clear them: NT
            // survives entry otherwise, and IRET in IA-32e with EFLAGS.NT set
            // attempts an unsupported task switch and faults #GP(0) in ring 0.
            // A syscall that is preempted resumes through
            // `aios_resume_user`'s `iretq`, so a kernel that inherited NT from
            // a `popfq` in Ring 3 would fault on its own exit path.
            //
            // DF and AC are included as live-kernel hygiene: the entry stub's
            // `cld` remains a second line of defence, and inherited AC must not
            // authorize unguarded supervisor user-page accesses. Clearing them
            // here does not lose the user's state: SYSCALL saves the unmodified
            // RFLAGS in R11, and the return epilogue applies
            // `RFLAGS_SANITIZE_MASK` to it before handing it back, so the
            // interrupt and syscall paths agree on what userspace may set.
            let fmask = (RFLAGS_IF | RFLAGS_TF) as u32
                | (crate::sched_model::RFLAGS_IOPL
                    | crate::sched_model::RFLAGS_NT
                    | crate::sched_model::RFLAGS_RF
                    | crate::sched_model::RFLAGS_DF
                    | crate::sched_model::RFLAGS_AC) as u32;
            asm!("wrmsr", in("ecx") IA32_FMASK, in("eax") fmask, in("edx") 0, options(nomem, nostack));

            // IA32_KERNEL_GS_BASE is the kernel side that SWAPGS exchanges in
            // on syscall entry: it must hold this CPU's CpuLocal pointer.
            // During single-core boot the BSP slot is used; SMP bring-up
            // patches each CPU's KERNEL_GS_BASE (see `set_kernel_gs_base`).
            let bsp_cpulocal = crate::percpu::bsp_cpulocal() as u64;
            asm!("wrmsr", in("ecx") IA32_KERNEL_GS_BASE, in("eax") (bsp_cpulocal & 0xFFFFFFFF) as u32, in("edx") (bsp_cpulocal >> 32) as u32, options(nomem, nostack));

            // IA32_GS_BASE is the *user* GS base: what user code sees, and
            // what SWAPGS exchanges out to on syscall exit. It must not point
            // at kernel state, or a user program can read this CPU's per-CPU
            // area (including the saved user RSP) with a `gs:` access. Zero
            // means "no user TLS base yet".
            //
            // Safe now that every path abandoning the syscall epilogue calls
            // arch::leave_syscall_window(): SYS_EXIT, the rejected-return
            // path, and faults taken while copying user memory.
            asm!("wrmsr", in("ecx") IA32_GS_BASE, in("eax") 0u32, in("edx") 0u32, options(nomem, nostack));

            verify_syscall_msrs(entry);
        }
    }

    /// Set the per-CPU GS base MSRs for this CPU's CpuLocal.
    /// Called by APs during bring-up to point GS at their own CpuLocal.
    fn set_kernel_gs_base(cpulocal: u64) {
        const IA32_KERNEL_GS_BASE: u32 = 0xC0000102;
        const IA32_GS_BASE: u32 = 0xC0000101;
        unsafe {
            // Kernel side: this CPU's CpuLocal, exchanged in by SWAPGS.
            asm!("wrmsr", in("ecx") IA32_KERNEL_GS_BASE, in("eax") (cpulocal & 0xFFFFFFFF) as u32, in("edx") (cpulocal >> 32) as u32, options(nomem, nostack));
            // User side: never kernel state (see `init_syscall`).
            asm!("wrmsr", in("ecx") IA32_GS_BASE, in("eax") 0u32, in("edx") 0u32, options(nomem, nostack));
        }
    }

    /// Undo the entry `swapgs` for a syscall that never reaches its epilogue.
    ///
    /// No-op unless this CPU is inside the window, so exception paths (which
    /// never exchange GS) can call it unconditionally.
    fn leave_syscall_window() {
        if !crate::percpu::current().in_syscall() {
            return;
        }
        crate::percpu::current_mut().set_in_syscall(false);
        // SAFETY: the flag says the entry exchanged GS in, so exchanging it
        // back restores the user GS base for this CPU.
        unsafe {
            asm!("swapgs", options(nomem, nostack));
        }
    }

    fn jump_user(
        ctx: &mut KernelCtx,
        cr3: u64,
        stack_top: u64,
        entry: u64,
        argc: u64,
        argv: u64,
    ) -> u64 {
        let user = UserEntry {
            cr3,
            stack: stack_top,
            entry,
            argc,
            argv,
        };
        // Plain `extern "C"` call: both operands travel in the ABI's volatile
        // argument registers (rcx, rdx), written by the standard call sequence
        // immediately before the `call`. Nothing has to survive a call in a
        // register the callee is not required to preserve.
        //
        // The previous form was inline `asm!` with `inlateout("rcx")` and
        // `in("rdx")`. An input-only operand in a *named physical register*
        // tells LLVM the value is still there when the block finishes, so LLVM
        // freely kept `&user` — and anything else it had parked in RDX — live
        // across the block and consumed it in the continuation. At runtime the
        // block hands control to Ring 3, the process syscalls, and the whole
        // syscall path clobbers every volatile register before
        // `aios_resume_kernel` resumes the continuation; RDX is not part of
        // the saved context, so the continuation ran on a stale register.
        // Whether that matters is decided by the register allocator, which is
        // why adding an unrelated `kprintln!` could move the failure around.
        //
        // `aios_jump_user` is now an ordinary function as far as LLVM knows,
        // so the only contract is the ABI one: preserve the nonvolatile set.
        // See the `global_asm!` below for the other half of the fix.
        //
        // Mask interrupts and install canonical clean FPU/SSE/AVX state before
        // entering a brand-new thread so prior threads cannot leak registers.
        unsafe {
            asm!("cli", options(nomem, nostack));
            fpu::restore_clean();
            aios_jump_user(ctx as *mut KernelCtx, &user)
        }
    }

    fn resume_kernel(ctx: &KernelCtx, code: u64) -> ! {
        // Plain `extern "C"` call: the operands travel in the ABI's volatile
        // argument registers (rcx, rdx, r8), written by the standard call
        // sequence immediately before the `call`. Nothing has to survive a
        // call in a register the callee is not required to preserve.
        //
        // The previous form used inline asm with `in("rdi")`, which asks LLVM
        // to keep a value in a *named physical register* at the asm site. LLVM
        // is free to materialise it above an intervening call and rely on the
        // MS x64 nonvolatile set to preserve RDI — which any hand-written asm
        // reached in between is not obliged to honour. That is what produced
        // `jmp qword ptr [rdi + 56]` against a clobbered RDI: #UD at Ring 0,
        // then #GP, then a triple fault, whenever inlining shifted.
        unsafe {
            aios_resume_kernel(
                ctx as *const KernelCtx,
                code,
                KERNEL_PML4.load(Ordering::SeqCst),
            )
        }
    }
}

// ── Ring-3 entry ────────────────────────────────────────────────────────────
//
// `aios_jump_user(ctx, entry)`: rcx = *mut KernelCtx, rdx = *const UserEntry.
//
// Reached by a plain ABI call rather than inline asm with fixed-register
// constraints, so the hand-off is independent of LLVM's register allocator.
// See the comment on `jump_user` for the failure this avoids.
//
// Contract, which is exactly the Microsoft x64 one LLVM assumes at the call
// site: every nonvolatile register (RBX, RBP, RDI, RSI, R12–R15) is saved
// here and restored by `aios_resume_kernel` before control comes back at
// `.Ljump_resume`. Anything the compiler could be keeping live across a call
// therefore survives unchanged, whatever the optimiser decides.
core::arch::global_asm!(
    r#"
    .text
    .global aios_jump_user
    .align 16

aios_jump_user:
    # `cli` covers the window in which CR3 and the stack are switched; an
    # interrupt in the middle of it would run on a half-switched address space.
    cli

    # Save the full nonvolatile set. RSP/RIP are saved last, once every other
    # register has been written, so a resume never sees a partial context.
    mov [rcx + {ctx_rbx}], rbx
    mov [rcx + {ctx_rbp}], rbp
    mov [rcx + {ctx_rdi}], rdi
    mov [rcx + {ctx_rsi}], rsi
    mov [rcx + {ctx_r12}], r12
    mov [rcx + {ctx_r13}], r13
    mov [rcx + {ctx_r14}], r14
    mov [rcx + {ctx_r15}], r15

    # Resume state. RSP already points at the return address pushed by our
    # caller, so saving it verbatim is what a plain `ret` from `.Ljump_resume`
    # needs: the `ret` pops that address and lands on the caller's stack
    # pointer. That makes the resume point an ordinary function return instead
    # of a bare jump into the middle of a caller's frame.
    mov [rcx + {ctx_rsp}], rsp
    lea rax, [rip + .Ljump_resume]
    mov [rcx + {ctx_rip}], rax

    # Materialise every entry value while the kernel stack, the kernel CR3 and
    # RDX are still live. R8/R9/R10/RDI/RSI are volatile scratch from here on;
    # RDI and RSI carry argc/argv into Ring 3, which is safe precisely because
    # they were saved above.
    mov r8,  [rdx + {ue_cr3}]
    mov r9,  [rdx + {ue_stack}]
    mov r10, [rdx + {ue_entry}]
    mov rdi, [rdx + {ue_argc}]
    mov rsi, [rdx + {ue_argv}]

    # Load the process page tables. Everything below this point runs on them.
    mov cr3, r8

    # Build a complete outer-privilege IRET frame at fixed offsets:
    # RIP, CS, RFLAGS, RSP, SS.
    mov rsp, r9
    sub rsp, 40
    mov [rsp + 0], r10
    mov qword ptr [rsp + 8], {user_cs}
    mov qword ptr [rsp + 16], {user_rflags}
    mov [rsp + 24], r9
    mov qword ptr [rsp + 32], {user_ds}

    # Ring 3 receives only the entry ABI's RDI (argc) and RSI (argv). Clear
    # every other general-purpose register so kernel text, stack, context and
    # page-table addresses cannot be read at the first user instruction.
    xor rax, rax
    xor rbx, rbx
    xor rcx, rcx
    xor rdx, rdx
    xor rbp, rbp
    xor r8, r8
    xor r9, r9
    xor r10, r10
    xor r11, r11
    xor r12, r12
    xor r13, r13
    xor r14, r14
    xor r15, r15
    iretq

.Ljump_resume:
    # Reached from `aios_resume_kernel`: every nonvolatile register has been
    # restored, RSP points at our return address and RAX holds the exit code.
    # Note that `aios_resume_kernel` ran `cli`; the caller (`proc::exec`) is
    # entered with interrupts still off, matching the state at the call site.
    ret
"#,
    ctx_rbx = const core::mem::offset_of!(KernelCtx, rbx),
    ctx_rbp = const core::mem::offset_of!(KernelCtx, rbp),
    ctx_rdi = const core::mem::offset_of!(KernelCtx, rdi),
    ctx_rsi = const core::mem::offset_of!(KernelCtx, rsi),
    ctx_r12 = const core::mem::offset_of!(KernelCtx, r12),
    ctx_r13 = const core::mem::offset_of!(KernelCtx, r13),
    ctx_r14 = const core::mem::offset_of!(KernelCtx, r14),
    ctx_r15 = const core::mem::offset_of!(KernelCtx, r15),
    ctx_rsp = const core::mem::offset_of!(KernelCtx, rsp),
    ctx_rip = const core::mem::offset_of!(KernelCtx, rip),
    ue_cr3 = const core::mem::offset_of!(UserEntry, cr3),
    ue_stack = const core::mem::offset_of!(UserEntry, stack),
    ue_entry = const core::mem::offset_of!(UserEntry, entry),
    ue_argc = const core::mem::offset_of!(UserEntry, argc),
    ue_argv = const core::mem::offset_of!(UserEntry, argv),
    user_cs = const gdt::USER_CS,
    user_ds = const gdt::USER_DS,
    // RFLAGS at Ring 3: bit 1 is the reserved-always-1 bit and bit 9 is IF.
    //
    // Userspace runs with interrupts *enabled*. Agent A's line deliberately
    // left IF clear ("the process cannot be preempted before the interrupt
    // track owns it"), and that was right for a kernel with no timer and only
    // three gated vectors. Both preconditions are now met: every vector above
    // the exception block is gated or routed to the unexpected-vector gate
    // (`verify_vector_map` fails the build otherwise), and every IRQ gate runs
    // on IST1, so a delivery taken from Ring 3 cannot touch a user RSP.
    //
    // Userspace therefore runs preemptibly. The timer ISR counts the tick,
    // rearms, EOIs, and then — after the EOI, which is the whole reason this
    // is safe — asks `proc::irq_preempt` whether the interrupted thread's
    // slice is over. A switch abandons this frame and resumes the scheduler
    // loop from `Sched::ctx`, so the thread comes back here later and
    // continues from the same instruction. Without IF set the tick counter
    // would stop the moment the first process started.
    user_rflags = const 0x202u64,
);

// ── Kernel context resume ───────────────────────────────────────────────────
//
// `aios_resume_kernel(ctx, code, cr3)`: rcx = ctx, rdx = code, r8 = kernel PML4.
//
// Reached by a plain ABI call rather than inline asm with fixed-register
// constraints, so the hand-off is independent of LLVM's register allocator.
// See the comment on `resume_kernel` for the failure this avoids.
//
// It restores the *complete* Microsoft x64 nonvolatile set, not the System V
// subset the old context struct happened to hold. `aios_jump_user` is an
// ordinary function at its call site, so RDI and RSI are callee-saved there
// even though they are caller-saved under System V — leaving them out is what
// made the exit path depend on what the allocator had parked where.
//
// The `cli` is not paired with an `sti`: the scheduler loop is re-entered with
// IF=0, exactly as `proc.rs` documents at its park sites and as `idle_spin`
// expects (it opens the only explicit `sti`/`pause`/`cli` window). SYSCALL
// already cleared IF on the way in, so restoring the user's IF=1 here made
// `run_thread`/`finish_thread` and the whole subsequent scheduler loop run
// interruptible. A LAPIC tick in that window reaches `irq_preempt` while
// `enter_space`/`leave_space` and `lock_sched` state are only half updated —
// one way for a remote CPU in `tlb_unmap_reuse` to end up faulting at CPL 0
// with no reachable handler (the observed triple fault). Keeping IF clear here
// leaves ticks to user mode and to `idle_spin`, which is where they are safe.
core::arch::global_asm!(
    r#"
    .text
    .global aios_resume_kernel
    .align 16

aios_resume_kernel:
    # `cli` covers the window in which CR3 and the kernel stack are put back;
    # an interrupt in the middle of it would run with a half-restored context.
    cli
    # A fault/exit can arrive from a Ring-3 context whose DF is set. This jump
    # abandons that frame rather than returning through iretq, so clear DF
    # again before the scheduler loop executes any forward copy. Clear live AC
    # too; saved user frames still retain both flags for their eventual return.
    cld
    pushfq
    and qword ptr [rsp], {entry_mask}
    popfq
    mov cr3, r8
    mov rbx, [rcx + {ctx_rbx}]
    mov rbp, [rcx + {ctx_rbp}]
    mov rdi, [rcx + {ctx_rdi}]
    mov rsi, [rcx + {ctx_rsi}]
    mov r12, [rcx + {ctx_r12}]
    mov r13, [rcx + {ctx_r13}]
    mov r14, [rcx + {ctx_r14}]
    mov r15, [rcx + {ctx_r15}]
    mov rsp, [rcx + {ctx_rsp}]

    # IF stays clear: the caller is the scheduler loop, whose contract is IF=0.
    # `idle_spin` is the one place that enables interrupts around `pause`.
    mov rax, rdx            # the exit code the return path reports
    jmp qword ptr [rcx + {ctx_rip}]
"#,
    ctx_rbx = const core::mem::offset_of!(KernelCtx, rbx),
    ctx_rbp = const core::mem::offset_of!(KernelCtx, rbp),
    ctx_rdi = const core::mem::offset_of!(KernelCtx, rdi),
    ctx_rsi = const core::mem::offset_of!(KernelCtx, rsi),
    ctx_r12 = const core::mem::offset_of!(KernelCtx, r12),
    ctx_r13 = const core::mem::offset_of!(KernelCtx, r13),
    ctx_r14 = const core::mem::offset_of!(KernelCtx, r14),
    ctx_r15 = const core::mem::offset_of!(KernelCtx, r15),
    ctx_rsp = const core::mem::offset_of!(KernelCtx, rsp),
    ctx_rip = const core::mem::offset_of!(KernelCtx, rip),
    entry_mask = const crate::sched_model::RFLAGS_KERNEL_ENTRY_MASK,
);

// ── User thread resume (the scheduler's second park site) ───────────────────
//
// `aios_resume_user(ctx, cr3, frame) -> code`, Microsoft x64 ABI: rcx = ctx,
// rdx = cr3, r8 = &ThreadFrame, return value in rax.
//
// The mirror of the IRQ path's save: it takes a saved `ThreadFrame` and returns
// to it, which is how the scheduler puts a thread back on the CPU after a
// yield, a block or a sleep. There is no way to do that with `aios_jump_user`
// alone, because that only ever enters a thread that has never run.
//
// Reached by a plain `extern "C"` call, exactly like `aios_jump_user`, so the
// hand-off does not depend on where the register allocator happens to park a
// value. The original form was inline `asm!` with `inlateout("rcx")`,
// `inlateout("rdx")` and `inlateout("r8")`; that is the same class of bug the
// Ring-3 entry was fixed for, and it buys nothing here.
extern "C" {
    fn aios_resume_user(
        ctx: *mut KernelCtx,
        cr3: u64,
        frame: *const crate::proc::ThreadFrame,
    ) -> u64;
}

/// Resume a user thread from a saved [`crate::proc::ThreadFrame`].
///
/// It is a free function rather than an `Architecture` method because it is the
/// scheduler's entry point, not part of the generic kernel/arch interface, and
/// because only x86_64 has a scheduler today.
///
/// # Safety
///
/// `cr3` must be the PML4 of the address space `frame` was saved from, and
/// `frame` must hold canonical Ring-3 `rip`/`user_rsp` (the scheduler refuses
/// to save anything else; see `proc::save_syscall_frame`).
pub fn resume_user(
    ctx: &mut KernelCtx,
    cr3: u64,
    frame: &crate::proc::ThreadFrame,
    fpu_state: &crate::fpu_model::FpuSaveArea,
) -> u64 {
    unsafe {
        asm!("cli", options(nomem, nostack));
        fpu::restore(fpu_state);
        aios_resume_user(
            ctx as *mut KernelCtx,
            cr3,
            frame as *const crate::proc::ThreadFrame,
        )
    }
}

// The context saved below is the *complete* MS x64 nonvolatile set, not the
// System V subset. That is not optional: `aios_resume_kernel` restores RDI and
// RSI from this context before returning to `3:`, so if they were never saved
// the scheduler loop would resume with whatever the interrupted thread left in
// them.
//
// Every offset is an `offset_of!` constant rather than a literal. `KernelCtx`
// gained RDI and RSI when it was widened to the full MS x64 set, which moved
// R12..R15, RSP and RIP up by 16 bytes; the literals this routine used to carry
// (16/24 for R12/R13 and so on) now name RDI and RSI.
core::arch::global_asm!(
    r#"
    .text
    .global aios_resume_user
    .align 16

aios_resume_user:
    # rcx = ctx, rdx = cr3, r8 = &ThreadFrame

    # `cli` covers the window in which CR3 and the stack are switched; an
    # interrupt in the middle of it would run on a half-switched context.
    cli

    # Save the full nonvolatile set. RSP/RIP go last, once every other register
    # has been written, so a resume never sees a partial context. RSP is stored
    # verbatim, pointing at the return address our caller pushed, which is what
    # makes the `ret` at `3:` an ordinary function return.
    mov [rcx + {ctx_rbx}], rbx
    mov [rcx + {ctx_rbp}], rbp
    mov [rcx + {ctx_rdi}], rdi
    mov [rcx + {ctx_rsi}], rsi
    mov [rcx + {ctx_r12}], r12
    mov [rcx + {ctx_r13}], r13
    mov [rcx + {ctx_r14}], r14
    mov [rcx + {ctx_r15}], r15
    mov [rcx + {ctx_rsp}], rsp
    lea r11, [rip + 3f]
    mov [rcx + {ctx_rip}], r11

    # Materialize both arguments while the kernel stack is still live. RAX and
    # R11 are volatile scratch from here on, and RSP is about to be replaced.
    mov rax, rdx                    # CR3
    mov r11, r8                     # &ThreadFrame

    # Load the incoming address space, then switch to the frame. The frame lives
    # in kernel memory mirrored supervisor in every address space, so only it is
    # touched once RSP has moved.
    mov cr3, rax
    mov rsp, r11

    # Pop in the exact order `ThreadFrame` declares them; what is left is the
    # five-qword IRET frame. `iretq` reloads the user RSP too, so this is
    # equivalent to the `sysretq` epilogue for the thread being resumed: same
    # selectors, same RFLAGS, same RSP.
    pop rax
    pop rcx
    pop r11
    pop rdi
    pop rsi
    pop rdx
    pop r10
    pop r8
    pop r9
    pop rbx
    pop rbp
    pop r12
    pop r13
    pop r14
    pop r15
    iretq

3:
    # Reached from `aios_resume_kernel`: every nonvolatile register has been
    # restored and RAX holds the exit code. `aios_resume_kernel` ran `cli`, so
    # the scheduler loop is re-entered with interrupts off, matching the state
    # at the call site.
    ret
"#,
    ctx_rbx = const core::mem::offset_of!(KernelCtx, rbx),
    ctx_rbp = const core::mem::offset_of!(KernelCtx, rbp),
    ctx_rdi = const core::mem::offset_of!(KernelCtx, rdi),
    ctx_rsi = const core::mem::offset_of!(KernelCtx, rsi),
    ctx_r12 = const core::mem::offset_of!(KernelCtx, r12),
    ctx_r13 = const core::mem::offset_of!(KernelCtx, r13),
    ctx_r14 = const core::mem::offset_of!(KernelCtx, r14),
    ctx_r15 = const core::mem::offset_of!(KernelCtx, r15),
    ctx_rsp = const core::mem::offset_of!(KernelCtx, rsp),
    ctx_rip = const core::mem::offset_of!(KernelCtx, rip),
);
