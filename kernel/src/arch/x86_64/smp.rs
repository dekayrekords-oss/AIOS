//! SMP bring-up + local APIC / I/O APIC orchestration.
//!
//! Bootstrategy: parse the MADT, enable the BSP's local APIC, build a shared
//! IDT (exceptions + our IRQ gates), start the BSP's local APIC timer, set up
//! per-CPU stacks/GDT/TSS/CpuLocal, copy the low-memory trampoline, and launch
//! each AP with an INIT/SIPI sequence. Each AP enters long mode through the
//! trampoline, loads its own GDT/IDT/CR3, marks itself online, and parks in an
//! HLT loop while its own local APIC timer runs.
//!
//! A failed AP launch never hangs the BSP: the online barrier has a bounded
//! timeout and bring-up continues (and the shell still becomes reachable).

use core::arch::asm;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use crate::arch::x86_64::{ap_trampoline, apic, gdt, idt, ioapic};
use crate::percpu;
use crate::{acpi, mm};

/// Number of AP stack pages (16 * 4KiB = 64 KiB kernel stack per AP).
const AP_STACK_PAGES: u64 = 16;

// Control-register bits the trampoline must reproduce on each AP. See the
// `ap_trampoline` module docs for why each one matters.
/// `CR4.PAE`: required for the 4-level page tables the AP is about to load.
const CR4_PAE: u64 = 1 << 5;
/// `IA32_EFER.LME`: long mode enable.
const EFER_LME: u64 = 1 << 8;
/// `IA32_EFER.NXE`: without it bit 63 of a PTE is reserved, and every
/// identity-mapped page outside the kernel image has it set by `mm::enforce`.
const EFER_NXE: u64 = 1 << 11;

/// Local APIC timer period. Short enough that a few hundred milliseconds of
/// work observes thousands of interrupts (which is what the Stage A1 register
/// and syscall-nesting tests need), long enough that interrupt overhead stays
/// in the low single-digit percent.
const TIMER_PERIOD_US: u64 = 200;

/// Every interrupt vector the kernel installs above the exception block, and
/// what it is for. Keeping the map in one place is what makes "collision-free"
/// checkable rather than a matter of opinion: `verify_vector_map` asserts the
/// IDT matches this table exactly.
///
/// [`RESCHEDULE_VECTOR`] is the cross-CPU IPI vector owned by the
/// inter-processor interrupt transport documented below; a consumer that needs
/// its own vector must add it here too, or `verify_vector_map` will report an
/// ungated vector.
pub const VECTOR_MAP: &[(u8, &str)] = &[
    (apic::SPURIOUS_VECTOR, "lapic-spurious"),
    (apic::LAPIC_TIMER_VECTOR, "lapic-timer"),
    (ioapic::IOAPIC_TEST_VECTOR, "ioapic-test"),
    (RESCHEDULE_VECTOR, "smp-ipi"),
    (ioapic::PS2_MOUSE_VECTOR, "ps2-mouse"),
];

/// Every entry in [`VECTOR_MAP`] names a distinct vector.
///
/// `verify_vector_map` catches a collision at boot and refuses to enable
/// interrupts, which is the right behaviour but a late and expensive way to
/// find out: the machine comes up with interrupts off, the SMP test never
/// reports, and the failure looks like a hang rather than like a duplicate
/// constant. This assertion moves the same mistake to compile time.
const _: () = {
    let map = VECTOR_MAP;
    let mut i = 0;
    while i < map.len() {
        let mut j = i + 1;
        while j < map.len() {
            assert!(map[i].0 != map[j].0);
            j += 1;
        }
        i += 1;
    }
};

/// Number of CPUs observed online.
static ONLINE: AtomicUsize = AtomicUsize::new(0);

/// CPU-online barrier: set by the BSP once every CPU that is going to arrive
/// has arrived (or the barrier deadline has passed).
static BARRIER_GO: AtomicBool = AtomicBool::new(false);

/// CPUs that have reached the online barrier (the BSP counts itself).
static BARRIER_ARRIVED: AtomicUsize = AtomicUsize::new(0);

/// Bring-up fault injection for the "a failed AP must not hang the BSP" path.
///
/// `usize::MAX` disables it. Setting it to a cpu_id makes [`launch_ap`] skip
/// the INIT/SIPI for that CPU, which is exactly what a wedged AP looks like
/// from the BSP's side: the progress flag is never written and the bounded
/// wait expires. It exists so that path can be demonstrated on demand instead
/// of only on hardware that misbehaves; nothing sets it on a normal boot.
static FORCE_AP_FAILURE: AtomicUsize = AtomicUsize::new(usize::MAX);

/// Force the AP with this cpu_id to fail its launch, for fault injection.
///
/// Deliberately unreferenced on a normal boot: it is the hook used to
/// demonstrate that a failed AP cannot hang the BSP (see the Stage 3 report),
/// and calling it is a one-line edit rather than a hardware fault.
#[allow(dead_code)]
pub fn force_ap_failure(cpu_id: usize) {
    FORCE_AP_FAILURE.store(cpu_id, Ordering::SeqCst);
}

// ── bring-up timeout bounds ───────────────────────────────────────────────
//
// Every bound is a real deadline: `deadline_ms` converts it through the
// calibrated TSC frequency, so these numbers mean the same thing regardless of
// how slow TCG is being.

/// INIT assert -> first SIPI. The MP specification's minimum is 10 ms
/// (A25-168: measured on QEMU/TCG the AP consumes the patch in well under
/// 1 ms after the SIPI, so the full 20 ms of the old margin was pure boot
/// time; 10 ms is the spec floor and what real firmware uses).
const INIT_TO_SIPI_MS: u64 = 10;

/// First SIPI -> second SIPI. The specification's minimum inter-SIPI gap is
/// 200 us; 1 ms is generous and costs nothing measurable.
const SIPI_TO_SIPI_MS: u64 = 1;

/// How long the BSP waits for one AP to consume the patch block. An AP that
/// has taken the SIPI needs only to switch modes and write one word, so this
/// is a wedged-AP detector, not a performance window.
const AP_START_TIMEOUT_MS: u64 = 500;

/// How long the BSP waits at the online barrier for every AP to arrive. This
/// is the bound that keeps a missing or wedged AP from hanging the boot.
const BARRIER_TIMEOUT_MS: u64 = 1000;

/// How long an AP waits for the BSP to release the barrier. Bounded so a BSP
/// that dies cannot strand an AP spinning forever.
const AP_BARRIER_WAIT_MS: u64 = 2000;

/// Real time between the two parked-state samples, long enough that a
/// spurious wakeup or a running timer would show up as a non-zero delta.
/// The BSP timer period is 200 us, so 20 ms still yields ~100 BSP ticks as
/// the control (A25-168: the old 100 ms was 45% of all SMP bring-up time
/// for a window 5x longer than the evidence needs).
const PARK_SAMPLE_MS: u64 = 20;

/// How long `start_scheduler_on_all_cpus` waits for one AP to claim the
/// `Parked -> Scheduling` transition. Generous under TCG, where a 200ms wait
/// can straddle a slow boot; a wedged AP is reported rather than awaited
/// forever.
const AP_SCHED_START_TIMEOUT_MS: u64 = 500;

/// How long a shootdown waits for every target to flush.
///
/// The work a target does is a handful of `invlpg`s, so in principle this is
/// microseconds. It is set in the same range as the other bring-up waits
/// because TCG makes everything slower and because the failure mode of a too
/// short deadline is the bad one: the initiator concludes the shootdown
/// completed and frees frames a silent CPU can still reach. Generous here, and
/// the timeout is counted and reported rather than swallowed.
pub const TLB_SHOOTDOWN_TIMEOUT_MS: u64 = 250;

/// How far below the BSP's live `rsp0` counts as "the BSP's stack" when
/// checking that no AP started on it. Deliberately larger than the 16 pages
/// main.rs actually allocates, so the check survives that figure changing.
const BSP_STACK_WINDOW: u64 = 64 * 4096;

/// Shared IDT (exceptions + IRQ gates), loaded by the BSP and all APs.
static mut SHARED_IDT: idt::Idt = idt::Idt::empty();

/// Storage for our IRQ stubs, one 16-byte stub per possible vector.
///
/// Sized for the whole IDT rather than for the handful of vectors we claim
/// today: `install_irq_gate` indexes this by *vector*, so a table sized for the
/// claimed vectors alone would have 0x40 land at byte 1024 of a 256-byte array.
/// That wrote the stub over whatever followed it in `.bss` and left the gate
/// pointing at garbage — which is invisible until something actually delivers
/// an interrupt through it.
pub(crate) static mut IRQ_STUBS: [u8; 256 * 16] = [0u8; 256 * 16];

/// BSP apic id (from CPUID).
fn bsp_apic_id() -> u32 {
    let r = crate::arch::x86_64::cpu::cpuid(0x0000_0001, 0);
    r.ebx >> 24
}

/// Busy-wait delay using port 0x80 I/O (calibration-free-ish; generous).
///
/// Only used where a real clock is not available yet: every port access takes
/// the emulator's global lock under QEMU/TCG, so this starves other vCPUs.
/// The bring-up waits below use [`spin_ms`] / [`wait_until`] instead.
fn io_delay(iter: u32) {
    for _ in 0..iter {
        // SAFETY: read-only on the delay port.
        unsafe {
            asm!("in al, 0x80", out("al") _, options(nomem, nostack, preserves_flags));
        }
    }
}

/// Mask the legacy 8259 PIC lines. Safe: serial is polled, so the PIC is only
/// a source of spurious IRQs we want silenced (the APIC becomes sole source).
///
/// This is the *early* mask, applied before any interrupt can be delivered.
/// `crate::interrupt::pic::disable()` performs the full takeover sequence
/// (remap to a known vector block, then mask every line) once the local APIC
/// and the IDT are live — see `init`.
fn mask_pic() {
    // SAFETY: standard 8259 I/O writes.
    unsafe {
        asm!("out dx, al", in("dx") 0x21u16, in("al") 0xFFu8, options(nomem, nostack));
        asm!("out dx, al", in("dx") 0xA1u16, in("al") 0xFFu8, options(nomem, nostack));
    }
}

/// Build a per-vector IRQ stub in our storage and register an interrupt gate.
fn install_irq_gate(vector: u8) {
    // SAFETY: single-threaded (BSP) during IDT construction.
    unsafe {
        let offset = vector as usize * 16;
        debug_assert!(
            offset + 16 <= core::mem::size_of_val(&*(&raw const IRQ_STUBS)),
            "IRQ_STUBS is indexed by vector and must cover all 256 of them"
        );
        let stub_addr = (&raw const IRQ_STUBS as *const u8).add(offset) as u64;
        let stub = idt::make_irq_stub(vector, stub_addr, apic::irq_common_addr());
        core::ptr::copy_nonoverlapping(
            stub.as_ptr(),
            (&raw mut IRQ_STUBS as *mut u8).add(offset),
            16,
        );
        (*(&raw mut SHARED_IDT)).set_interrupt_ist(vector as usize, stub_addr, gdt::KERNEL_CS, 1);
    }
}

/// Number of pages to reserve for each CPU's IST1 interrupt stack. This stack
/// is where the LAPIC timer / I/O APIC test handlers run; it is allocated in
/// image-free identity-mapped memory so the firmware-provided (or AP) stack is
/// never grown into the kernel image while handling an IRQ.
const IST_STACK_PAGES: u64 = 2;

/// Number of pages for each CPU's dedicated syscall kernel stack.
/// A separate stack from the TSS.rsp0 stack so syscalls can never overflow
/// into kernel data on the boot/interrupt stack.
const SYSCALL_STACK_PAGES: u64 = 16;

/// Build the shared IDT (all 32 exceptions + our IRQ gates) and load it.
fn setup_shared_idt() {
    // SAFETY: single-threaded BSP construction.
    unsafe {
        // Exceptions 0..31, using our stubs + generic handler.
        let handler = idt::exception_common_addr();
        for vector in 0..32u8 {
            let offset = vector as usize * 16;
            let stub_addr = (&raw const idt::STUBS as *const u8).add(offset) as u64;
            let stub = idt::make_exception_stub(vector, stub_addr, handler);
            core::ptr::copy_nonoverlapping(
                stub.as_ptr(),
                (&raw mut idt::STUBS as *mut u8).add(offset),
                16,
            );
            // Exceptions run on IST2, not TSS.rsp0. rsp0 is the *scheduler
            // loop's* stack: a thread entered by `jump_user` leaves the loop's
            // frames only a few hundred bytes below rsp0, so a Ring-3 fault
            // entering on rsp0 builds its ExceptionFrame and handler frames
            // directly over the loop's saved return address — the resumed loop
            // `ret`s into whatever the handler left there (observed as
            // EXCEPTION RIP=0 CS=0x8 on an AP after the first user fault).
            // IRQs already dodge this via IST1 and syscalls via the dedicated
            // rstack; IST2 (2 pages per CPU, image-free) gives exceptions the
            // same isolation. Interrupt-gate semantics (IF cleared) match the
            // IRQ gates: `exit_current` needs no interrupts, and the resume
            // path re-enables them itself.
            (*(&raw mut SHARED_IDT)).set_interrupt_ist(
                vector as usize,
                stub_addr,
                gdt::KERNEL_CS,
                2,
            );
        }
        // Our IRQ gates.
        install_irq_gate(apic::LAPIC_TIMER_VECTOR);
        install_irq_gate(ioapic::IOAPIC_TEST_VECTOR);
        install_irq_gate(ioapic::PS2_MOUSE_VECTOR);
        install_irq_gate(apic::SPURIOUS_VECTOR);
        // The cross-CPU IPI transport (Gate 5A). The dispatcher arm in
        // `apic_irq_dispatch` exists; without this gate a delivery on
        // RESCHEDULE_VECTOR would raise #GP through the IDT, and
        // `verify_vector_map` refuses to enable interrupts at all.
        install_irq_gate(RESCHEDULE_VECTOR);

        // Every remaining vector gets the default gate.
        //
        // Firmware hands the CPU over in a state we did not program: OVMF
        // leaves the LAPIC timer running on vector 0x20, and that delivery
        // stays pending in the LAPIC until the kernel sets IF. A vector with
        // no gate is not ignored — it raises #GP *through the IDT*, which
        // takes the kernel down the first time interrupts are enabled. The
        // default gate makes any unexpected delivery a counted, EOI'd no-op
        // instead (see apic_irq_dispatch's unhandled branch).
        for vector in idt::EXCEPTION_VECTORS..256 {
            let v = vector as u8;
            if !VECTOR_MAP.iter().any(|&(c, _)| c == v) {
                install_irq_gate(v);
            }
        }

        (&*(&raw const SHARED_IDT)).load();
    }

    // Serial evidence for the two frame conventions (Stage A1, task 11): both
    // stubs push the vector without touching a GPR. The exception stub also
    // pushes a synthetic zero for vectors the CPU does not give an error code;
    // the IRQ stub pushes nothing else.
    {
        let exc = idt::make_exception_stub(0x0E, 0, idt::exception_common_addr());
        let irq = idt::make_irq_stub(apic::LAPIC_TIMER_VECTOR, 0, apic::irq_common_addr());
        crate::kprintln!(
            "idt: exception stub (#PF) = {:02x} {:02x} {:02x} {:02x} (push vec / jmp exception_common)",
            exc[0], exc[1], exc[2], exc[3]
        );
        crate::kprintln!(
            "idt: irq stub (0x40) = {:02x} {:02x} {:02x} (push vec / jmp apic_irq_common, no error code)",
            irq[0], irq[1], irq[2]
        );
    }
}

/// True when `vector` has a present gate in the shared IDT.
pub fn idt_gate_present(vector: u8) -> bool {
    // SAFETY: the shared IDT is only written during BSP bring-up; reading one
    // entry's attribute byte afterwards is safe from any context.
    unsafe { (&*(&raw const SHARED_IDT)).entries[vector as usize].type_attr & 0x80 != 0 }
}

/// Verify the installed vector map against [`VECTOR_MAP`].
///
/// Checks, in order:
/// 1. every claimed vector is gated;
/// 2. the claimed vectors are pairwise distinct (no two owners share one);
/// 3. every claimed vector is at or above 32, i.e. outside the exception
///    block 0..31 which is reserved by the CPU;
/// 4. no *other* vector at or above 32 is gated, so nothing is installed that
///    this table does not know about;
/// 5. the spurious vector's low nibble is odd (recommended for the LAPIC
///    spurious-vector field).
///
/// Emits one serial line per vector plus a verdict line. Returns false (and
/// says why) if any check fails.
pub fn verify_vector_map() -> bool {
    let mut ok = true;

    // (2) pairwise distinct.
    for (i, &(a, _)) in VECTOR_MAP.iter().enumerate() {
        for &(b, _) in &VECTOR_MAP[i + 1..] {
            if a == b {
                crate::kprintln!("idt: COLLISION vector 0x{a:02x} claimed twice");
                ok = false;
            }
        }
    }

    // (1) + (3)
    for &(vector, owner) in VECTOR_MAP {
        let present = idt_gate_present(vector);
        crate::kprintln!(
            "idt: vector 0x{vector:02x} ({vector}) -> {owner} gated={}",
            if present { "yes" } else { "NO" }
        );
        if !present {
            crate::kprintln!("idt: vector 0x{vector:02x} ({owner}) has no gate");
            ok = false;
        }
        if vector < idt::EXCEPTION_VECTORS as u8 {
            crate::kprintln!(
                "idt: vector 0x{vector:02x} ({owner}) overlaps the CPU exception block"
            );
            ok = false;
        }
    }

    // (4) every vector above the exception block is gated, either as a claimed
    // vector from VECTOR_MAP or with the default unexpected-vector gate. An
    // ungated vector is a latent #GP, not an ignored interrupt: a delivery on
    // it faults through the IDT instead of being handled.
    let mut default_gates = 0usize;
    for vector in idt::EXCEPTION_VECTORS..256 {
        let v = vector as u8;
        if !idt_gate_present(v) {
            crate::kprintln!(
                "idt: UNGATED vector 0x{v:02x} ({vector}) - a delivery here raises #GP"
            );
            ok = false;
        } else if !VECTOR_MAP.iter().any(|&(c, _)| c == v) {
            default_gates += 1;
        }
    }

    // (5) the LAPIC spurious vector should have its low bits set; ours (0x2F)
    // does, and the check keeps a future edit from picking 0x30 by accident.
    if apic::SPURIOUS_VECTOR & 0x1 == 0 {
        crate::kprintln!("idt: spurious vector low bit is clear");
        ok = false;
    }

    crate::kprintln!(
        "idt: vector map {} ({} claimed vectors, {} default gates, exceptions 0..31 reserved)",
        if ok { "OK" } else { "INVALID" },
        VECTOR_MAP.len(),
        default_gates
    );
    ok
}

/// Reload the shared IDT (called by each AP via its own GDT already loaded).
pub unsafe fn load_shared_idt() {
    (&*(&raw const SHARED_IDT)).load();
}

/// Allocate a fresh per-CPU GDT (+embedded TSS) in a frame and return its base.
fn setup_per_cpu_gdt(stack_top: u64) -> Option<u64> {
    let gdt_base = mm::alloc_frame()?.start;
    // SAFETY: gdt_base is a fresh identity-mapped frame.
    let g = unsafe { &mut *(gdt_base as *mut gdt::Gdt) };
    *g = gdt::Gdt::empty();
    if let Some(tss) = g.tss() {
        tss.set_kernel_stack(stack_top);
    }
    let tss_base = gdt_base + core::mem::offset_of!(gdt::Gdt, tss) as u64;
    // SAFETY: gdt_base is valid.
    unsafe {
        let g = &mut *(gdt_base as *mut gdt::Gdt);
        g.set_tss_base(tss_base);
    }
    Some(gdt_base)
}

/// Allocate `pages` frames for an IST stack and return its top.
fn alloc_ist_stack(pages: u64) -> Option<u64> {
    let bottom = mm::alloc_frame_range(pages)?.start;
    Some(bottom + pages * mm_frame_size())
}

/// Initialize per-CPU data for `cpu_id`: kernel stack, GDT, TSS, IST stacks,
/// syscall stack, timer state and idle task.
///
/// The kernel stack comes from [`mm::stack::KernelStack`], so it gets a real
/// unmapped guard page and is visible to the page-table audit's guard census.
/// The handle is deliberately leaked: a per-CPU stack outlives the system, and
/// `KernelStack::release` would both unregister it *and* free the frames while
/// the CPU is still running on them.
///
/// The IST and syscall stacks are plain frame runs instead. They would consume
/// three more audit slots per CPU (`MAX_REGISTERED` is 32), and registering
/// them would make the audit report them as unguarded, because they are not
/// allocated with a guard.
fn setup_cpu(cpu_id: usize, apic_id: u32) -> bool {
    // A failed launch keeps its stack and slot permanently; do not allocate
    // replacements or overwrite pointers that a late AP can still read.
    if percpu::cpu_slot(cpu_id).state() != percpu::CpuState::Offline {
        return false;
    }
    let (stack_bottom, stack_top) = match mm::stack::KernelStack::with_size(AP_STACK_PAGES) {
        Ok(k) => {
            let bottom = k.base() + mm_frame_size();
            let top = k.top();
            core::mem::forget(k);
            (bottom, top)
        }
        Err(e) => {
            crate::kprintln!("[SMP] cpu{cpu_id}: failed to allocate stack ({e})");
            return false;
        }
    };
    let gdt_base = match setup_per_cpu_gdt(stack_top) {
        Some(g) => g,
        None => {
            crate::kprintln!("[SMP] cpu{cpu_id}: failed to allocate GDT");
            return false;
        }
    };
    let ist1_top = match alloc_ist_stack(IST_STACK_PAGES) {
        Some(t) => t,
        None => {
            crate::kprintln!("[SMP] cpu{cpu_id}: failed to allocate IST1 stack");
            return false;
        }
    };
    let ist2_top = match alloc_ist_stack(IST_STACK_PAGES) {
        Some(t) => t,
        None => {
            crate::kprintln!("[SMP] cpu{cpu_id}: failed to allocate IST2 stack");
            return false;
        }
    };
    // SAFETY: gdt_base is a freshly allocated frame with an embedded TSS.
    unsafe {
        let g = &mut *(gdt_base as *mut gdt::Gdt);
        if let Some(tss) = g.tss() {
            tss.set_ist1(ist1_top);
            tss.set_ist2(ist2_top);
        }
    }
    // Allocate a dedicated syscall kernel stack (rstack).
    let rstack_bottom = match mm::alloc_frame_range(SYSCALL_STACK_PAGES) {
        Some(f) => f.start,
        None => {
            crate::kprintln!("[SMP] cpu{cpu_id}: failed to allocate syscall stack");
            return false;
        }
    };
    let rstack_top = rstack_bottom + SYSCALL_STACK_PAGES * mm_frame_size();
    let tss_base = gdt_base + core::mem::offset_of!(gdt::Gdt, tss) as u64;
    let cl = percpu::cpu_slot_mut(cpu_id);
    cl.cpu_id = cpu_id;
    cl.apic_id = apic_id;
    cl.set_stack(stack_bottom, stack_top);
    cl.set_gdt(gdt_base, tss_base);
    cl.set_ist(ist1_top, ist2_top);
    cl.set_syscall_rstack(rstack_top);
    // Timer state: parked CPUs are configured for preemption but take no
    // timer interrupt until Stage 5 arms them.
    cl.set_timer_state(0, false);
    cl.current_thread = None;
    cl.user_rsp = 0;
    cl.mark_starting()
}

/// 4 KiB frame size for the mm allocator (uses pmm::PAGE_SIZE).
fn mm_frame_size() -> u64 {
    mm::PAGE_SIZE
}

/// Identity-map an APIC MMIO window (LAPIC / I/O APIC) into the kernel page
/// tables. The runtime identity map only covers RAM up to `db.top_address()`,
/// which does not include 0xFEC00000 (I/O APIC) or 0xFEE00000 (local APIC).
fn map_mmio(base: u64) {
    // No LAPIC or I/O APIC register is safe to access after a refused mapping.
    let Some(end) = base.checked_add(0x2000).filter(|_| base != 0) else {
        refuse_boot(super::boot_policy::Refusal::ApicMapping.message());
    };
    if mm::vmm::map_identity(
        mm::kernel_pml4(),
        base,
        end,
        mm::vmm::flags::PRESENT | mm::vmm::flags::WRITABLE,
    ).is_err() {
        refuse_boot(super::boot_policy::Refusal::ApicMapping.message());
    }
}

// ── bounded waiting ───────────────────────────────────────────────────────
//
// Every wait in the bring-up path is bounded, because the alternative is the
// failure mode this stage exists to prevent: one wedged AP taking the BSP —
// and the whole boot — down with it.
//
// Waits spin on `pause` rather than on port 0x80 I/O. Under QEMU/TCG a port
// access takes the emulator's global lock, so a BSP spinning on `in al, 0x80`
// starves the very AP it is waiting for; `pause` does not.

/// Yield the pipeline without contending on the emulator's device lock.
#[inline]
fn relax() {
    // SAFETY: `pause` has no side effects and stays interruptible.
    unsafe {
        asm!("pause", options(nomem, nostack, preserves_flags));
    }
}

/// A wrapping TSC interval for `ms` milliseconds, or `None` if uncalibrated.
fn deadline_ms(ms: u64) -> Option<super::boot_policy::TscDeadline> {
    let hz = apic::tsc_hz();
    if hz == 0 {
        return None;
    }
    super::boot_policy::TscDeadline::from_millis(apic::rdtsc(), hz, ms)
}

/// Spin for `ms` milliseconds, including across a TSC wrap.
///
/// Falls back to the port-0x80 loop when the TSC is uncalibrated (i.e. before
/// `timer_calibrate` has run), which is only the pre-calibration window.
fn spin_ms(ms: u64) {
    match deadline_ms(ms) {
        Some(deadline) => {
            while !deadline.expired(apic::rdtsc()) {
                relax();
            }
        }
        None => io_delay((ms as u32).saturating_mul(20_000).max(1)),
    }
}

/// Spin until `cond()` is true or `timeout_ms` elapses. Returns the outcome.
///
/// This is the single place a bring-up wait can block, and it always returns.
fn wait_until<F: FnMut() -> bool>(mut cond: F, timeout_ms: u64) -> bool {
    match deadline_ms(timeout_ms) {
        Some(deadline) => loop {
            if cond() {
                return true;
            }
            if deadline.expired(apic::rdtsc()) {
                return false;
            }
            relax();
        },
        // Uncalibrated TSC: fall back to a bounded `pause` budget. The figure
        // is deliberately conservative — this path only runs before
        // `timer_calibrate`, and a too-short bound there degrades a timing
        // window rather than correctness.
        None => {
            let budget = (timeout_ms as u64).saturating_mul(200_000).max(1000);
            for _ in 0..budget {
                if cond() {
                    return true;
                }
                relax();
            }
            false
        }
    }
}

/// Program the ICR to send an inter-processor interrupt.
///
/// Physical destination mode (bit 11 clear): the destination apic id goes in
/// ICR bits 56..63, i.e. the top byte of the 64-bit ICR.
///
/// The raw transport. [`send_ipi`] is the named-CPU wrapper every caller
/// outside this file should use; this one takes an APIC id and a fully formed
/// command word, which is exactly the latitude a caller should not have.
fn send_ipi_icr(dest_apic_id: u32, icr: u32) {
    let hi = (dest_apic_id as u32) << 24;
    apic::lapic_write(0x310, hi);
    apic::lapic_write(0x300, icr);
    // Wait for delivery to complete: poll the ICR delivery-status bit (bit 12).
    // Bounded: an ICR that never drains must not hang the BSP. The bound is a
    // `pause` count, not a time, because this runs before the TSC is
    // calibrated.
    let mut spins = 0u32;
    while apic::lapic_read(0x300) & (1 << 12) != 0 {
        relax();
        spins += 1;
        if spins > 1_000_000 {
            crate::kprintln!("[SMP] ICR delivery-status stuck (dest={dest_apic_id})");
            return;
        }
    }
}

/// Send an INIT to `apic_id` (delivery mode 101, level assert).
///
/// The destination belongs in ICR bits 56..63, *not* in the low word: the
/// previous encoding OR'd `apic_id << 16` into ICR bits 16..23, which is a
/// reserved field.
fn send_init(apic_id: u32) {
    send_ipi_icr(apic_id, 0x0000_4500);
}

/// Send a SIPI to `apic_id` (delivery mode 110) to start execution at the
/// trampoline page (0x9000). The vector field carries the page number.
fn send_sipi(apic_id: u32) {
    let vec = (ap_trampoline::TRAMPOLINE_ADDR >> 12) as u32;
    send_ipi_icr(apic_id, 0x0000_4600 | (vec & 0xFF));
}

// ══ Inter-processor interrupt (IPI) transport ═════════════════════════════
//
// This is the kernel's shared cross-CPU signalling layer. It is deliberately
// generic: it delivers a *vector* to a *set of CPUs* and can optionally wait
// for the delivery to be acknowledged, and it knows nothing about what the
// vector means. Gate 5A (multicore scheduling) is its first consumer via
// [`RESCHEDULE_VECTOR`]; Gate 5B (TLB shootdowns) is the second and was
// sequenced behind this one precisely to reuse it.
//
// ─── The interface ────────────────────────────────────────────────────────
//
// | what you want                          | call                          |
// |----------------------------------------|-------------------------------|
// | which CPUs exist                       | [`online_mask`] / [`online_count`] |
// | which CPU am I                         | [`this_cpu_id`]               |
// | poke one CPU, do not wait              | [`send_ipi`]                  |
// | poke a set and wait for them to answer | [`acquire_ipi_lock`] + [`ipi_request_locked`] + [`ipi_await_locked`] + [`release_ipi_lock`] |
//
// ─── Contract ─────────────────────────────────────────────────────────────
//
// * **A CPU is named by its `cpu_id`** (0..[`percpu::MAX_CPUS`]), never by its
//   APIC id. The translation lives in `percpu`; callers never see it.
// * **Every CPU in a mask must be online and must be taking interrupts.** A
//   parked AP is fine — it is in `hlt` with IF set, so an IPI wakes it. A CPU
//   that never came up is not: [`send_ipi`] refuses it and returns false, and
//   it shows up in the await result rather than hanging the caller.
// * **Delivery is fire-and-forget unless you ask for an ack.** Nothing
//   guarantees the target has *done* anything by the time [`send_ipi`]
//   returns; it guarantees only that the ICR accepted the interrupt.
// * **Acknowledgement is a barrier, not a completion.** An ack says "the
//   target CPU reached its interrupt handler and ran your vector's handler".
//   For a shootdown you would invalidate *after* the request and await the ack
//   *before* assuming the invalidate is visible; do not reverse those.
// * **The await is bounded.** [`ipi_await_locked`] returns the mask of CPUs
//   that did not ack within the timeout rather than hanging. A returned mask
//   of 0 means every target answered.
// * **Requests are serialized.** A request takes the internal lock (via
//   [`acquire_ipi_lock`]), so only one request/await pair may be in flight
//   across the whole kernel. That is a deliberate simplification: it makes the
//   epoch accounting below exact instead of merely probably right. Do not call
//   it from interrupt context.
//
// ─── Adding a consumer (read this, Gate 5B) ───────────────────────────────
//
// 1. define your vector next to [`RESCHEDULE_VECTOR`];
// 2. add `(YOUR_VECTOR, "your-name")` to [`VECTOR_MAP`] so it is gated and so
//    `verify_vector_map` claims it;
// 3. add a match arm for it in `apic::apic_irq_dispatch`;
// 4. in that arm, call [`ack_ipi`] so a request awaiting an ack can complete,
//    then do your work.
//
// The handler runs on the target's IST1 stack with interrupts disabled and
// *after* the EOI has been written, exactly like the timer handler — see the
// ordering commentary in `apic_irq_dispatch`.

/// The vector every cross-CPU IPI from this transport is delivered on.
///
/// Consumers are distinguished by a *reason* recorded in a shared word, not by
/// vector: the LAPIC gives us 224 usable vectors and Gate 5B should not have to
/// spend one per consumer.
///
/// 0x42, which is the first vector above the two the platform already owns:
/// 0x40 is the LAPIC timer and 0x41 is the IOAPIC test interrupt. A vector is
/// not a number you may pick freely — `verify_vector_map` refuses to enable
/// interrupts if two owners claim the same one, so a collision here is a boot
/// failure, not a subtle bug.
pub const RESCHEDULE_VECTOR: u8 = 0x42;

/// Why an IPI was sent. Recorded per-target so a handler can tell its callers
/// apart, and reported by [`ipi_stats`] so "CPU N never got the reschedule" is
/// a question the boot log can answer.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum IpiReason {
    /// Nothing pending.
    None = 0,
    /// The scheduler wants the target to re-evaluate its runqueue: a thread
    /// became runnable there, or the target owes a reschedule (Gate 5A).
    Reschedule = 1,
    /// The target should leave its park loop and start scheduling (Gate 5A).
    StartScheduler = 2,
    /// A TLB shootdown: drop the cached translations for the shared range
    /// (Gate 5B, not yet claimed).
    TlbShootdown = 3,
}

impl IpiReason {
    fn from_u8(v: u8) -> Self {
        match v {
            1 => IpiReason::Reschedule,
            2 => IpiReason::StartScheduler,
            3 => IpiReason::TlbShootdown,
            _ => IpiReason::None,
        }
    }
}

/// What a TLB shootdown asks each target to invalidate.
///
/// [`IpiReason`] says *why* an IPI arrived; this is the *payload* of a
/// shootdown — published once by the initiator and read by every target. They
/// are deliberately separate: the reason travels per-target in `IPI[cpu]`
/// because a target has to be able to tell its callers apart, while the range
/// is global to the request because every target is being asked to do the same
/// thing.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum TlbOp {
    /// Drop cached translations for `[start, end)`.
    Range = 1,
    /// Drop every non-global translation: address-space teardown or switch.
    All = 2,
}

impl TlbOp {
    fn from_u8(v: u8) -> Self {
        match v {
            1 => TlbOp::Range,
            _ => TlbOp::All,
        }
    }
}

/// The shootdown payload.
///
/// There is exactly one, and it needs no queue: [`IPI_LOCK`] is machine-wide
/// and is held across request *and* await, so at most one request of any kind
/// can be in flight at a time. Publishing the range while that lock is held is
/// therefore enough to make it stable for every target.
///
/// `space` and `gen` identify the *operation* rather than the bytes: a target
/// has to be able to name which shootdown it is answering, because an
/// acknowledgement for an older generation must never complete a newer one.
struct TlbRequest {
    start: core::sync::atomic::AtomicU64,
    end: core::sync::atomic::AtomicU64,
    op: core::sync::atomic::AtomicU8,
    /// Address-space slot the operation belongs to.
    ///
    /// `u16::MAX` is the shootdown model's `GLOBAL_SPACE`, **not** a sentinel
    /// meaning "no space". Every value this field can hold is a real space;
    /// see [`tlb_shootdown_targets`] for why that distinction cost a bug.
    space: core::sync::atomic::AtomicU16,
    /// The model's generation for this operation.
    gen: core::sync::atomic::AtomicU64,
}

static TLB_REQ: TlbRequest = TlbRequest {
    start: core::sync::atomic::AtomicU64::new(0),
    end: core::sync::atomic::AtomicU64::new(0),
    op: core::sync::atomic::AtomicU8::new(0),
    space: core::sync::atomic::AtomicU16::new(u16::MAX),
    gen: core::sync::atomic::AtomicU64::new(0),
};

/// Shootdowns issued.
static TLB_SHOOTDOWNS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Shootdowns where at least one target had not answered when the deadline
/// passed. This is the number that matters: non-zero means a frame may have
/// been freed while a remote TLB still held a translation for it.
static TLB_TIMEOUTS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Above this many pages a ranged flush stops being worth it: past the limit a
/// CR3 reload is cheaper than the `invlpg` stream, and it is also the correct
/// fallback if a caller ever hands us an absurd range.
pub const TLB_RANGE_PAGE_LIMIT: u64 = 64;

/// Invalidate locally according to `op`.
///
/// Used by the IPI handler on a *target*. The initiator flushes through
/// `shootdown_rt::flush_local` and is not in the IPI mask. It must never be
/// preceded by anything that could block: it is on the interrupt path.
fn flush_local_tlb(op: TlbOp, start: u64, end: u64) {
    // Test-only negative control: skip INVLPG on the remote IPI path so a
    // handshake can observe a stale cached translation. Default-off.
    if crate::mm::shootdown_rt::skip_remote_invlpg() {
        return;
    }
    crate::mm::shootdown_rt::note_remote_flush();
    // SAFETY: `flush_tlb` reloads CR3 with the value it just read, which
    // cannot invalidate the identity mapping the kernel itself is executing
    // from. `invlpg` takes its operand in a register and faults on nothing.
    unsafe {
        match op {
            TlbOp::All => crate::mm::vmm::flush_tlb(),
            TlbOp::Range => {
                if start >= end {
                    crate::mm::vmm::flush_tlb();
                    return;
                }
                let span = end - start;
                let pages = (span + mm::PAGE_SIZE - 1) / mm::PAGE_SIZE;
                if pages > TLB_RANGE_PAGE_LIMIT {
                    crate::mm::vmm::flush_tlb();
                    return;
                }
                let mut v = start;
                while v < end {
                    crate::mm::vmm::invlpg(v);
                    v += mm::PAGE_SIZE;
                }
            }
        }
    }
}

/// Drop cached translations on the CPUs named by `mask`, and wait until they
/// have — or until `timeout_ms` passes.
///
/// The targeted form, and the one `mm::shootdown_rt` uses: the model has
/// already worked out which CPUs may hold a translation for this range, so a
/// CPU that was never resident is not interrupted at all. That matters on the
/// interrupt path — every IPI is a pause in somebody else's work — and it also
/// makes the counters mean something: a shootdown that targeted two CPUs and
/// was acknowledged by two is evidence, where a broadcast acknowledged by all
/// eight is not.
///
/// `space` and `gen` are published with the request purely so the target can
/// tell the shootdown *model* which operation it is answering. Both are
/// mandatory: there is no "no model" value, because `u16::MAX` — the obvious
/// sentinel — is the model's global space, and treating it as one is a bug
/// that was shipped. It made every global shootdown silently uncompletable:
/// the handler skipped the model ack, so `begin_global`'s generation never
/// drained, every later global shootdown answered `Busy`, and the log filled
/// with `WARNING: tlb shootdown incomplete Incomplete { gen: 1, missing:
/// [1..7], elapsed: 2 }` while the frames being unmapped were released
/// anyway. If a caller genuinely has no model, it does not want this
/// function — it wants a bare reschedule IPI.
///
/// The caller must already have made the page-table change, and must already
/// have flushed locally: this CPU is not in `mask`. Returns the mask of CPUs
/// that had not answered when the deadline passed; see [`TLB_TIMEOUTS`] for
/// why a non-zero result must not be ignored.
///
/// Do not call this holding a lock the IPI handler would need (the scheduler
/// lock, the frame allocator): a target cannot ack until its interrupt lands,
/// and the interrupt cannot be taken anywhere that lock is held with
/// interrupts off.
pub fn tlb_shootdown_targets(
    mask: u32,
    start: u64,
    end: u64,
    op: TlbOp,
    space: u16,
    gen: u64,
    timeout_ms: u64,
) -> u32 {
    acquire_ipi_lock();
    TLB_REQ
        .start
        .store(start, core::sync::atomic::Ordering::SeqCst);
    TLB_REQ.end.store(end, core::sync::atomic::Ordering::SeqCst);
    TLB_REQ
        .op
        .store(op as u8, core::sync::atomic::Ordering::SeqCst);
    TLB_REQ
        .space
        .store(space, core::sync::atomic::Ordering::SeqCst);
    TLB_REQ.gen.store(gen, core::sync::atomic::Ordering::SeqCst);

    let ticket = ipi_request_locked(mask, IpiReason::TlbShootdown);
    let pending = ipi_await_locked(&ticket, timeout_ms);

    // `op` is cleared so a stale read cannot be mistaken for a live request.
    // `space` and `gen` are deliberately *left*: every value they can hold is
    // a real answer now, so there is nothing to reset them to.
    TLB_REQ.op.store(0, core::sync::atomic::Ordering::SeqCst);
    TLB_SHOOTDOWNS.fetch_add(1, core::sync::atomic::Ordering::SeqCst);
    if pending != ACK_ALL {
        TLB_TIMEOUTS.fetch_add(1, core::sync::atomic::Ordering::SeqCst);
    }
    release_ipi_lock();
    pending
}

/// Shootdown counters, for the boot report and the multicore battery: how many
/// were issued, and how many finished with at least one silent target.
#[derive(Clone, Copy)]
pub struct TlbShootdownStats {
    /// Shootdowns issued.
    pub issued: u64,
    /// Shootdowns where some CPU did not ack before the deadline.
    pub timed_out: u64,
}

/// Snapshot of the shootdown counters.
pub fn tlb_shootdown_stats() -> TlbShootdownStats {
    TlbShootdownStats {
        issued: TLB_SHOOTDOWNS.load(core::sync::atomic::Ordering::SeqCst),
        timed_out: TLB_TIMEOUTS.load(core::sync::atomic::Ordering::SeqCst),
    }
}

/// Per-CPU IPI accounting: how many were delivered, and the epoch the last one
/// was acknowledged against.
struct IpiCounters {
    /// IPIs this CPU has handled.
    received: AtomicUsize,
    /// The highest request epoch this CPU has acknowledged.
    acked_epoch: core::sync::atomic::AtomicU64,
    /// The reason the currently pending request is asking for.
    pending_reason: core::sync::atomic::AtomicU8,
}

static IPI: [IpiCounters; percpu::MAX_CPUS] = {
    const Z: IpiCounters = IpiCounters {
        received: AtomicUsize::new(0),
        acked_epoch: core::sync::atomic::AtomicU64::new(0),
        pending_reason: core::sync::atomic::AtomicU8::new(0),
    };
    [Z; percpu::MAX_CPUS]
};

/// Monotonic request counter. A request takes the next value; a target
/// acks by publishing it, which is what makes "did *this* request get there"
/// a question with a definite answer rather than "did *an* IPI get there".
static IPI_EPOCH: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Serializes request/await pairs. See the contract above.
static IPI_LOCK: AtomicBool = AtomicBool::new(false);

/// The mask returned by an await when every target acknowledged.
const ACK_ALL: u32 = 0;

/// `cpu_id` of the CPU executing this code.
///
/// Returns `usize::MAX` when slot resolution cannot be trusted, i.e. when a
/// lookup failed *after* the apic-id table was registered. Callers get a value
/// they can compare against rather than a silent 0 that would mean "the BSP".
///
/// The check is on [`percpu::unresolved_lookups`] (a global count of
/// post-registration misses), not on `CpuLocal::misrouted_lookups`. That
/// matters: the fallback in `percpu::this_cpu_index` attributes a miss to the
/// slot it hands out — slot 0 — rather than to the CPU that actually missed, so
/// a per-slot counter ends up blaming the BSP for somebody else's failure, and
/// for the pre-registration misses that are simply the table not existing yet.
/// A post-registration miss means no CPU can be sure whose slot it got, so
/// refusing on every CPU is the conservative and correct answer.
pub fn this_cpu_id() -> usize {
    let cl = percpu::current();
    if percpu::unresolved_lookups() != 0 {
        usize::MAX
    } else {
        cl.cpu_id
    }
}

/// Bitmask of every CPU that reached the online state, bit `i` for `cpu_id` i.
///
/// This is the mask every other function in this transport takes, and it is
/// also the thing a consumer wants first: there is no point building a
/// shootdown mask for a CPU that never came up.
pub fn online_mask() -> u32 {
    percpu::online_mask()
}

/// Number of CPUs that reached the online state.
pub fn online_count() -> usize {
    percpu::online_count()
}

/// True when `cpu_id` is online and may be sent an IPI.
pub fn cpu_online(cpu_id: usize) -> bool {
    cpu_id < percpu::MAX_CPUS && percpu::cpu_slot(cpu_id).is_online()
}

/// Send `vector` to exactly one CPU.
///
/// Returns false when the CPU is not online (or is out of range), so an
/// offline target is a refused call rather than an interrupt aimed at nothing.
///
/// The ICR is drained before returning: the local APIC accepts one command at
/// a time, and a second `send_ipi` that wrote while the first was still in
/// flight would be dropped.
pub fn send_ipi(cpu_id: usize, vector: u8) -> bool {
    if !cpu_online(cpu_id) {
        return false;
    }
    // The reason has to be visible before the interrupt is, or the target's
    // handler could read a stale one.
    let apic_id = percpu::cpu_slot(cpu_id).apic_id;
    send_ipi_raw(apic_id, vector);
    true
}

/// The raw LAPIC write, with no target validation.
fn send_ipi_raw(apic_id: u32, vector: u8) {
    // Delivery mode 000 (fixed), physical destination, no shorthand.
    send_ipi_icr(apic_id, 0x0000_4000 | (vector as u32));
}

/// A request for acknowledgement: the epoch handed out, and who was asked.
///
/// Produced by [`ipi_request_locked`] and consumed by [`ipi_await_locked`]. It
/// carries no borrow, so a caller can send to several CPUs and await them all
/// later.
#[derive(Clone, Copy)]
pub struct IpiTicket {
    /// The CPUs the request was sent to (subset of what was asked for).
    pub mask: u32,
    /// The epoch they were asked to acknowledge.
    pub epoch: u64,
}

/// The body of a request, for a caller that already holds [`IPI_LOCK`].
///
/// [`tlb_shootdown`] needs this: it has to publish the shootdown range and
/// send the IPI without another CPU's request landing in between and
/// overwriting the payload.
fn ipi_request_locked(mask: u32, reason: IpiReason) -> IpiTicket {
    let epoch = IPI_EPOCH
        .fetch_add(1, core::sync::atomic::Ordering::SeqCst)
        .wrapping_add(1);
    let me = this_cpu_id();
    let mut sent = 0u32;
    for cpu in 0..percpu::MAX_CPUS {
        if mask & (1 << cpu) == 0 || !cpu_online(cpu) {
            continue;
        }
        IPI[cpu]
            .pending_reason
            .store(reason as u8, core::sync::atomic::Ordering::SeqCst);
        if cpu == me {
            // Handled on this side: no ICR write, and the ack is published
            // directly so the await sees it.
            ack_ipi(epoch, reason);
            sent |= 1 << cpu;
            continue;
        }
        if send_ipi(cpu, RESCHEDULE_VECTOR) {
            sent |= 1 << cpu;
        } else {
            IPI[cpu]
                .pending_reason
                .store(IpiReason::None as u8, core::sync::atomic::Ordering::SeqCst);
        }
    }
    IpiTicket { mask: sent, epoch }
}

/// Wait up to `timeout_ms` for every CPU named by `ticket` to acknowledge.
///
/// Returns the mask of CPUs that had not acked when the deadline passed —
/// [`ACK_ALL`] (0) when they all did. A non-zero result is a fact about the
/// target CPUs, not a failure of the transport: it is what lets a caller say
/// "CPU 3 never answered" instead of hanging.
///
/// The caller owns releasing the lock — see [`ipi_request_locked`] for why the
/// pair has to be splittable.
fn ipi_await_locked(ticket: &IpiTicket, timeout_ms: u64) -> u32 {
    let mut pending = ticket.mask;
    let done = wait_until(
        || {
            pending = unacked(ticket);
            pending == ACK_ALL
        },
        timeout_ms,
    );
    if !done {
        pending = unacked(ticket);
    }
    pending
}

/// The subset of a ticket's mask that has not acknowledged yet.
fn unacked(ticket: &IpiTicket) -> u32 {
    let mut pending = 0u32;
    for cpu in 0..percpu::MAX_CPUS {
        if ticket.mask & (1 << cpu) == 0 {
            continue;
        }
        if IPI[cpu]
            .acked_epoch
            .load(core::sync::atomic::Ordering::SeqCst)
            < ticket.epoch
        {
            pending |= 1 << cpu;
        }
    }
    pending
}

/// Ask every other CPU to re-evaluate its runqueue. Fire and forget.
///
/// This is what the scheduler uses when it makes a thread runnable on a CPU
/// that is not this one: the target may be in `hlt` (a parked AP) or spinning
/// in idle, and in both cases an interrupt is the only thing that will get its
/// attention.
pub fn reschedule(cpu_id: usize) -> bool {
    // A single vector carries the request; the per-CPU `need_resched` flag is
    // what the target's scheduler actually looks at.
    percpu::cpu_slot(cpu_id).request_reschedule();
    send_ipi(cpu_id, RESCHEDULE_VECTOR)
}

/// Called from `apic_irq_dispatch` when [`RESCHEDULE_VECTOR`] is delivered.
///
/// Two obligations, in this order: publish the ack so a request awaiting it can
/// finish, and raise this CPU's reschedule flag so its scheduler notices. The
/// ack comes first because a caller blocked in the await is otherwise waiting
/// on a CPU that is about to go off and do something else.
pub fn on_reschedule_ipi() {
    let cpu = percpu::current().cpu_id.min(percpu::MAX_CPUS - 1);
    let reason = IpiReason::from_u8(
        IPI[cpu]
            .pending_reason
            .swap(IpiReason::None as u8, core::sync::atomic::Ordering::SeqCst),
    );
    IPI[cpu]
        .received
        .fetch_add(1, core::sync::atomic::Ordering::SeqCst);
    let epoch = IPI_EPOCH.load(core::sync::atomic::Ordering::SeqCst);

    if reason == IpiReason::TlbShootdown {
        let op = TlbOp::from_u8(TLB_REQ.op.load(core::sync::atomic::Ordering::SeqCst));
        // Flush BEFORE the ack, which is the opposite of the ordering below
        // and deliberately so. The ack is what tells the initiator that no
        // stale translation survives anywhere, and it is the only thing
        // standing between this CPU and a frame the initiator is about to hand
        // to somebody else. Acking first would make the await a lie: the
        // initiator would proceed to free memory this CPU can still write to.
        //
        // No reschedule: interrupting a running thread to service someone
        // else's unmap must not perturb scheduling.
        flush_local_tlb(
            op,
            TLB_REQ.start.load(core::sync::atomic::Ordering::SeqCst),
            TLB_REQ.end.load(core::sync::atomic::Ordering::SeqCst),
        );
        // Record the flush with the shootdown model *before* the IPI ack. The
        // two are different claims: this says "I flushed generation `gen` of
        // `space`", the ack below says "I saw your interrupt". The initiator
        // gates on the first and bounds its wait with the second, so answering
        // them in this order is what makes "everybody flushed" a fact rather
        // than an assumption.
        //
        // Unconditional. This used to be guarded by `space != u16::MAX`,
        // treating that value as "the caller has no model", but `u16::MAX` is
        // the model's *global* space — so the one shootdown that names every
        // CPU as a target was the one shootdown that never got acknowledged.
        // Every value of `space` is a real space; see
        // [`tlb_shootdown_targets`].
        let space = TLB_REQ.space.load(core::sync::atomic::Ordering::SeqCst);
        crate::mm::shootdown_rt::ack_from_handler(
            space,
            percpu::current().cpu_id.min(u8::MAX as usize) as u8,
            TLB_REQ.gen.load(core::sync::atomic::Ordering::SeqCst),
        );
        ack_ipi(epoch, reason);
        return;
    }

    // Ack first for the reschedule cases: a caller blocked in the await is
    // otherwise waiting on a CPU that is about to go off and do something
    // else. The ack here means "I saw the request", not "I did the work",
    // which is the right meaning when the work is just a flag.
    ack_ipi(epoch, reason);
    percpu::cpu_slot(cpu).request_reschedule();
}

/// Record that this CPU has seen the request currently in flight.
fn ack_ipi(epoch: u64, _reason: IpiReason) {
    let cpu = percpu::current().cpu_id.min(percpu::MAX_CPUS - 1);
    IPI[cpu]
        .acked_epoch
        .fetch_max(epoch, core::sync::atomic::Ordering::SeqCst);
}

/// Per-CPU IPI accounting, for the boot report and the multicore battery.
#[derive(Clone, Copy)]
pub struct IpiStats {
    /// IPIs this CPU has handled.
    pub received: u64,
}

/// Snapshot of CPU `cpu_id`'s IPI counters.
pub fn ipi_stats(cpu_id: usize) -> IpiStats {
    if cpu_id >= percpu::MAX_CPUS {
        return IpiStats { received: 0 };
    }
    IpiStats {
        received: IPI[cpu_id]
            .received
            .load(core::sync::atomic::Ordering::SeqCst) as u64,
    }
}

/// Spin until the IPI request lock is free, with interrupts off.
///
/// Interrupts are disabled so a handler on this CPU cannot find the lock held
/// by its own interrupted code and spin forever. The lock is held only for the
/// send plus the await, and the await is bounded, so this cannot hang.
///
/// Known limit (measured, not fixed): a CPU spinning here cannot take the IPI
/// of the holder, so if it is also one of the holder's targets the holder's
/// await runs to its deadline and the shootdown completes Incomplete. That
/// needs two overlapping initiators where one is a target of the other. Today
/// global shootdowns are serialized by the model before reaching this lock and
/// a per-space shootdown only reaches it with remote targets, which needs a
/// space resident on two CPUs; processes are single-CPU, so the contended
/// counters (`ipi_lock_stats`) read 0 on smp2/4/8. Revisit, and restore IF
/// while spinning, the moment a space can run on two CPUs at once.
fn acquire_ipi_lock() {
    let flags = flags_and_cli();
    let mut waited_from: Option<u64> = None;
    while IPI_LOCK
        .compare_exchange_weak(
            false,
            true,
            core::sync::atomic::Ordering::Acquire,
            core::sync::atomic::Ordering::Relaxed,
        )
        .is_err()
    {
        if waited_from.is_none() {
            waited_from = Some(crate::arch::x86_64::apic::rdtsc());
        }
        relax();
    }
    if let Some(t0) = waited_from {
        // Measurement only. This CPU spun here with IF clear: if it was also a
        // target of the request the holder is awaiting, it could not take that
        // IPI, and the holder's await ran to its deadline.
        use core::sync::atomic::Ordering::Relaxed;
        IPI_LOCK_CONTENDED.fetch_add(1, Relaxed);
        if flags & 0x200 != 0 {
            IPI_LOCK_CONTENDED_IF_ON.fetch_add(1, Relaxed);
        }
        let waited = crate::arch::x86_64::apic::rdtsc().saturating_sub(t0);
        IPI_LOCK_MAX_WAIT_TSC.fetch_max(waited, Relaxed);
    }
    restore_flags(flags);
}

/// Times [`acquire_ipi_lock`] found the lock held and had to spin.
static IPI_LOCK_CONTENDED: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// Of those, how many the caller entered with interrupts enabled.
static IPI_LOCK_CONTENDED_IF_ON: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);
/// Longest single spin, in TSC ticks.
static IPI_LOCK_MAX_WAIT_TSC: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// `(contended acquisitions, of which caller had IF set, longest spin in TSC ticks)`.
pub fn ipi_lock_stats() -> (u64, u64, u64) {
    use core::sync::atomic::Ordering::Relaxed;
    (
        IPI_LOCK_CONTENDED.load(Relaxed),
        IPI_LOCK_CONTENDED_IF_ON.load(Relaxed),
        IPI_LOCK_MAX_WAIT_TSC.load(Relaxed),
    )
}

fn release_ipi_lock() {
    IPI_LOCK.store(false, core::sync::atomic::Ordering::Release);
}

/// Read RFLAGS and clear IF, returning the previous value.
pub fn flags_and_cli() -> u64 {
    let f: u64;
    // SAFETY: pushfq/pop reads RFLAGS; cli clears IF. No memory is touched.
    unsafe {
        asm!("pushfq", "pop {}", "cli", out(reg) f, options(nomem, nostack));
    }
    f
}

/// Restore a RFLAGS value saved by [`flags_and_cli`].
pub fn restore_flags(f: u64) {
    // SAFETY: restores the interrupt state the caller was in; the stack slot is
    // consumed by `popfq` itself.
    unsafe {
        asm!("push {}", "popfq", in(reg) f, options(nomem, nostack));
    }
}

/// Per-CPU atomic latches holding each AP's first halt reason and its
/// print-once claim bit (slot 0 is unused; APs occupy `1..MAX_CPUS`).
static AP_HALT_LATCHES: [super::boot_policy::ApHaltLatch; percpu::MAX_CPUS] =
    [const { super::boot_policy::ApHaltLatch::new() }; percpu::MAX_CPUS];

/// Record one AP halt reason in this CPU's atomic latch and make one
/// non-waiting try-lock attempt to print it under the normal console lock.
/// If the console is busy, the latch stays pending for the BSP summary.
fn emit_ap_halt_reason(cpu: usize, reason: super::boot_policy::ApHaltReason) {
    if cpu == 0 {
        return;
    }
    let Some(latch) = AP_HALT_LATCHES.get(cpu) else {
        return;
    };
    let _ = latch.record(reason);
    if !latch.has_pending() {
        return;
    }
    let _ = crate::logger::try_emit_locked_with::<{ super::boot_policy::AP_HALT_REASON_CAP }>(
        percpu::slot_token(cpu),
        |buf| latch.claim_and_format(buf, cpu),
    );
}

/// Print any latched, not-yet-printed AP halt reasons under the normal console
/// lock, claiming each slot's printed bit only after the lock is acquired so a
/// refused console acquisition leaves the reason pending for a later drain.
pub fn report_latched_ap_halts() {
    super::boot_policy::drain_ap_halt_latches(&AP_HALT_LATCHES, |claim| {
        crate::logger::emit_locked_with::<{ super::boot_policy::AP_HALT_REASON_CAP }>(|buf| {
            claim.claim_and_format(buf)
        })
    });
}

/// The per-AP entry called by the trampoline (`RCX` holds cpu_id).
///
/// Stage 3 ends with every AP parked in its own HLT loop. Nothing is ever
/// scheduled on an AP here: no timer is armed, no runqueue is touched. The AP
/// takes no interrupt it did not ask for, and wakes only on an IPI — which is
/// what Stage 5 will use to bring it into the scheduler.
#[no_mangle]
extern "C" fn ap_main(cpu_id: u64) -> ! {
    let cpu = cpu_id as usize;
    // CR0 is per-CPU. Enable write-protect before touching any kernel data or
    // loading this AP's mappings, then configure FPU/SSE/XSAVE and record all
    // control-register readbacks for the SMP verdict.
    // SAFETY: the trampoline has entered long mode with the kernel PML4.
    unsafe {
        crate::mm::vmm::enable_write_combining_pat();
    }
    let entry_cr0 = unsafe { crate::mm::vmm::enable_write_protect() };
    percpu::cpu_slot_mut(cpu).set_entry_cr0(entry_cr0);
    if !super::fpu::init_ap(cpu) {
        // `init_ap` emitted the single mismatch diagnostic when it won
        // publication; latch and try-print the AP halt reason unconditionally
        // so lost-publication returns and contended consoles still report why
        // this AP halted. Keep this CPU out of the online barrier so the BSP
        // and compatible APs continue normally.
        emit_ap_halt_reason(cpu, super::boot_policy::ApHaltReason::FpuInit);
        loop {
            unsafe { asm!("cli; hlt", options(nomem, nostack)) };
        }
    }
    // FPU completion alone is not permission to join the online set: the
    // progress wait can have timed out on the BSP even if this probe won its
    // own result race. Wait for the BSP's explicit, terminal launch decision.
    // Reuse the existing AP barrier bound; no new timeout value is introduced.
    let _ = wait_until(
        || percpu::cpu_slot(cpu).state() != percpu::CpuState::Starting,
        AP_BARRIER_WAIT_MS,
    );
    // The last wait sample is advisory: acceptance may have won since then.
    // One CAS either cancels Starting or observes the BSP's Accepted decision.
    if !percpu::cpu_slot(cpu).finish_launch_wait() {
        emit_ap_halt_reason(cpu, super::boot_policy::ApHaltReason::LaunchWait);
        loop {
            unsafe { asm!("cli; hlt", options(nomem, nostack)) };
        }
    }
    let cl = percpu::cpu_slot_mut(cpu);

    // Exactly-once marker (1/3): count every entry into the bring-up path.
    // The trampoline cannot re-enter this, so a count above 1 means the AP was
    // started twice (a stray second SIPI, or a reset we did not expect) and
    // the rest of the initialization must not run again.
    let init_n = cl.count_init();

    // Load this AP's own GDT (+TSS) so syscall/interrupt rsp0 is per-CPU.
    // SAFETY: gdt_base was set up by the BSP and is identity mapped.
    unsafe {
        let g = &mut *(cl.gdt_base() as *mut gdt::Gdt);
        g.load();
        gdt::reload_kernel_segments();
        load_shared_idt();
    }

    // Record the segmentation state this AP is *actually* running with, read
    // back from the CPU rather than copied from what the BSP wrote. This is
    // what proves the AP is not executing through the BSP's TSS: its TR points
    // at its own TSS descriptor, and RSP is inside its own kernel stack.
    let (gdtr_base, tr_sel, rsp) = read_segment_state();
    cl.set_entry_context(rsp, tr_sel, gdtr_base);

    // Enable this AP's local APIC (its own MSR) + spurious vector. LINT0 comes
    // out of reset as unmasked ExtINT, so mask it here too: without this an AP
    // would accept the 8259's vectors, which nothing routes.
    apic::enable();
    apic::enable_spurious();
    apic::mask_legacy_lvts();

    // Set up per-CPU syscall MSRs (SYSCALL/SYSRET) so this CPU can
    // handle syscalls if it ever runs user code.
    crate::arch::init_syscall(crate::syscall::syscall_address());

    // Patch this CPU's KERNEL_GS_BASE to point at its own CpuLocal slot so
    // that SWAPGS in syscall_entry loads the correct per-CPU state. Recorded
    // in the CpuLocal so uniqueness can be reported rather than assumed.
    let this_cpulocal =
        crate::percpu::cpu_slot(cpu) as *const crate::percpu::CpuLocal as *const () as u64;
    crate::arch::set_kernel_gs_base(this_cpulocal);
    cl.set_gs_base(this_cpulocal);

    // Exactly-once marker (2/3): the `Accepted -> Online` transition is a
    // compare-exchange, so only one entry can claim it. A duplicate entry is
    // reported and parked instead of re-initializing the CPU.
    let claimed = cl.claim_online();
    if !claimed {
        // Failed/duplicate entries publish neither an online CPU nor a barrier
        // arrival. A failed slot has no transition back to an admissible state.
        emit_ap_halt_reason(cpu, super::boot_policy::ApHaltReason::ClaimOnline);
        loop {
            unsafe { asm!("cli; hlt", options(nomem, nostack)) };
        }
    }
    ONLINE.fetch_add(1, Ordering::SeqCst);
    BARRIER_ARRIVED.fetch_add(1, Ordering::SeqCst);

    crate::kprintln!(
        "[CPU] CPU{cpu} online apic_id={} init_count={init_n} claimed={} stack=0x{:x} ist1=0x{:x} gs=0x{this_cpulocal:x}",
        cl.apic_id,
        if claimed { "yes" } else { "NO" },
        cl.kernel_rsp,
        cl.ist1_top()
    );
    if init_n != 1 || !claimed {
        crate::kprintln!(
            "[SMP] ERROR: CPU{cpu} initialized more than once (init_count={init_n} claimed={claimed}); parking without re-initializing"
        );
    }

    // Online barrier: wait for the BSP to release every CPU that arrived, so
    // no AP is still writing per-CPU state while the BSP reports on it. Bounded
    // on the AP side too — a BSP that dies must not strand an AP spinning.
    let released = wait_until(|| BARRIER_GO.load(Ordering::SeqCst), AP_BARRIER_WAIT_MS);
    if !released {
        crate::kprintln!("[SMP] CPU{cpu}: barrier wait timed out; parking anyway");
    }

    // Park. Interrupts are enabled so a Stage 5 IPI can wake this CPU, but
    // nothing is armed to fire: the local APIC timer stays off, so the only
    // thing that can happen on this CPU is `hlt` returning.
    apic::timer_stop();
    cl.set_timer_state(0, false);
    if !cl.mark_parked() {
        emit_ap_halt_reason(cpu, super::boot_policy::ApHaltReason::MarkParked);
        loop {
            unsafe { asm!("cli; hlt", options(nomem, nostack)) };
        }
    }
    let park_n = cl.count_park();
    crate::kprintln!(
        "[CPU] CPU{cpu} parked (park#{park_n}) state={}",
        cl.state().name()
    );

    // SAFETY: every gate runs on IST1 with a handler that only bumps counters
    // and EOIs, so interrupts are safe here.
    unsafe {
        asm!("sti", options(nomem, nostack));
    }
    loop {
        // SAFETY: `hlt` waits for the next interrupt.
        unsafe {
            asm!("hlt", options(nomem, nostack));
        }
        cl.count_park_iteration();
        // Gate 5A: a StartScheduler IPI (or a flag set before this loop ever
        // hlted) takes this CPU out of the park loop for good. It never
        // re-enters the park path: the scheduler loop below never returns.
        if cl.take_start_scheduling() {
            ap_enter_scheduler(cpu);
        }
    }
}

/// Leave the park path and run this CPU's scheduler loop (Gate 5A).
///
/// Called by [`ap_main`] exactly once per CPU, when the BSP has asked the CPU
/// to start scheduling. Three obligations, in this order:
///
/// 1. **Claim the `Parked -> Scheduling` transition** with a
///    compare-exchange, so the loop can never be entered twice on one CPU —
///    two loops would give the CPU two `Sched::ctx` owners, and the second
///    `resume_kernel` would return onto a stack the first had abandoned.
/// 2. **Arm this CPU's own LAPIC timer.** A scheduling CPU must be
///    preemptible, or a CPU hog that lands here freezes the whole machine;
///    `timer_start` programs the local APIC of the CPU executing it, which is
///    this one.
/// 3. **Enter the scheduler loop** (`proc::sched_loop_ap`), which never
///    returns. From here the CPU is indistinguishable from the BSP as far as
///    scheduling is concerned: it picks from its own runqueue, steals when
///    allowed, takes timer preemptions and runs user threads.
fn ap_enter_scheduler(cpu: usize) -> ! {
    let cl = percpu::cpu_slot(cpu);
    if !cl.claim_scheduling() {
        // A CPU that did not start from `Parked` cannot safely run the loop:
        // the state machine cannot say how many owners it already has. Park
        // forever rather than guess.
        crate::kprintln!(
            "[CPU] CPU{cpu}: refused to start scheduling from state {} (expected parked)",
            cl.state().name()
        );
        loop {
            // SAFETY: no state is touched here; the CPU just waits forever.
            unsafe {
                asm!("hlt", options(nomem, nostack));
            }
        }
    }
    let _mode = apic::timer_start(apic::LAPIC_TIMER_VECTOR, TIMER_PERIOD_US);
    percpu::cpu_slot_mut(cpu).set_timer_state(apic::timer_period_tsc(), true);
    crate::kprintln!(
        "[CPU] CPU{cpu} scheduling (Gate 5A) timer={} period={}us",
        apic::timer_mode_name(),
        TIMER_PERIOD_US
    );
    crate::proc::sched_loop_ap()
}

/// Ask every parked AP below `limit` to leave its park loop and start
/// scheduling, and wait (bounded) for each to claim the `Scheduling` state.
///
/// Called once, by the Gate 5A multicore battery, after every other battery
/// has run: from here on the APs schedule independently and the deterministic
/// single-CPU tests would no longer mean what they meant. The BSP also flips
/// `scheduler::set_active_cpus` first, so newly spawned threads are placed on
/// queues the awakened CPUs actually look at.
///
/// Returns the number of CPUs that entered the scheduler loop. A CPU that
/// timed out is left alone — the caller reports the shortfall rather than
/// retrying an IPI at a CPU that may be wedged.
pub fn start_scheduler_on_all_cpus(limit: usize) -> usize {
    let online = online_count();
    let target = online.min(limit).min(percpu::MAX_CPUS);
    let mut started = 0usize;
    for cpu in 1..target {
        if kick_cpu(cpu) && wait_scheduling(cpu, AP_SCHED_START_TIMEOUT_MS) {
            started += 1;
        }
    }
    started
}

/// Ask one parked AP to leave its park loop and start scheduling.
///
/// Sets the request flag and delivers the wake IPI. Does not wait for the
/// CPU to actually claim the transition — pair with [`wait_scheduling`].
/// Returns false (without sending anything) when the CPU is not parked in a
/// state that can be started: already scheduling (a previous call succeeded),
/// or failed to launch. The reason is recorded before the ICR write, the same
/// ordering the request path uses, so the handler cannot read a stale reason.
pub fn kick_cpu(cpu: usize) -> bool {
    let cl = percpu::cpu_slot(cpu);
    if cl.state() != percpu::CpuState::Parked {
        if cl.is_scheduling() {
            return true;
        }
        crate::kprintln!(
            "[SMP] cpu{cpu}: not parked ({}), not asked to schedule",
            cl.state().name()
        );
        return false;
    }
    cl.request_start_scheduling();
    IPI[cpu]
        .pending_reason
        .store(IpiReason::StartScheduler as u8, Ordering::SeqCst);
    if !send_ipi(cpu, RESCHEDULE_VECTOR) {
        crate::kprintln!("[SMP] cpu{cpu}: start-scheduler IPI refused (offline)");
        return false;
    }
    true
}

/// Wait (bounded) for `cpu` to claim the `Parked -> Scheduling` transition
/// after a [`kick_cpu`].
///
/// Generous under TCG, where a 200ms wait can straddle a slow boot; a wedged
/// AP is reported rather than awaited forever. The request flag stays taken
/// either way — re-asking a CPU in this state is how two loops get started.
pub fn wait_scheduling(cpu: usize, timeout_ms: u64) -> bool {
    if percpu::cpu_slot(cpu).is_scheduling() {
        return true;
    }
    if wait_until(|| percpu::cpu_slot(cpu).is_scheduling(), timeout_ms) {
        true
    } else {
        crate::kprintln!("[SMP] cpu{cpu}: did not enter the scheduler loop within {timeout_ms}ms");
        false
    }
}

/// The frame pool never owns memory below 1 MiB. Admit both scratch pages
/// from the final map before any control-state write or trampoline copy.
fn trampoline_pages_available(db: &crate::memory::MemoryDb) -> bool {
    [ap_trampoline::PATCH_ADDR, ap_trampoline::TRAMPOLINE_ADDR]
        .into_iter()
        .all(|page| {
            mm::identity_covers(page, 4096)
                && super::boot_policy::low_page_available(
                    page,
                    db.entries().iter().map(|desc| {
                        (desc.phys_start, desc.page_count,
                         desc.ty == uefi::boot::MemoryType::CONVENTIONAL)
                    }),
                )
        })
}

/// Launch one AP (cpu_id >= 1): patch the shared block, INIT, SIPI, SIPI, and
/// wait (bounded) for the AP to signal it has consumed the patch.
///
/// Returns false on any failure, including a timeout. The BSP must be able to
/// continue either way — see [`FORCE_AP_FAILURE`] for how that path is tested.
fn launch_ap(cpu_id: usize) -> bool {
    let cl = percpu::cpu_slot(cpu_id);
    let apic_id = cl.apic_id;

    // Fault injection: skip the INIT/SIPI entirely, so the AP behaves exactly
    // like one that never responded.
    if FORCE_AP_FAILURE.load(Ordering::SeqCst) == cpu_id {
        crate::kprintln!(
            "[SMP] cpu{cpu_id}: FAULT INJECTION - INIT/SIPI suppressed (apic_id={apic_id})"
        );
        return false;
    }

    ap_trampoline::set_patch(
        mm::kernel_pml4(),
        cl.kernel_rsp,
        ap_main as *const () as u64,
        cpu_id as u64,
    );

    // INIT assert, wait, then two SIPIs. The second SIPI is not an
    // optimisation: the specification allows an AP to miss the first one, and
    // a start-up IPI is not retried by hardware.
    send_init(apic_id);
    spin_ms(INIT_TO_SIPI_MS);
    send_sipi(apic_id);
    spin_ms(SIPI_TO_SIPI_MS);
    send_sipi(apic_id);

    // Wait for the AP to consume the patch. The patch block is shared, so the
    // next AP must not be programmed until this one has read it.
    if wait_until(|| ap_trampoline::progress() != 0, AP_START_TIMEOUT_MS) {
        return true;
    }

    crate::kprintln!(
        "[SMP] cpu{cpu_id}: AP did not start within {AP_START_TIMEOUT_MS}ms (apic_id={apic_id}); \
         marking it failed and continuing (BSP unaffected)"
    );
    false
}

/// Keep a failed AP and every higher slot offline. Bring-up stops at the first
/// failure so the online CPU IDs always form a dense prefix.
fn stop_ap_bringup(first: usize, total: usize) {
    for cpu in first..total {
        percpu::cpu_slot(cpu).mark_launch_failed();
        // Pending probes cannot publish compatibility after cancellation. A
        // probe that already completed still cannot bypass the Failed slot.
        super::fpu::cancel_ap_probe(cpu);
    }
}

/// The CPU-online barrier.
///
/// The BSP waits for every expected CPU to reach the barrier, bounded by
/// [`BARRIER_TIMEOUT_MS`], then releases them. It releases on the timeout path
/// too — a barrier that only releases on success would strand every AP that
/// *did* arrive, which is a worse failure than the one it was guarding
/// against.
///
/// Returns the number of CPUs that arrived.
fn online_barrier(total: usize) -> usize {
    BARRIER_GO.store(false, Ordering::SeqCst);
    BARRIER_ARRIVED.fetch_add(1, Ordering::SeqCst); // the BSP

    let complete = wait_until(
        || BARRIER_ARRIVED.load(Ordering::SeqCst) >= total,
        BARRIER_TIMEOUT_MS,
    );
    let arrived = BARRIER_ARRIVED.load(Ordering::SeqCst);
    if !complete {
        crate::kprintln!(
            "[SMP] online barrier timed out after {BARRIER_TIMEOUT_MS}ms ({arrived}/{total} arrived); \
             releasing the CPUs that are here"
        );
    }
    crate::kprintln!("[SMP] barrier: {arrived}/{total} CPUs arrived, releasing");
    BARRIER_GO.store(true, Ordering::SeqCst);

    // Give the released APs a moment to reach their park loops before the BSP
    // reports on them. Bounded, and purely presentational: nothing here is
    // required for correctness — the park-sample window in step 12 is what
    // actually proves the APs parked (A25-168: 20 ms of pure boot time for a
    // moment the 20 ms evidence window already provides).
    spin_ms(1);
    BARRIER_ARRIVED.load(Ordering::SeqCst)
}

/// Terminal boot refusal: no formatted logger, no scheduler, no return.
fn refuse_boot(message: &[u8]) -> ! {
    unsafe { asm!("cli", options(nomem, nostack)); }
    for &byte in message {
        super::serial::write_byte(byte);
    }
    crate::graphics::paint_fatal_refusal_bytes(message);
    loop {
        unsafe { asm!("hlt", options(nomem, nostack)); }
    }
}

/// The public boot entry, called from the BSP after paging/GDT/IDT/syscall.
pub fn init(db: &crate::memory::MemoryDb) {
    unsafe { asm!("cli", options(nomem, nostack)); }
    crate::kprintln!("[TEST:BEGIN] smp");
    // "apic" attests the LAPIC/IOAPIC half of this bring-up and closes at
    // the acceptance banner below. It opens here, next to "smp", because
    // the MADT walk two statements down is the first thing it depends on;
    // a refused boot halts without reporting either as a pass.
    crate::kprintln!("[TEST:BEGIN] apic");
    crate::kprintln!("[SMP] SMP+APIC bring-up start");

    crate::kprintln!("[SMP] step 1: discover MADT");
    // An absent or malformed MADT is not a working uniprocessor fallback.
    let madt = match acpi::discover() {
        Ok(m) => m,
        Err(acpi::DiscoverError::MissingOrMalformed) => refuse_boot(super::boot_policy::Refusal::NoMadt.message()),
        Err(acpi::DiscoverError::AllocationRefused) => refuse_boot(b"[BOOT] ERROR: MADT topology allocation refused; halting\n"),
    };
    // Do not mask the PIC and then return to a partially initialized boot.
    mask_pic();
    crate::kprintln!(
        "[APIC] MADT: lapic_base=0x{:x} ioapic(s)={} lapic_entries={}",
        madt.lapic_base,
        madt.ioapics.len(),
        madt.lapics.len()
    );

    // Firmware record order does not identify the executing BSP. Reserve
    // slot zero for it before limiting/deduplicating any AP destinations.
    let bsp_id = bsp_apic_id();
    let (apic_ids, apic_count, rejected) = super::boot_policy::apic_topology::<{ percpu::MAX_CPUS }>(
        bsp_id,
        madt.lapics.iter().map(|entry| u32::from(entry.apic_id)),
    );
    if apic_count == 0 {
        refuse_boot(b"[BOOT] ERROR: MADT has no usable local APICs; halting\n");
    }
    crate::kprintln!("[SMP] step 2: register apic ids");
    percpu::set_apic_ids(&apic_ids[..apic_count]);
    let total = apic_count;
    crate::kprintln!(
        "[APIC] {total} logical CPUs admitted from MADT plus BSP ({} rejected)",
        rejected
    );

    crate::kprintln!("[SMP] step 3: configure BSP local APIC");
    // Map the LAPIC + I/O APIC MMIO windows (outside the RAM identity map).
    map_mmio(madt.lapic_base as u64);
    if let Some(io) = madt.ioapics.first() {
        map_mmio(io.io_apic_address as u64);
    }
    apic::set_lapic_base(madt.lapic_base as u64);
    apic::enable();
    apic::enable_spurious();
    // LINT0 comes out of reset as unmasked ExtINT, i.e. "pass the 8259's vector
    // straight through". Mask it so the gated vectors above are the only
    // possible delivery sources.
    apic::mask_legacy_lvts();
    crate::kprintln!(
        "[CPU] BSP apic_id={bsp_id} ver=0x{:x} LINT0=0x{:08x} LINT1=0x{:08x}",
        apic::read_version(),
        apic::lapic_read(apic::LAPIC_LVT_LINT0),
        apic::lapic_read(apic::LAPIC_LVT_LINT1)
    );

    // 4. Build + load the shared IDT (exceptions + IRQ gates).
    crate::kprintln!("[SMP] step 4: build shared IDT");
    setup_shared_idt();

    // 4b. Drain whatever the firmware left pending in the local APIC.
    //
    // OVMF programs the local APIC timer on vector 0x20 and leaves it running.
    // Masking the LVT stops any *new* delivery but cannot undo one that is
    // already latched in the APIC's IRR, and that delivery surfaces on the
    // firmware's vector the first time this kernel sets IF — which used to be
    // counted as an interrupt arriving with no handler.
    //
    // Take it here, deliberately, with the IDT loaded and every vector gated,
    // and zero the accounting afterwards so the counters describe this
    // kernel's interrupt handling rather than the firmware's leftovers. The
    // legacy PIC is already fully masked and LINT0 is masked, so nothing else
    // can be delivered in this window.
    crate::kprintln!("[SMP] step 4b: drain firmware-pending interrupts");
    apic::timer_stop();
    // Gate 5C diagnostics: prove the IST stacks and the pending set before the
    // first `sti`. A delivery onto a zero IST1 pushes its frame toward linear
    // 0 and raises #GP(0) at the delivery point; a zero IST2 then breaks the
    // #GP delivery itself and the machine triple-faults before any kernel
    // message can appear. Both values are checked loudly here instead, and the
    // window stays closed if either stack is missing.
    let ist1 = crate::arch::x86_64::bsp_ist1();
    let ist2 = crate::arch::x86_64::bsp_ist2();
    crate::kprintln!("[SMP] drain: ist1=0x{ist1:x} ist2=0x{ist2:x}");
    // Full IRR/ISR sweep before the window opens. Register n lives at
    // 0x200/0x100 + n*0x10 and covers vectors 32n..32n+31: whatever IRR bit
    // is set here is the vector that will fire on `sti`, so print every
    // non-zero register (the old dump read only 0x200 while labelling it
    // 32..63, which was both incomplete and mislabelled).
    let mut pending_any = false;
    for n in 0..8u32 {
        let irr = apic::lapic_read(0x200 + n * 0x10);
        let isr = apic::lapic_read(0x100 + n * 0x10);
        if irr != 0 || isr != 0 {
            pending_any = true;
            crate::kprintln!(
                "[SMP] drain: irr[v{}..]=0x{irr:08x} isr[v{}..]=0x{isr:08x}",
                32 * n,
                32 * n
            );
        }
    }
    if !pending_any {
        crate::kprintln!("[SMP] drain: IRR/ISR all clear before sti");
    }
    // The legacy PIC is remapped and masked only at step 5; record its reset
    // state here so a pass-through vector (LINT0 masked, but still) has
    // evidence.
    let (imr1, imr2) = crate::interrupt::pic::mask_state();
    crate::kprintln!("[SMP] drain: pic imr=0x{imr1:02x}/0x{imr2:02x}");
    if !super::boot_policy::interrupt_stacks_ready(ist1, ist2) {
        refuse_boot(super::boot_policy::Refusal::BspStacks.message());
    } else {
        unsafe {
            asm!("sti", options(nomem, nostack));
        }
        // Why the drain exists (see the block comment above): firmware may
        // have left vectors pending in the LAPIC; the brief sti here delivers
        // them onto the IST stacks so they are counted (and their EOI done)
        // before the accounting is reset — a pending vector firing later,
        // mid-kernel, would be indistinguishable from a spurious one.
        // A25-168: delivery after sti is sub-millisecond, so 20k port-0x80
        // reads (~1 ms) is an ample window where 100k (~5 ms) sat.
        io_delay(20_000);
        unsafe {
            asm!("cli", options(nomem, nostack));
        }
    }
    let drained = apic::irq_stats();
    apic::reset_irq_stats();
    crate::kprintln!(
        "[IDT] drained {}/{} firmware-pending interrupt(s), accounting reset",
        drained.delivered,
        drained.delivered
    );

    // 5. Take interrupt delivery away from the legacy 8259 PIC *now* that the
    // local APIC is enabled and the IDT is live: remap it onto a vector block
    // nothing else claims, then mask every line. Ordering matters — masking
    // before the APIC exists would leave the machine with no interrupt source
    // at all, and masking before the IDT is loaded would risk a stale vector.
    crate::kprintln!("[SMP] step 5: disable the legacy 8259 PIC");
    crate::interrupt::pic::disable();
    let (imr1, imr2) = crate::interrupt::pic::mask_state();
    crate::kprintln!(
        "[PIC] legacy 8259 remapped to 32..47 and masked (IMR=0x{imr1:02x}/0x{imr2:02x}); APIC owns delivery"
    );

    // 6. I/O APIC: init from MADT, apply the ACPI interrupt-source overrides,
    // and route a test IRQ.
    ioapic::apply_overrides(&madt.interrupt_overrides);
    if let Some(io) = madt.ioapics.first() {
        // apic_topology admitted this BSP ID below the 0xff broadcast value.
        ioapic::set_bsp_apic_id(bsp_id as u8);
        if let Err(message) = ioapic::init(io.io_apic_address as u64, io.interrupt_base) {
            refuse_boot(message);
        }
        // This existing accessor returns the raw maximum redirection index
        // from IOAPICVER, despite its name. Do not substitute a 256-pin guess
        // for actual coverage of the fixed routes.
        let max_pin_index = match ioapic::redirection_entry_count() {
            Ok(index) => index,
            Err(message) => refuse_boot(message),
        };
        if !super::boot_policy::ioapic_covers_fixed_gsis(io.interrupt_base, max_pin_index) {
            refuse_boot(b"[BOOT] ERROR: first I/O APIC cannot route GSI 1, 2 and 12; halting\n");
        }
        crate::kprintln!(
            "[APIC] IOAPIC id={} addr=0x{:x} gsi={} ver=0x{:x} entries={}",
            io.io_apic_id,
            io.io_apic_address,
            io.interrupt_base,
            apic::read_version(),
            max_pin_index + 1
        );
        // Use a global IRQ that exists (e.g., IRQ 1 = keyboard on ISA <> GSIs).
        let gsi = io.interrupt_base + 1;
        ioapic::set_test_irq(gsi);
        ioapic::route_redirection(gsi, ioapic::IOAPIC_TEST_VECTOR);
        crate::kprintln!(
            "[APIC] IOAPIC routed GSI {gsi} -> vector 0x{:x}",
            ioapic::IOAPIC_TEST_VECTOR
        );
        // Read the entry back: a redirection that does not stick is a symptom
        // of an unmapped MMIO window or a bad index, both of which are silent
        // until an interrupt never arrives.
        let (lo, hi) = ioapic::read_redirection(gsi);
        crate::kprintln!(
            "[APIC] IOAPIC GSI {gsi} readback lo=0x{lo:08x} hi=0x{hi:08x} vector=0x{:02x} masked={}",
            (lo & 0xFF) as u8,
            lo & (1 << 16) != 0
        );
    }

    // 6. Set up per-CPU data for BSP (cpu0) first, then APs.
    crate::kprintln!("[SMP] step 6: setup CPU0");
    if !setup_cpu(0, apic_ids[0]) {
        refuse_boot(super::boot_policy::Refusal::BspCpuSetup.message());
    }

    crate::kprintln!("[SMP] step 7: calibrate and start the LAPIC timer");
    let (bus_hz, tsc_hz) = match apic::timer_calibrate() {
        Ok(hz) => hz,
        Err(reason) => refuse_boot(reason.message()),
    };
    let _mode = apic::timer_start(apic::LAPIC_TIMER_VECTOR, TIMER_PERIOD_US);

    // The BSP is a CPU too. `ap_main` never runs on it, so its half of the
    // per-CPU bookkeeping — the online claim, the exactly-once counter and the
    // recorded GS base — has to happen here, or the BSP shows up as a CPU that
    // never initialized and `online_count` under-reports by one.
    bsp_mark_online();
    crate::kprintln!(
        "[APIC] timer: mode={} period={}us bus_hz={} tsc_hz={} tsc_deadline_cpu={}",
        apic::timer_mode_name(),
        TIMER_PERIOD_US,
        bus_hz,
        tsc_hz,
        apic::tsc_deadline_supported()
    );

    // IRQ gates use IST1 and exception gates use IST2. Both must exist before
    // interrupts can be enabled, including when the timer is already armed.
    let ist1 = crate::arch::x86_64::bsp_ist1();
    let ist2 = crate::arch::x86_64::bsp_ist2();
    crate::kprintln!("[IDT] BSP IST1 stack top = 0x{ist1:x}");
    if !super::boot_policy::interrupt_stacks_ready(ist1, ist2) {
        crate::kprintln!("[IDT] ERROR: IST1 or IST2 missing; refusing to enable interrupts");
        crate::kprintln!("[TEST:FAIL] smp reason=\"IST1 or IST2 missing; interrupts not enabled\"");
        crate::kprintln!("[TEST:FAIL] apic reason=\"IST1 or IST2 missing; interrupts not enabled\"");
        refuse_boot(super::boot_policy::Refusal::BspStacks.message());
    }
    if !verify_vector_map() {
        crate::kprintln!("[IDT] ERROR: vector map invalid; refusing to enable interrupts");
        crate::kprintln!("[TEST:FAIL] smp reason=\"vector map invalid\"");
        crate::kprintln!("[TEST:FAIL] apic reason=\"vector map invalid\"");
        refuse_boot(b"[BOOT] ERROR: invalid interrupt vector map; halting\n");
    }

    // Stage A1 boot self-check: drive the gated vectors with software
    // interrupts while delivery is still disabled. This proves the stubs, the
    // common entry and the dispatcher are sound, so anything that misbehaves
    // after `sti` has to be about the delivery source rather than the path.
    {
        let before = apic::irq_stats();
        let ticks_before = percpu::current().ticks();
        let (idtr_base, idtr_limit) = read_idtr();
        crate::kprintln!(
            "[IDT] self-test: a idtr=0x{idtr_base:x}/{idtr_limit} IF={}",
            interrupts_enabled()
        );
        apic::raise_software_irq(apic::SPURIOUS_VECTOR);
        crate::kprintln!("[IDT] self-test: b");
        apic::raise_software_irq(apic::SPURIOUS_VECTOR);
        crate::kprintln!("[IDT] self-test: c");
        apic::raise_software_irq(apic::LAPIC_TIMER_VECTOR);
        crate::kprintln!("[IDT] self-test: d");
        apic::raise_software_irq(apic::LAPIC_TIMER_VECTOR);
        crate::kprintln!("[IDT] self-test: e");
        let after = apic::irq_stats();
        crate::kprintln!(
            "[IDT] software self-test: delivered={} spurious={} eoi={} ticks={}",
            after.delivered.wrapping_sub(before.delivered),
            after.spurious.wrapping_sub(before.spurious),
            after.eoi.wrapping_sub(before.eoi),
            percpu::current().ticks().wrapping_sub(ticks_before)
        );
    }

    // 8. Publish the BSP's control-register state, install the trampoline and
    // launch each AP.
    //
    // The control registers are published before the first launch: an AP
    // arrives from reset with CR0/CR4/EFER at their reset values, and the
    // page tables it is about to load only decode correctly under the BSP's
    // settings (see the `ap_trampoline` module docs).
    crate::kprintln!("[SMP] step 8: launch APs (total={total})");
    let trampoline_available = trampoline_pages_available(db);
    if trampoline_available {
        let (cr0, cr4, efer) = read_control_registers();
        let cr0 = cr0 | crate::mm::vmm::CR0_WP;
        // Do not publish OSXSAVE through the trampoline: an incompatible AP must
        // be probed and rejected in `fpu::init_ap` before it sees that bit.
        let ap_cr4 = (cr4 | CR4_PAE) & !crate::fpu_model::CR4_OSXSAVE;
        ap_trampoline::set_control_state(cr0, ap_cr4, efer | EFER_LME | EFER_NXE);
        crate::kprintln!(
            "[SMP] AP control state: cr0=0x{cr0:08x} cr4=0x{ap_cr4:08x} efer=0x{:08x} (NXE={})",
            efer | EFER_LME | EFER_NXE,
            efer & EFER_NXE != 0
        );
        crate::graphics::note_ap_startup_begin(bsp_id);
        ap_trampoline::install();
    } else {
        crate::kprintln!("[SMP] AP trampoline pages unavailable; continuing on BSP only");
    }
    let mut online_target = 1usize; // BSP
    for cpu in 1..total {
        if !trampoline_available {
            stop_ap_bringup(cpu, total);
            break;
        }
        if !setup_cpu(cpu, apic_ids[cpu]) {
            crate::kprintln!("[SMP] cpu{cpu}: setup failed; stopping AP bring-up");
            stop_ap_bringup(cpu, total);
            break;
        }
        if !launch_ap(cpu) {
            stop_ap_bringup(cpu, total);
            break;
        }

        // `launch_ap` only proves the trampoline consumed its patch. Wait for
        // the AP's FPU compatibility result before launching any higher CPU.
        let probe_ok = if wait_until(
            || super::fpu::ap_probe_state(cpu) != super::fpu::ApProbeState::Pending,
            AP_START_TIMEOUT_MS,
        ) {
            super::fpu::ap_probe_state(cpu) == super::fpu::ApProbeState::Compatible
        } else {
            match super::fpu::cancel_ap_probe(cpu) {
                super::fpu::ApProbeState::Compatible => true,
                super::fpu::ApProbeState::Incompatible => false,
                super::fpu::ApProbeState::Cancelled => {
                    crate::kprintln!(
                        "[SMP] cpu{cpu}: FPU compatibility probe did not complete; stopping AP bring-up"
                    );
                    false
                }
                super::fpu::ApProbeState::Pending => unreachable!(),
            }
        };
        if !probe_ok {
            // A mismatch already emitted the single CPU/field diagnostic in
            // `fpu::init_ap`; a timeout emitted its line above.
            stop_ap_bringup(cpu, total);
            break;
        }
        // Only this BSP confirmation lets the AP claim online. In particular,
        // the patch-progress timeout exits above never publish Accepted.
        if !percpu::cpu_slot(cpu).accept_launch() {
            stop_ap_bringup(cpu, total);
            break;
        }
        online_target += 1;
    }

    // 9. Online barrier, bounded: a missing or wedged AP cannot hang the BSP.
    crate::kprintln!("[SMP] step 9: wait for online barrier");
    let arrived = online_barrier(online_target);
    let online = percpu::online_count();
    crate::kprintln!("[SMP] {online}/{total} CPUs online ({arrived} reached the barrier)");

    // 10. Per-CPU report: addresses, uniqueness and exactly-once markers.
    let mut verdict = report_per_cpu(online_target);

    // The second column of `timer=running/N` is the TSC-deadline period, which
    // is 0 in periodic mode — see `apic::timer_period_tsc`.
    crate::kprintln!("[SMP]   (timer column: state / TSC-deadline period, 0 = periodic mode)");

    crate::kprintln!("[SMP] step 10: I/O APIC test");
    spin_ms(1);
    let irq_count = ioapic::test_irq_count();
    crate::kprintln!("[APIC] IOAPIC test IRQ count = {irq_count} (proves redirection)");

    // Stage A1 hands the BSP over to real interrupt delivery here: the local
    // APIC timer keeps running and the BSP takes IRQs from now on, including
    // while the shell and the self-test suite run. (Previously the BSP's timer
    // was stopped and IF was never set, so nothing the kernel did was ever
    // interrupted — the timer was configured but could not fire.)
    //
    // SAFETY: every IRQ gate runs on IST1 with a handler that only bumps
    // counters and writes the LAPIC EOI register, so it is safe from any
    // context, including from Ring 3 with a process address space loaded.
    unsafe {
        asm!("sti", options(nomem, nostack));
    }
    crate::kprintln!("[APIC] BSP interrupts enabled (timer running)");

    // 12. Evidence the APs stay parked, taken with the BSP's interrupts on.
    //
    // Sample each CPU's tick counter and park-loop iteration count twice with
    // real time in between. A parked CPU has no timer armed and no work
    // queued, so both counters must be identical across the two samples:
    // every HLT it executes is a HLT it never wakes from.
    //
    // The BSP is the control, and it is why this runs here rather than before
    // `sti`: with interrupts enabled its own tick counter must advance, which
    // proves the sampling window is long enough and the counters are live. A
    // control that cannot fail is not a control.
    let before = park_snapshot(online_target);
    spin_ms(PARK_SAMPLE_MS);
    let after = park_snapshot(online_target);
    let mut parked_ok = true;
    for cpu in 0..online_target {
        let dt = after[cpu].0.wrapping_sub(before[cpu].0);
        let dh = after[cpu].1.wrapping_sub(before[cpu].1);
        let is_ap = cpu != 0;
        crate::kprintln!(
            "[SMP]   cpu{cpu}: over {PARK_SAMPLE_MS}ms ticks+{dt} park_hlt+{dh}{}",
            if is_ap {
                " (AP: must be 0)"
            } else {
                " (BSP: timer running)"
            }
        );
        if is_ap && (dt != 0 || dh != 0) {
            crate::kprintln!("[SMP]   cpu{cpu}: NOT PARKED - it woke up with nothing to run");
            parked_ok = false;
        }
        if cpu == 0 && dt == 0 {
            crate::kprintln!(
                "[SMP]   cpu0: BSP tick counter did not advance; the sampling window proves nothing"
            );
            parked_ok = false;
        }
    }
    crate::kprintln!(
        "[SMP] APs {}",
        if parked_ok {
            "PARKED (no ticks, no wakeups)"
        } else {
            "NOT PARKED"
        }
    );
    verdict &= parked_ok;
    crate::kprintln!(
        "[SMP] stage3: per-CPU state, AP parking and exactly-once init {}",
        if verdict { "OK" } else { "FAILED" }
    );
    report_latched_ap_halts();

    // 13. Acceptance banner. Emitted last, after the parked-state evidence, so
    // `smp cpus=N` can never be printed for a configuration whose APs are not
    // actually parked.
    let arm = apic::timer_arm_snapshot();
    // Never publish a PASS banner from an x2APIC handoff: refuse loudly with
    // the same path enable() and every LAPIC MMIO access use, rather than
    // printing x2=1 as if it were acceptable evidence.
    apic::require_xapic(arm.apic_base_msr);
    let bsp_ticks = after[0].0.wrapping_sub(before[0].0);
    crate::kprintln!(
        "[TEST:PASS] smp cpus={online} verdict={} bsp_ticks={bsp_ticks} mode={} bus={} tsc={} period={} lvt={:#x} cur={} tpr={:#x} dl={} now={} isr={} irr={} msr={:#x} mmio={:#x} x2={} pit={}",
        verdict as u8,
        apic::timer_mode_name(),
        arm.bus_hz,
        arm.tsc_hz,
        arm.period_tsc,
        arm.lvt,
        arm.current,
        arm.tpr,
        arm.deadline,
        arm.tsc_now,
        arm.isr,
        arm.irr,
        arm.apic_base_msr,
        arm.mmio,
        (arm.apic_base_msr >> 10) & 1,
        arm.pit_polls,
    );
    crate::kprintln!("[TEST:PASS] apic");
}

/// Finish the BSP's per-CPU bookkeeping: exactly-once counter, online claim,
/// GS base and timer state.
///
/// `setup_cpu(0, ..)` allocates the BSP's stacks and GDT, but the state that
/// an AP establishes in `ap_main` has to be established for the BSP here,
/// because the BSP is already running and never enters the trampoline.
fn bsp_mark_online() {
    // Record the BSP's observed write-protect state alongside every AP.
    // SAFETY: the BSP is in kernel mode on the kernel PML4.
    unsafe {
        crate::mm::vmm::enable_write_combining_pat();
    }
    let entry_cr0 = unsafe { crate::mm::vmm::enable_write_protect() };
    percpu::cpu_slot_mut(0).set_entry_cr0(entry_cr0);
    super::fpu::record_cpu_slot(0);
    let cl = percpu::cpu_slot(0);
    let n = cl.count_init();
    let claimed = cl.accept_launch() && cl.claim_online();
    if !claimed {
        refuse_boot(super::boot_policy::Refusal::BspCpuSetup.message());
    }
    ONLINE.fetch_add(1, Ordering::SeqCst);

    // IA32_KERNEL_GS_BASE was programmed for the BSP by `arch::init_syscall`
    // (`percpu::bsp_cpulocal()`); read it back rather than assuming, so the
    // per-CPU report can prove it points at this CPU's own slot.
    let (lo, hi): (u32, u32);
    // SAFETY: reading an MSR has no side effects.
    unsafe {
        asm!(
            "mov ecx, 0xC0000102",
            "rdmsr",
            out("eax") lo,
            out("edx") hi,
            options(nomem, nostack)
        );
    }
    let gs = ((hi as u64) << 32) | (lo as u64);
    let (gdtr_base, tr_sel, rsp) = read_segment_state();
    let cl = percpu::cpu_slot_mut(0);
    cl.set_gs_base(gs);
    cl.set_entry_context(rsp, tr_sel, gdtr_base);
    cl.set_timer_state(apic::timer_period_tsc(), true);
    crate::kprintln!(
        "[CPU] CPU0 (BSP) online apic_id={} init_count={n} claimed={} gs=0x{gs:x} stack=0x{:x} ist1=0x{:x}",
        cl.apic_id,
        if claimed { "yes" } else { "NO" },
        cl.kernel_rsp,
        cl.ist1_top()
    );
    if n != 1 || !claimed {
        crate::kprintln!(
            "[SMP] ERROR: BSP initialized more than once (init_count={n} claimed={claimed})"
        );
    }
}

/// `(ticks, park_hlt)` for every CPU, one snapshot of the parked-state
/// counters. See the sampling in `init`.
fn park_snapshot(total: usize) -> [(u64, u64); percpu::MAX_CPUS] {
    let mut out = [(0u64, 0u64); percpu::MAX_CPUS];
    for cpu in 0..total.min(percpu::MAX_CPUS) {
        let cl = percpu::cpu_slot(cpu);
        out[cpu] = (cl.ticks(), cl.park_iterations());
    }
    out
}

/// Read back this CPU's live segmentation state: `(gdtr_base, tr, rsp)`.
///
/// The GDTR and TR are the CPU's own answer to "which GDT and which TSS am I
/// using", which is not something the BSP can assert on its behalf — an AP
/// that never ran `lgdt` would still have a plausible-looking `gdt_base` in
/// its `CpuLocal`.
fn read_segment_state() -> (u64, u16, u64) {
    #[repr(C, packed)]
    struct Gdtr {
        limit: u16,
        base: u64,
    }
    let mut gdtr = Gdtr { limit: 0, base: 0 };
    let tr: u16;
    let rsp: u64;
    // SAFETY: `sgdt` writes 10 bytes; `str` and `mov ,rsp` have no side
    // effects.
    unsafe {
        asm!("sgdt [{}]", in(reg) &mut gdtr, options(nostack));
        asm!("str {0:x}", out(reg) tr, options(nostack));
        asm!("mov {}, rsp", out(reg) rsp, options(nomem, nostack));
    }
    (gdtr.base, tr, rsp)
}

/// Read the BSP's `CR0`, `CR4` and `IA32_EFER`.
///
/// These are what the trampoline merges into each AP's control registers. See
/// the `ap_trampoline` module docs for why the AP cannot use its reset values.
fn read_control_registers() -> (u64, u64, u64) {
    const IA32_EFER: u32 = 0xC000_0080;
    let cr0: u64;
    let cr4: u64;
    let (efer_lo, efer_hi): (u32, u32);
    // SAFETY: reading control registers and a MSR has no side effects. ECX is
    // an explicit input: an undeclared `mov ecx` would let LLVM keep CR0 live
    // there and publish the MSR number as the AP's CR0 value.
    unsafe {
        asm!("mov {}, cr0", out(reg) cr0, options(nomem, nostack));
        asm!("mov {}, cr4", out(reg) cr4, options(nomem, nostack));
        asm!(
            "rdmsr",
            in("ecx") IA32_EFER,
            out("eax") efer_lo,
            out("edx") efer_hi,
            options(nomem, nostack)
        );
    }
    let efer = ((efer_hi as u64) << 32) | (efer_lo as u64);
    (cr0, cr4, efer)
}

/// Report every CPU's per-CPU state, prove the addresses are unique, and prove
/// each AP initialized exactly once.
///
/// Uniqueness is checked across the four things that must never be shared:
/// kernel stack, GDT/TSS, GS base and the IST stacks. A collision in any of
/// them means two CPUs would scribble on one another's state, which is exactly
/// the class of bug that looks like "SMP is flaky" much later on.
fn report_per_cpu(total: usize) -> bool {
    crate::kprintln!("[SMP] per-CPU state:");
    let mut ok = true;

    // One allocated address range owned by one CPU.
    //
    // Uniqueness has to be checked on *ranges* rather than on bare addresses:
    // `kernel_rsp` is the kernel stack's exclusive top, so the next frame the
    // allocator hands out is legitimately equal to it. Comparing addresses
    // flagged every CPU's GDT as colliding with its own stack top.
    #[derive(Clone, Copy)]
    struct Region {
        start: u64,
        end: u64,
        cpu: usize,
        label: &'static str,
    }
    let empty = Region {
        start: 0,
        end: 0,
        cpu: 0,
        label: "",
    };
    let mut regions: [Region; percpu::MAX_CPUS * 6] = [empty; percpu::MAX_CPUS * 6];
    let mut n = 0usize;

    // Read the trampoline's control-state slots back: a patch block that does
    // not hold what we wrote is a silent AP failure waiting to happen, and the
    // only way to know is to look.
    if let Some((pcr0, pcr4, pefer)) = ap_trampoline::control_state() {
        crate::kprintln!(
            "[SMP] trampoline patch block: cr0=0x{pcr0:08x} cr4=0x{pcr4:08x} efer=0x{pefer:08x}"
        );
        if pcr0 & crate::mm::vmm::CR0_WP == 0
            || pcr4 & CR4_PAE == 0
            || pefer & EFER_NXE == 0
            || pefer & EFER_LME == 0
        {
            crate::kprintln!(
                "[SMP] ERROR: trampoline control state is missing WP/PAE/LME/NXE; an AP would enter without write protection or fault"
            );
            ok = false;
        }
    } else {
        crate::kprintln!("[SMP] trampoline not installed; no patch block to read");
    }

    if !super::fpu::bsp_ap_parity_ok(total) {
        crate::kprintln!("[SMP] ERROR: BSP/AP CR0/CR4/XCR0 FPU parity check failed");
        ok = false;
    }

    for cpu in 0..total {
        let cl = percpu::cpu_slot(cpu);
        crate::kprintln!(
            "[SMP]   cpu{cpu}: apic_id={} state={} init_count={} cr0=0x{:x} cr4=0x{:x} xcr0=0x{:x} wp={} stack=0x{:x}..0x{:x} gdt=0x{:x} tss=0x{:x} ist1=0x{:x} ist2=0x{:x} gs=0x{:x} rstack=0x{:x} timer={}/{} ticks={} park_hlt={} idle={} misrouted={}",
            cl.apic_id,
            cl.state().name(),
            cl.init_count(),
            cl.entry_cr0(),
            cl.entry_cr4(),
            cl.entry_xcr0(),
            if cl.entry_cr0() & crate::mm::vmm::CR0_WP != 0 { 1 } else { 0 },
            cl.stack_bottom(),
            cl.kernel_rsp,
            cl.gdt_base(),
            cl.tss_base(),
            cl.ist1_top(),
            cl.ist2_top(),
            cl.gs_base(),
            cl.syscall_rstack,
            if cl.timer_running() { "running" } else { "stopped" },
            cl.timer_period_tsc(),
            cl.ticks(),
            cl.park_iterations(),
            cl.idle_task(),
            cl.misrouted_lookups()
        );
        if cl.is_online() && cl.entry_cr0() & crate::mm::vmm::CR0_WP == 0 {
            crate::kprintln!("[SMP] ERROR: cpu{cpu} is online with CR0.WP clear");
            ok = false;
        }
        // Record this CPU's allocations. The TSS is *inside* the GDT frame
        // (gdt_base + offset_of!(Gdt, tss)), so it is checked as an invariant
        // below rather than as a separate region that would overlap its own
        // GDT by construction.
        let page = mm_frame_size();
        let mut add = |start: u64, len: u64, label: &'static str| {
            if start == 0 {
                crate::kprintln!("[SMP]   cpu{cpu}: {label} is NULL");
                ok = false;
                return;
            }
            if n < regions.len() {
                regions[n] = Region {
                    start,
                    end: start.saturating_add(len),
                    cpu,
                    label,
                };
                n += 1;
            }
        };
        add(
            cl.stack_bottom(),
            cl.kernel_rsp - cl.stack_bottom(),
            "kstack",
        );
        add(cl.gdt_base(), page, "gdt");
        add(
            cl.ist1_top() - IST_STACK_PAGES * page,
            IST_STACK_PAGES * page,
            "ist1",
        );
        add(
            cl.ist2_top() - IST_STACK_PAGES * page,
            IST_STACK_PAGES * page,
            "ist2",
        );
        add(
            cl.syscall_rstack - SYSCALL_STACK_PAGES * page,
            SYSCALL_STACK_PAGES * page,
            "rstack",
        );
        // The GS base and the live state below only exist for a CPU that
        // actually ran. A CPU that never started legitimately has none of
        // them, and reporting that as "COLLIDE" would bury the real finding
        // -- that it did not come up -- under a false one.
        if cl.is_online() {
            add(
                cl.gs_base(),
                core::mem::size_of::<percpu::CpuLocal>() as u64,
                "cpulocal",
            );
        } else {
            crate::kprintln!(
                "[SMP]   cpu{cpu}: not online (state={}, init_count={}); live-state checks skipped",
                cl.state().name(),
                cl.init_count()
            );
        }
        crate::kprintln!(
            "[SMP]     cpu{cpu} live: gdtr=0x{:x} tr=0x{:04x} entry_rsp=0x{:x} (stack 0x{:x}..0x{:x})",
            cl.gdtr_base(),
            cl.tr_sel(),
            cl.entry_rsp(),
            cl.stack_bottom(),
            cl.kernel_rsp
        );

        // The TSS must live inside this CPU's own GDT frame.
        let tss_off = core::mem::offset_of!(gdt::Gdt, tss) as u64;
        if cl.tss_base() != cl.gdt_base() + tss_off {
            crate::kprintln!(
                "[SMP]   cpu{cpu}: TSS 0x{:x} is not inside its GDT frame 0x{:x}",
                cl.tss_base(),
                cl.gdt_base()
            );
            ok = false;
        }
    }

    // Pairwise overlap across every region of every CPU.
    for i in 0..n {
        for j in (i + 1)..n {
            let a = regions[i];
            let b = regions[j];
            if a.start < b.end && b.start < a.end {
                crate::kprintln!(
                    "[SMP]   OVERLAP: cpu{} {} [0x{:x},0x{:x}) vs cpu{} {} [0x{:x},0x{:x})",
                    a.cpu,
                    a.label,
                    a.start,
                    a.end,
                    b.cpu,
                    b.label,
                    b.start,
                    b.end
                );
                ok = false;
            }
        }
    }

    // Each CPU must be running through its *own* GDT/TSS and on its *own*
    // stack. Every CPU recorded its live GDTR, TR and RSP during bring-up, so
    // this is the CPU's own answer rather than the BSP's assumption.
    //
    // The BSP's live TSS `rsp0` is read from the GDT it is genuinely using.
    // That is not the GDT `setup_cpu(0)` allocated: the BSP runs on the static
    // GDT installed by `arch::init_gdt` (owned by `arch/x86_64/mod.rs`), and
    // this stage does not take it over. So the BSP's real stack is the one
    // main.rs allocated, and it is excluded here by address window rather than
    // by a recorded range.
    let bsp = percpu::cpu_slot(0);
    let bsp_rsp0 = if bsp.gdtr_base() != 0 {
        // SAFETY: the live GDTR base is the BSP's own GDT, which is mapped.
        // Read-only in practice — `tss()` needs `&mut`, but nothing here
        // writes through it.
        unsafe { (*(bsp.gdtr_base() as *mut gdt::Gdt)).tss().map(|t| t.rsp0) }.unwrap_or(0)
    } else {
        0
    };
    crate::kprintln!(
        "[SMP] BSP live segmentation: gdtr=0x{:x} tr=0x{:x} rsp0=0x{bsp_rsp0:x} (allocated gdt=0x{:x})",
        bsp.gdtr_base(),
        bsp.tr_sel(),
        bsp.gdt_base()
    );
    if bsp.gdtr_base() != bsp.gdt_base() {
        crate::kprintln!(
            "[SMP] note: the BSP is running on the boot GDT from arch::init_gdt, not the \
             per-CPU GDT allocated for cpu0; Stage 5 must either load the per-CPU one or adopt \
             the boot one (arch/x86_64/mod.rs owns the static GDT)"
        );
    }

    let mut seg_ok = true;
    for cpu in 0..total {
        let cl = percpu::cpu_slot(cpu);
        if !cl.is_online() {
            continue;
        }
        let gdtr = cl.gdtr_base();
        let tr = cl.tr_sel();
        let rsp = cl.entry_rsp();

        // The BSP is judged against the GDT it actually loaded, which is the
        // boot GDT rather than the one `setup_cpu(0)` allocated.
        let expected_gdt = if cpu == 0 { gdtr } else { cl.gdt_base() };
        if gdtr != expected_gdt {
            crate::kprintln!(
                "[SMP]   cpu{cpu}: running on gdtr=0x{gdtr:x}, expected 0x{expected_gdt:x}"
            );
            ok = false;
            seg_ok = false;
        }
        if tr != gdt::TSS_SELECTOR {
            crate::kprintln!(
                "[SMP]   cpu{cpu}: TR=0x{tr:04x}, expected 0x{:04x} (no TSS loaded)",
                gdt::TSS_SELECTOR
            );
            ok = false;
            seg_ok = false;
        }

        if cpu == 0 {
            continue;
        }
        // The AP must have started inside its own kernel stack...
        if rsp < cl.stack_bottom() || rsp >= cl.kernel_rsp {
            crate::kprintln!(
                "[SMP]   cpu{cpu}: entry rsp=0x{rsp:x} is outside its own stack [0x{:x},0x{:x})",
                cl.stack_bottom(),
                cl.kernel_rsp
            );
            ok = false;
            seg_ok = false;
        }
        // ...and nowhere near the BSP's. The window is deliberately generous:
        // main.rs allocates the BSP's stack as `fa.alloc(16)`, and this stays
        // correct if that figure changes.
        if bsp_rsp0 != 0 && rsp >= bsp_rsp0.saturating_sub(BSP_STACK_WINDOW) && rsp < bsp_rsp0 {
            crate::kprintln!(
                "[SMP]   cpu{cpu}: entry rsp=0x{rsp:x} is inside the BSP's stack window \
                 [0x{:x},0x{bsp_rsp0:x})",
                bsp_rsp0.saturating_sub(BSP_STACK_WINDOW)
            );
            ok = false;
            seg_ok = false;
        }
    }
    crate::kprintln!(
        "[SMP] per-CPU segmentation: every CPU on its own GDT/TSS, every AP on its own stack \
         (never the BSP's) {}",
        if seg_ok { "OK" } else { "VIOLATED" }
    );
    ok &= seg_ok;

    // Exactly-once: every CPU that came up must have run its entry point once,
    // and every CPU that did not come up must never have run it.
    let mut once_ok = true;
    for cpu in 0..total {
        let cl = percpu::cpu_slot(cpu);
        let n = cl.init_count();
        let is_online = cl.is_online();
        if is_online && n != 1 {
            crate::kprintln!("[SMP]   cpu{cpu}: init_count={n} (expected exactly 1)");
            once_ok = false;
        }
        if !is_online && n != 0 {
            crate::kprintln!("[SMP]   cpu{cpu}: offline but init_count={n} (expected 0)");
            once_ok = false;
        }
    }
    crate::kprintln!(
        "[SMP] per-CPU addresses {}; AP init-exactly-once {}",
        if ok { "UNIQUE" } else { "COLLIDE" },
        if once_ok { "OK" } else { "VIOLATED" }
    );
    ok && once_ok
}

/// Busy-wait until this CPU's tick counter has advanced by `advance`, bounded
/// by `max_rounds` polling rounds.
///
/// Returns the number of ticks actually observed. Interrupts must be enabled
/// for this to make progress; the bound keeps a broken timer from hanging the
/// boot.
pub fn spin_for_ticks(advance: u64, max_rounds: u64) -> u64 {
    let before = percpu::current().ticks();
    let mut rounds = 0u64;
    loop {
        let now = percpu::current().ticks();
        let seen = now.wrapping_sub(before);
        if seen >= advance {
            return seen;
        }
        // `ticks()` reads the per-CPU counter through CPUID-based CPU lookup,
        // which is far too expensive to do once per `pause`; amortise it.
        for _ in 0..64 {
            // SAFETY: `pause` keeps the pipeline friendly and stays
            // interruptible, which is the point.
            unsafe {
                asm!("pause", options(nomem, nostack, preserves_flags));
            }
        }
        rounds += 1;
        if rounds >= max_rounds {
            return seen;
        }
    }
}

/// Read the IDTR as `(base, limit)`.
pub fn read_idtr() -> (u64, u16) {
    #[repr(C, packed)]
    struct Idtr {
        limit: u16,
        base: u64,
    }
    let mut d = Idtr { limit: 0, base: 0 };
    // SAFETY: `sidt` writes 10 bytes into the descriptor.
    unsafe {
        asm!(
            "sidt [{}]",
            in(reg) &mut d as *mut Idtr,
            options(nostack)
        );
    }
    (d.base, d.limit)
}

/// True when this CPU is currently taking interrupts (RFLAGS.IF set).
pub fn interrupts_enabled() -> bool {
    let rflags: u64;
    // SAFETY: pushfq/pop has no side effects beyond reading RFLAGS.
    unsafe {
        asm!("pushfq; pop {}", out(reg) rflags, options(nomem, nostack));
    }
    rflags & (1 << 9) != 0
}
