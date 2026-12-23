//! x86_64 IDT (Interrupt Descriptor Table).
//!
//! Provides interrupt gates for hardware IRQs and exception handlers.
//! Each entry includes a 64-bit handler address, a kernel code segment
//! selector, an interrupt/stack-table-select (IST) index, and attributes
//! (present, DPL, gate type).
//!
//! Layout (256 entries, 16 bytes each = 4 KiB):
//! Entry layout:
//! ```text
//! [0:15]   offset_low
//! [16:31]  selector
//! [32:39]  ist + type_attr
//! [40:47]  zero
//! [48:63]  offset_mid
//! [64:95]  offset_high
//! [96:127] zero
//! ```

use core::arch::asm;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

// One-shot guest evidence for the user-DF exception regression. The exception
// entry records both the interrupted frame's DF and the live kernel DF; the
// scheduler loop records DF again after the non-returning resume path.
static DF_PROBE_ARMED: AtomicBool = AtomicBool::new(false);
static DF_PROBE_FRAME: AtomicU32 = AtomicU32::new(0);
static DF_PROBE_HANDLER: AtomicU32 = AtomicU32::new(0);
static DF_PROBE_CPU: AtomicU32 = AtomicU32::new(u32::MAX);
static DF_PROBE_SCHED_PENDING: [AtomicBool; crate::percpu::MAX_CPUS] =
    [const { AtomicBool::new(false) }; crate::percpu::MAX_CPUS];
static DF_PROBE_SCHEDULER: [AtomicU32; crate::percpu::MAX_CPUS] =
    [const { AtomicU32::new(0) }; crate::percpu::MAX_CPUS];
static DF_PROBE_SCHED_SEEN: [AtomicU32; crate::percpu::MAX_CPUS] =
    [const { AtomicU32::new(0) }; crate::percpu::MAX_CPUS];
static DF_PROBE_SCHED_INVALID: AtomicBool = AtomicBool::new(false);

/// Evidence captured by one armed user-DF fault probe.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct DfProbeResults {
    /// Nonzero when the CPU-pushed user frame carried DF=1.
    pub frame_df: u32,
    /// Nonzero when the Rust exception handler still saw live DF=1.
    pub handler_df: u32,
    /// CPU that took the fault (`u32::MAX` when unresolved).
    pub cpu: u32,
    /// Number of scheduler-loop observations (exactly one is required).
    pub scheduler_seen: u32,
    /// Nonzero when the scheduler loop still saw live DF=1 after resume.
    pub scheduler_df: u32,
}

/// Arm and reset the one-shot DF fault probe.
pub(crate) fn arm_df_fault_probe() {
    DF_PROBE_FRAME.store(0, Ordering::Release);
    DF_PROBE_HANDLER.store(0, Ordering::Release);
    DF_PROBE_CPU.store(u32::MAX, Ordering::Release);
    DF_PROBE_SCHED_INVALID.store(false, Ordering::Release);
    for pending in &DF_PROBE_SCHED_PENDING {
        pending.store(false, Ordering::Release);
    }
    for observed in &DF_PROBE_SCHEDULER {
        observed.store(0, Ordering::Release);
    }
    for seen in &DF_PROBE_SCHED_SEEN {
        seen.store(0, Ordering::Release);
    }
    DF_PROBE_ARMED.store(true, Ordering::Release);
}

/// Disarm future faults without erasing evidence already consumed by the
/// exception handler. The next arm resets all slots.
pub(crate) fn cancel_df_fault_probe() {
    DF_PROBE_ARMED.store(false, Ordering::Release);
}

/// Read the one-shot probe evidence.
pub(crate) fn df_probe_results() -> DfProbeResults {
    let scheduler_seen = DF_PROBE_SCHED_SEEN.iter().fold(0u32, |sum, seen| {
        sum.saturating_add(seen.load(Ordering::Acquire))
    });
    let scheduler_df = if DF_PROBE_SCHED_INVALID.load(Ordering::Acquire) {
        u32::MAX
    } else {
        DF_PROBE_SCHEDULER.iter().fold(0u32, |sum, observed| {
            sum.saturating_add(observed.load(Ordering::Acquire))
        })
    };
    DfProbeResults {
        frame_df: DF_PROBE_FRAME.load(Ordering::Acquire),
        handler_df: DF_PROBE_HANDLER.load(Ordering::Acquire),
        cpu: DF_PROBE_CPU.load(Ordering::Acquire),
        scheduler_seen,
        scheduler_df,
    }
}

fn live_rflags() -> u64 {
    let flags: u64;
    // SAFETY: pushfq/pop reads RFLAGS without changing memory or registers
    // other than the named output.
    unsafe {
        asm!("pushfq; pop {}", out(reg) flags, options(nostack));
    }
    flags
}

/// Observe the terminating Ring-3 #PF path if the one-shot probe is armed.
fn observe_user_df_fault(vector: u64, from_user: bool, frame_rflags: u64) {
    if vector != 14 || !from_user || !DF_PROBE_ARMED.swap(false, Ordering::AcqRel) {
        return;
    }
    DF_PROBE_FRAME.store(
        u32::from(frame_rflags & crate::sched_model::RFLAGS_DF != 0),
        Ordering::Release,
    );
    DF_PROBE_HANDLER.store(
        u32::from(live_rflags() & crate::sched_model::RFLAGS_DF != 0),
        Ordering::Release,
    );
    let cpu = crate::arch::x86_64::smp::this_cpu_id();
    DF_PROBE_CPU.store(cpu as u32, Ordering::Release);
    if let Some(pending) = DF_PROBE_SCHED_PENDING.get(cpu) {
        pending.store(true, Ordering::Release);
    } else {
        DF_PROBE_SCHED_INVALID.store(true, Ordering::Release);
    }
}

/// Observe DF in the scheduler loop after `aios_resume_kernel` returns.
pub(crate) fn observe_scheduler_df() {
    let cpu = crate::arch::x86_64::smp::this_cpu_id();
    let Some(pending) = DF_PROBE_SCHED_PENDING.get(cpu) else {
        DF_PROBE_SCHED_INVALID.store(true, Ordering::Release);
        return;
    };
    if !pending.swap(false, Ordering::AcqRel) {
        return;
    }
    DF_PROBE_SCHEDULER[cpu].store(
        u32::from(live_rflags() & crate::sched_model::RFLAGS_DF != 0),
        Ordering::Release,
    );
    DF_PROBE_SCHED_SEEN[cpu].store(1, Ordering::Release);
}

/// Returns true if the given exception vector pushes a hardware error code
/// on the stack in 64-bit mode.
pub fn exception_has_error_code(vector: u8) -> bool {
    matches!(vector, 8 | 10 | 11 | 12 | 13 | 14 | 21 | 29)
}

/// Full interrupt/exception frame including saved GPRs.
///
/// This is the frame that the Rust handler receives. `SavedRegs` and the
/// internal vector slot are filled by the exception entry assembly; `frame`
/// begins with the CPU-pushed error code and hardware frame.
#[repr(C)]
pub struct ExceptionFrame {
    pub gpr: SavedRegs,
    pub vector: u64,
    pub frame: InterruptFrame,
}

/// All 15 general-purpose registers saved by the exception entry stub.
#[repr(C)]
pub struct SavedRegs {
    pub r15: u64,
    pub r14: u64,
    pub r13: u64,
    pub r12: u64,
    pub rbp: u64,
    pub rbx: u64,
    pub r11: u64,
    pub r10: u64,
    pub r9: u64,
    pub r8: u64,
    pub rax: u64,
    pub rcx: u64,
    pub rdx: u64,
    pub rsi: u64,
    pub rdi: u64,
}

const _: () = {
    assert!(core::mem::size_of::<SavedRegs>() == 15 * 8);
    assert!(core::mem::align_of::<SavedRegs>() == 8);
};

/// The CPU-pushed interrupt frame, in `#[repr(C)]` layout.
///
/// Stubs ensure a uniform layout by pushing a synthetic error code (0) for
/// vectors that the CPU does not push an error code for. After the stub,
/// the frame is always:
///   [0]  error_code
///   [8]  RIP
///   [16] CS
///   [24] RFLAGS
///   [32] RSP (user, if privilege change)
///   [40] SS  (user, if privilege change)
#[repr(C)]
pub struct InterruptFrame {
    pub error_code: u64,
    pub rip: u64,
    pub cs: u64,
    pub rflags: u64,
    pub user_rsp: u64,
    pub user_ss: u64,
}

const _: () = {
    assert!(
        core::mem::size_of::<InterruptFrame>() == 48,
        "InterruptFrame must be 6 × u64 = 48 bytes"
    );
    assert!(core::mem::align_of::<InterruptFrame>() == 8);
    assert!(core::mem::offset_of!(InterruptFrame, error_code) == 0);
    assert!(core::mem::offset_of!(InterruptFrame, rip) == 8);
    assert!(core::mem::offset_of!(InterruptFrame, cs) == 16);
    assert!(core::mem::offset_of!(InterruptFrame, rflags) == 24);
    assert!(core::mem::offset_of!(InterruptFrame, user_rsp) == 32);
    assert!(core::mem::offset_of!(InterruptFrame, user_ss) == 40);
};

const _: () = {
    assert!(
        core::mem::size_of::<SavedRegs>() == 15 * 8,
        "SavedRegs must be 15 × u64 = 120 bytes"
    );
    assert!(
        core::mem::size_of::<ExceptionFrame>() == 120 + 8 + 48,
        "ExceptionFrame must be SavedRegs + vector + InterruptFrame = 176 bytes"
    );
    assert!(core::mem::offset_of!(ExceptionFrame, gpr) == 0);
    assert!(core::mem::offset_of!(ExceptionFrame, vector) == 120);
    assert!(core::mem::offset_of!(ExceptionFrame, frame) == 128);
    // Offsets the exception entry assembly depends on (see `exception_common`).
    assert!(core::mem::offset_of!(SavedRegs, r15) == 0);
    assert!(core::mem::offset_of!(SavedRegs, rcx) == 88);
    assert!(core::mem::offset_of!(SavedRegs, rdi) == 112);
};

/// IDT entry (interrupt gate / trap gate), 16 bytes.
#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct IdtEntry {
    pub offset_low: u16,
    pub selector: u16,
    pub ist: u8,
    pub type_attr: u8,
    pub offset_mid: u16,
    pub offset_high: u32,
    pub zero: u32,
}

impl IdtEntry {
    pub const fn absent() -> Self {
        IdtEntry {
            offset_low: 0,
            selector: 0,
            ist: 0,
            type_attr: 0,
            offset_mid: 0,
            offset_high: 0,
            zero: 0,
        }
    }

    /// Create an interrupt gate (IF cleared on entry).
    pub const fn interrupt_gate(selector: u16, handler: u64, ist: u8) -> Self {
        IdtEntry {
            offset_low: handler as u16,
            selector,
            ist,
            type_attr: 0x8E, // present | DPL=0 | 32-bit interrupt gate
            offset_mid: (handler >> 16) as u16,
            offset_high: (handler >> 32) as u32,
            zero: 0,
        }
    }

    /// Create a trap gate (IF preserved on entry).
    pub const fn trap_gate(selector: u16, handler: u64, ist: u8) -> Self {
        IdtEntry {
            offset_low: handler as u16,
            selector,
            ist,
            type_attr: 0x8F, // present | DPL=0 | 32-bit trap gate
            offset_mid: (handler >> 16) as u16,
            offset_high: (handler >> 32) as u32,
            zero: 0,
        }
    }
}

/// IDT pointer (IDTR).
#[repr(C, packed)]
pub struct IdtDescriptor {
    pub limit: u16,
    pub base: u64,
}

/// Decode page-fault error code bits (Intel SDM Vol 3, §6.15).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct PageFaultError {
    pub present: bool,
    pub write: bool,
    pub user: bool,
    pub rsver: bool,
    pub nx: bool,
    pub reserved: bool,
    pub instruction: bool,
}

impl PageFaultError {
    pub fn from_raw(err: u64) -> Self {
        PageFaultError {
            present: err & (1 << 0) != 0,
            write: err & (1 << 1) != 0,
            user: err & (1 << 2) != 0,
            rsver: err & (1 << 3) != 0,
            nx: err & (1 << 4) != 0,
            reserved: err & (1 << 5) != 0,
            instruction: err & (1 << 6) != 0,
        }
    }
}

/// True when a kernel-mode fault looks like a failed access to user memory
/// rather than a kernel bug.
///
/// Only called while the syscall window is open, so the only untrusted
/// addresses the kernel can be touching are the ones the process supplied.
fn is_user_access_fault(vector: u64, cr2: u64) -> bool {
    match vector {
        // Page fault: a user-range fault address means a user pointer.
        14 => cr2 <= crate::mm::usercopy::USER_TOP,
        // General protection: no fault address is reported, but inside the
        // syscall window this is a noncanonical user pointer.
        13 => true,
        _ => false,
    }
}

/// Common exception handler — called from per-vector stubs via
/// `exception_common` assembly entry.
///
/// RCX = vector number (1st MS ABI parameter)
/// RDX = pointer to ExceptionFrame (2nd MS ABI parameter, which contains
///       the saved GPRs followed by the CPU-pushed InterruptFrame)
///
/// The interrupt frame is always uniform (48 bytes) because stubs push a
/// synthetic error code for vectors that the CPU does not push one for.
/// All GPRs are saved by the common entry assembly before calling Rust.
#[no_mangle]
pub extern "C" fn generic_exception_handler(vector: u64, frame: *mut ExceptionFrame) -> bool {
    // SAFETY: exception_common saved a valid pointer to the ExceptionFrame
    // (saved GPRs + CPU-pushed InterruptFrame) in RDX before calling us.
    // The frame layout is uniform because stubs push a synthetic error code
    // for non-error-code vectors.
    let frame = unsafe { &mut *frame };
    let ifm = &frame.frame;
    let rip = ifm.rip;
    let cs = ifm.cs;
    let rflags = ifm.rflags;
    let err = ifm.error_code;
    let from_user = (cs & 0x3) == 0x3;
    // Capture one-shot evidence before diagnostics, formatting, or copies.
    observe_user_df_fault(vector, from_user, rflags);

    let cr2: u64;
    unsafe {
        asm!("mov {}, cr2", out(reg) cr2, options(nostack));
    }

    // A guarded kernel read (currently the remote TLB handshake in the timer
    // ISR) publishes the exact RIP of its load before touching user memory.
    // A fault there is an expected race with a concurrent unmap, not a kernel
    // bug: skip to the read's fixup with a failure sentinel in RAX. Without
    // this, a CPL-0 #PF with no syscall window halts the CPU with the timer
    // interrupt still in service — the observed smp4 stop.
    if vector == 14 && !from_user {
        if let Some(fixup_ip) = crate::mm::shootdown_rt::take_handshake_fixup(rip) {
            frame.frame.rip = fixup_ip;
            frame.gpr.rax = u64::MAX;
            return true;
        }
    }

    let name = if (vector as usize) < EXCEPTION_NAMES.len() {
        EXCEPTION_NAMES[vector as usize]
    } else {
        "Unknown"
    };

    // Decode page-fault error bits for richer diagnostics.
    let pf_err_str: Option<[u8; 64]> = if vector == 14 {
        let pf = PageFaultError::from_raw(err);
        let mut s = [0u8; 64];
        let mut i = 0;
        if pf.present {
            s[i..i + 8].copy_from_slice(b"PRESENT ");
            i += 8;
        }
        if pf.write {
            s[i..i + 6].copy_from_slice(b"WRITE ");
            i += 6;
        }
        if pf.user {
            s[i..i + 5].copy_from_slice(b"USER ");
            i += 5;
        }
        if pf.rsver {
            s[i..i + 6].copy_from_slice(b"RSVER ");
            i += 6;
        }
        if pf.nx {
            s[i..i + 3].copy_from_slice(b"NX ");
            i += 3;
        }
        if pf.reserved {
            s[i..i + 9].copy_from_slice(b"RESERVED ");
            i += 9;
        }
        if pf.instruction {
            s[i..i + 6].copy_from_slice(b"INSTR ");
        }
        Some(s)
    } else {
        None
    };

    if from_user {
        crate::kprintln!(
            "exception: vector={vector} (0x{vector:x}) CR2=0x{cr2:x} RIP=0x{rip:x} CS=0x{cs:x} ERR=0x{err:x} ({name}) — killing user process"
        );
        crate::proc::exit_current(-1i64);
    }

    // A fault taken at CPL 0 while the kernel is dereferencing *user* memory is
    // not a kernel bug: the process handed us a bad pointer. Kill the caller
    // instead of halting, which is what the user-copy layer depends on —
    // probe/read/write of a hostile pointer must not take the kernel down.
    //
    // This is scoped to the syscall window, the only place the kernel touches
    // addresses it does not control, and to the two vectors a bad user pointer
    // can raise: #PF on a user-range address, and #GP (typically a
    // noncanonical address, which reports no fault address).
    if crate::percpu::current().in_syscall() && is_user_access_fault(vector, cr2) {
        crate::kprintln!(
            "exception: vector={vector} (0x{vector:x}) CR2=0x{cr2:x} RIP=0x{rip:x} ERR=0x{err:x} ({name}) — bad user pointer in syscall, killing process"
        );
        crate::arch::leave_syscall_window();
        crate::proc::exit_current(-1i64);
    }

    // Kernel-mode fault: this is a kernel bug. Print diagnostics and halt.
    // Guard the MMIO read: if the LAPIC base was never set it would fault
    // again inside the handler and take the CPU down before we print anything.
    let apic_id = if crate::arch::x86_64::apic::is_initialized() {
        crate::arch::x86_64::apic::read_id()
    } else {
        0
    };
    let pf_str = pf_err_str.as_ref().map(|s| {
        let end = s.iter().position(|&b| b == 0).unwrap_or(s.len());
        core::str::from_utf8(&s[..end]).unwrap_or("")
    });
    if vector == 14 {
        let pf_detail = pf_str.unwrap_or("");
        crate::logger::emit_fatal(format_args!(
            "EXCEPTION vector={vector} (0x{vector:x}) CR2=0x{cr2:x} RIP=0x{rip:x} CS=0x{cs:x} RFLAGS=0x{rflags:x} ERR=0x{err:x} ({name}) [{pf_detail}] apic=0x{apic_id:x} — halting"
        ));
        crate::graphics::paint_fatal_exception(
            vector,
            cr2,
            format_args!(
                "EXCEPTION vector={vector} (0x{vector:x}) CR2=0x{cr2:x} RIP=0x{rip:x} CS=0x{cs:x} RFLAGS=0x{rflags:x} ERR=0x{err:x} ({name}) [{pf_detail}] apic=0x{apic_id:x} — halting"
            ),
        );
    } else {
        crate::logger::emit_fatal(format_args!(
            "EXCEPTION vector={vector} (0x{vector:x}) CR2=0x{cr2:x} RIP=0x{rip:x} CS=0x{cs:x} RFLAGS=0x{rflags:x} ERR=0x{err:x} ({name}) apic=0x{apic_id:x} — halting"
        ));
        crate::graphics::paint_fatal_exception(
            vector,
            cr2,
            format_args!(
                "EXCEPTION vector={vector} (0x{vector:x}) CR2=0x{cr2:x} RIP=0x{rip:x} CS=0x{cs:x} RFLAGS=0x{rflags:x} ERR=0x{err:x} ({name}) apic=0x{apic_id:x} — halting"
            ),
        );
    }
    loop {
        unsafe {
            core::arch::asm!("hlt", options(nomem, nostack));
        }
    }
}

// Common exception entry assembly.
//
// This is the single target all per-vector stub fragments jump to.
// Entry state: RSP points at the stack vector slot; no GPR was modified.
//
// It:
// 1. Saves all 15 GPRs (building a SavedRegs)
// 2. Leaves RSP pointing at the start of ExceptionFrame
//    (SavedRegs + vector + InterruptFrame)
// 3. Aligns RSP to 16 bytes and provides 32 bytes of MS ABI shadow space
// 4. Calls generic_exception_handler(vector, &ExceptionFrame)
// 5. Never returns — the Rust handler terminates, halts, or repairs the frame.
//
// SavedRegs layout (15 entries, 120 bytes):
//   r15(0), r14(8), r13(16), r12(24), rbp(32), rbx(40),
//   r11(48), r10(56), r9(64), r8(72), rax(80), rcx(88), rdx(96), rsi(104), rdi(112)
//
// ExceptionFrame = SavedRegs (120 bytes), vector (8 bytes), then
// InterruptFrame (48 bytes). The vector lives on the stack so every
// interrupted GPR, including RCX, is preserved verbatim.
core::arch::global_asm!(
    r#"
    .text
    .global exception_common
    .align 16

exception_common:
    # RSP = stack vector slot; every GPR still holds interrupted state.

    # Ring 3 may set DF with `std`. Exception delivery preserves it, and every
    # kernel copy/string instruction would then run backwards. Clear the live
    # flag before touching the frame; the CPU-pushed RFLAGS above RSP still
    # carries the interrupted value, so a normal iretq restores the user's DF.
    cld

    # Drop NT, IOPL, RF, DF and AC from the *live* RFLAGS before anything here
    # can execute an `iretq`. A trap or interrupt gate clears IF and TF but
    # preserves NT and RF, so a Ring 3 context that raised them with `popfq`
    # delivers them to the kernel; IRET in IA-32e with EFLAGS.NT set attempts
    # a task switch, which is unsupported, so it faults #GP(0) in ring 0
    # rather than returning. `apic_irq_common` does the same thing for the
    # same reason. The pair is balanced and touches no GPR, so it is safe
    # before the save below; the hardware frame sits above RSP and keeps the
    # original image for the handler to report.
    pushfq
    and qword ptr [rsp], {sanitize_mask}
    popfq

    # Save all 15 GPRs in reverse declaration order so r15 lands at offset 0.
    push rdi
    push rsi
    push rdx
    push rcx
    push rax
    push r8
    push r9
    push r10
    push r11
    push rbx
    push rbp
    push r12
    push r13
    push r14
    push r15

    # RSP is now the ExceptionFrame base. Every GPR is saved, so rax/rdx/rcx
    # are free to use as scratch. R15 keeps the frame base across the call:
    # it is callee-saved, and its original value is restored from the frame
    # below before IRET.
    mov rax, rsp
    mov r15, rax

    # The interrupted RSP is not guaranteed to be 16-byte aligned, so align
    # explicitly rather than relying on a fixed offset.
    and rsp, -16
    sub rsp, 32             # Microsoft x64 ABI shadow space

    # Call generic_exception_handler(vector, &ExceptionFrame)
    mov rcx, [rax + 120]    # arg1 (RCX) = stack vector slot
    mov rdx, rax            # arg2 (RDX) = &ExceptionFrame

    call generic_exception_handler

    # AL=true means the handler repaired the frame (a guarded user read
    # faulted). R15 still holds the frame base; pop the 15 saved GPRs in
    # reverse push order, skip the stack vector and error code (#PF pushes a
    # real one, other vectors get a synthetic one from the stub), then return to the fixup
    # RIP with the handler's sentinel in RAX and the fault frame's RFLAGS
    # (including AC when SMAP was enabled at the fault) restored by IRET.
    test al, al
    jz .Lexception_halt
    mov rsp, r15
    pop r15
    pop r14
    pop r13
    pop r12
    pop rbp
    pop rbx
    pop r11
    pop r10
    pop r9
    pop r8
    pop rax
    pop rcx
    pop rdx
    pop rsi
    pop rdi
    add rsp, 16             # skip the vector slot and error code before IRET
    iretq

.Lexception_halt:
    # Should never reach here — handler kills or halts the process.
    hlt
    jmp exception_common
"#,
    sanitize_mask = const crate::sched_model::RFLAGS_KERNEL_ENTRY_MASK,
);

extern "C" {
    /// Common exception entry assembly (see global_asm above).
    fn exception_common();
}

/// Public accessor for the exception_common symbol address.
pub fn exception_common_addr() -> u64 {
    exception_common as *const () as u64
}

pub static mut STUBS: [u8; 32 * 16] = [0u8; 32 * 16];

/// Build a 16-byte exception stub that:
/// 1. For vectors without a CPU error code, pushes a synthetic error code (0)
/// 2. Pushes the vector on the stack without modifying any GPR
/// 3. Jumps to `exception_common`, which saves all GPRs and calls the handler
///
/// The common-entry stack is uniform:
///   [0]  vector
///   [8]  error_code  (real or synthetic 0)
///   [16] RIP
///   [24] CS
///   [32] RFLAGS
///   [40] user_rsp (if privilege change)
///   [48] user_ss  (if privilege change)
pub fn make_exception_stub(vector: u8, stub_addr: u64, handler: u64) -> [u8; 16] {
    debug_assert!(vector < 0x80, "push imm8 only encodes vectors below 0x80");
    let mut stub = [0u8; 16];
    let mut n = 0usize;

    if !exception_has_error_code(vector) {
        // push 0 (synthetic error code) — 2 bytes: 6a 00
        stub[n] = 0x6A;
        stub[n + 1] = 0x00;
        n += 2;
    }

    // push imm8 vector — 2 bytes: 6a vec. Sign extension is harmless for 0..31.
    stub[n] = 0x6A;
    stub[n + 1] = vector;
    n += 2;

    // jmp rel32 (5 bytes) to exception_common
    stub[n] = 0xE9;
    let from = stub_addr + n as u64 + 5;
    let rel = (handler as i64) - (from as i64);
    stub[n + 1..n + 5].copy_from_slice(&(rel as i32).to_le_bytes());

    stub
}

/// Build a 16-byte IRQ stub that pushes the vector and jumps to `handler`,
/// WITHOUT pushing a synthetic error code.
///
/// # How this differs from the exception stubs
///
/// The two entry paths have deliberately different conventions because the two
/// kinds of event have different hardware frames:
///
/// |                    | exception stub                    | IRQ stub            |
/// |--------------------|-----------------------------------|---------------------|
/// | vector delivery    | `push imm8` (no GPR clobber)      | `push imm8`         |
/// | synthetic err code | `push 0` for non-error vectors    | never               |
/// | entry point        | `exception_common`                | `apic_irq_common`   |
/// | frame seen by Rust | `ExceptionFrame` (176 B)          | `IrqFrame` (152 B)  |
/// | return             | kills/halts or repaired `iretq`   | `iretq`             |
///
/// Hardware interrupts never push an error code, so an IRQ stub must not push
/// a synthetic one either: `apic_irq_common` returns with `iretq` through the
/// raw hardware frame. That frame is a uniform five qwords (rip, cs, rflags,
/// rsp, ss) because every IRQ gate is installed with IST index 1, so delivery
/// always switches stacks and therefore always pushes SS:RSP — see
/// `apic_irq_common` for what that means for the return path.
///
/// Both entry paths push the vector so that **no register is modified before it
/// is saved**. A repaired exception return must preserve the interrupted RCX
/// just as an interrupt return does.
///
/// `push imm8` sign-extends, so this encoding only serves vectors < 0x80.
pub fn make_irq_stub(vector: u8, stub_addr: u64, handler: u64) -> [u8; 16] {
    let mut stub = [0u8; 16];
    debug_assert!(
        vector < 0x80,
        "push imm8 sign-extends; vectors >= 0x80 need push imm32"
    );
    // push imm8 (2 bytes) — sign-extended to 64 bits, popped by the entry code
    stub[0] = 0x6A;
    stub[1] = vector;
    // jmp rel32 (5 bytes)
    stub[2] = 0xE9;
    let from = stub_addr + 7;
    let rel = (handler as i64) - (from as i64);
    stub[3..7].copy_from_slice(&(rel as i32).to_le_bytes());
    stub
}

/// The IDT itself: 256 entries × 16 bytes = 4 KiB.
#[repr(align(16))]
pub struct Idt {
    pub entries: [IdtEntry; 256],
}

impl Idt {
    pub const fn empty() -> Self {
        Idt {
            entries: [IdtEntry::absent(); 256],
        }
    }

    /// Set an interrupt gate entry that switches to the given IST (1..=7) on
    /// delivery. This is used to run our IRQ handlers on a dedicated, image-free
    /// stack instead of the interrupted task's stack.
    pub fn set_interrupt_ist(&mut self, vector: usize, handler: u64, selector: u16, ist: u8) {
        self.entries[vector] = IdtEntry::interrupt_gate(selector, handler, ist);
    }

    /// Set a trap gate entry.
    pub fn set_trap(&mut self, vector: usize, handler: u64, selector: u16) {
        self.entries[vector] = IdtEntry::trap_gate(selector, handler, 0);
    }

    /// Install an exception gate on the early boot IDT: `#DF` (vector 8) runs
    /// as an interrupt gate on [`DOUBLE_FAULT_IST`] so a stack overflow or
    /// `#DF` between `arch::init_idt` and `smp::setup_shared_idt` switches onto
    /// a dedicated stack instead of triple-faulting; all other vectors remain
    /// trap gates (`IST = 0`).
    pub fn set_boot_exception(&mut self, vector: u8, handler: u64, selector: u16) {
        if vector == DOUBLE_FAULT_VECTOR {
            self.set_interrupt_ist(vector as usize, handler, selector, DOUBLE_FAULT_IST);
        } else {
            self.set_trap(vector as usize, handler, selector);
        }
    }

    /// Load the IDT via `lidt`.
    pub unsafe fn load(&self) {
        let base = self as *const Idt as u64;
        let limit = (core::mem::size_of::<Idt>() - 1) as u16;
        let desc = IdtDescriptor { limit, base };
        asm!(
            "lidt [{}]",
            in(reg) &desc as *const IdtDescriptor,
            options(nostack)
        );
    }
}

/// Number of exception vectors.
pub const EXCEPTION_VECTORS: usize = 32;

/// Double-fault exception vector (`#DF`, Intel SDM Vol. 3 §6.15).
pub const DOUBLE_FAULT_VECTOR: u8 = 8;

/// Dedicated TSS IST index (1-based) reserved for `#DF` on the early boot IDT.
pub const DOUBLE_FAULT_IST: u8 = 3;

/// Exception names for diagnostics.
pub const EXCEPTION_NAMES: [&str; 32] = [
    "Divide-by-zero",       // 0
    "Debug",                // 1
    "NMI",                  // 2
    "Breakpoint",           // 3
    "Overflow",             // 4
    "Bound-range",          // 5
    "Invalid-opcode",       // 6
    "Device-not-available", // 7
    "Double-fault",         // 8
    "Coprocessor-segment",  // 9
    "Invalid-TSS",          // 10
    "Segment-missing",      // 11
    "Stack-fault",          // 12
    "General-protection",   // 13
    "Page-fault",           // 14
    "Reserved",             // 15
    "x87-FP",               // 16
    "Alignment-check",      // 17
    "Machine-check",        // 18
    "SIMD-FP",              // 19
    "Virtualization",       // 20
    "Control-protection",   // 21
    "Reserved",             // 22
    "Reserved",             // 23
    "Reserved",             // 24
    "Reserved",             // 25
    "Reserved",             // 26
    "Reserved",             // 27
    "Hypervisor-injection", // 28
    "VMM-communication",    // 29
    "Security",             // 30
    "Reserved",             // 31
];
