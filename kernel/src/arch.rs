pub mod x86_64;

#[cfg(target_arch = "x86_64")]
use x86_64::X8664 as Current;

#[allow(dead_code)]
pub mod aarch64;

pub trait Architecture {
    fn name() -> &'static str;
    fn initialize();
    fn serial_read_byte() -> Option<u8>;
    fn serial_write(what: &str);
    fn serial_write_byte(byte: u8);
    fn shutdown() -> !;
    fn reboot() -> !;
    fn init_gdt(kernel_stack_top: u64);
    fn init_idt();
    fn load_idt(idt_base: u64, idt_limit: u16);
    fn enable_interrupts();
    fn disable_interrupts();
    fn halt();
    fn init_syscall(entry: u64);
    fn set_kernel_gs_base(cpulocal: u64);
    /// Undo the syscall entry's `swapgs` when the epilogue will not run.
    ///
    /// Must be a no-op when the CPU is not inside the syscall window.
    fn leave_syscall_window();
    fn jump_user(
        ctx: &mut KernelCtx,
        cr3: u64,
        stack_top: u64,
        entry: u64,
        argc: u64,
        argv: u64,
    ) -> u64;
    fn resume_kernel(ctx: &KernelCtx, code: u64) -> !;
}

/// Saved kernel context for the Ring-3 entry/exit pair.
///
/// The kernel targets `x86_64-unknown-uefi`, which uses the **Microsoft x64**
/// calling convention. Its nonvolatile (callee-saved) integer set is
/// **RBX, RBP, RDI, RSI, R12–R15** plus RSP. `aios_jump_user` is reached by a
/// plain `call`, so the compiler is entitled to keep live values in every one
/// of those registers across it — and `aios_resume_kernel` resumes the
/// function that made that call, so all of them must come back unchanged.
///
/// The previous layout held only RBX/RBP/R12–R15: the System V set. That left
/// RDI and RSI unsaved even though the whole user→syscall→resume path
/// clobbers them, which is why the exit path was optimizer-sensitive (see the
/// comments on `X8664::jump_user`).
///
/// XMM6–XMM15 are also nonvolatile under this ABI but are deliberately not
/// saved: the kernel is built without floating point or SIMD state and the
/// emitted image contains no XMM reference at all. Introducing vector code
/// that keeps values live across a call requires extending this struct.
///
/// Every offset below is asserted at compile time, and the assembly addresses
/// these fields through `offset_of!` rather than literal constants, so a
/// layout change cannot silently desynchronise the two.
#[derive(Debug, Default, Clone, Copy)]
#[repr(C)]
pub struct KernelCtx {
    pub rbx: u64, // 0
    pub rbp: u64, // 8
    pub rdi: u64, // 16
    pub rsi: u64, // 24
    pub r12: u64, // 32
    pub r13: u64, // 40
    pub r14: u64, // 48
    pub r15: u64, // 56
    pub rsp: u64, // 64  — the caller's RSP, i.e. `ret` restores it
    pub rip: u64, // 72  — the resume point inside `aios_jump_user`
}

const _: () = {
    assert!(core::mem::size_of::<KernelCtx>() == 80);
    assert!(core::mem::align_of::<KernelCtx>() == 8);
    assert!(core::mem::offset_of!(KernelCtx, rbx) == 0);
    assert!(core::mem::offset_of!(KernelCtx, rbp) == 8);
    assert!(core::mem::offset_of!(KernelCtx, rdi) == 16);
    assert!(core::mem::offset_of!(KernelCtx, rsi) == 24);
    assert!(core::mem::offset_of!(KernelCtx, r12) == 32);
    assert!(core::mem::offset_of!(KernelCtx, r13) == 40);
    assert!(core::mem::offset_of!(KernelCtx, r14) == 48);
    assert!(core::mem::offset_of!(KernelCtx, r15) == 56);
    assert!(core::mem::offset_of!(KernelCtx, rsp) == 64);
    assert!(core::mem::offset_of!(KernelCtx, rip) == 72);
};

/// The Ring-3 entry operands handed to `aios_jump_user`.
///
/// Built on the caller's stack and passed by pointer (argument 2, RDX). The
/// assembly reads it *before* loading the process CR3, while the kernel stack
/// and address space are still active.
///
/// Offsets are asserted below and consumed by the assembly through
/// `offset_of!`, so the struct and the `global_asm` cannot drift apart.
#[derive(Debug, Default, Clone, Copy)]
#[repr(C)]
pub struct UserEntry {
    pub cr3: u64,   // 0
    pub stack: u64, // 8
    pub entry: u64, // 16
    pub argc: u64,  // 24
    pub argv: u64,  // 32
}

const _: () = {
    assert!(core::mem::size_of::<UserEntry>() == 40);
    assert!(core::mem::align_of::<UserEntry>() == 8);
    assert!(core::mem::offset_of!(UserEntry, cr3) == 0);
    assert!(core::mem::offset_of!(UserEntry, stack) == 8);
    assert!(core::mem::offset_of!(UserEntry, entry) == 16);
    assert!(core::mem::offset_of!(UserEntry, argc) == 24);
    assert!(core::mem::offset_of!(UserEntry, argv) == 32);
};

pub fn name() -> &'static str {
    Current::name()
}
pub fn initialize() {
    Current::initialize();
}
#[allow(dead_code)]
pub fn serial_read_byte() -> Option<u8> {
    Current::serial_read_byte()
}
pub fn serial_write(what: &str) {
    Current::serial_write(what)
}
pub fn serial_write_byte(byte: u8) {
    Current::serial_write_byte(byte)
}
#[allow(dead_code)]
pub fn shutdown() -> ! {
    Current::shutdown()
}
#[allow(dead_code)]
pub fn reboot() -> ! {
    Current::reboot()
}
#[allow(dead_code)]
pub fn init_gdt(kernel_stack_top: u64) {
    Current::init_gdt(kernel_stack_top)
}
#[allow(dead_code)]
pub fn init_idt() {
    Current::init_idt()
}
#[allow(dead_code)]
pub fn load_idt(idt_base: u64, idt_limit: u16) {
    Current::load_idt(idt_base, idt_limit)
}
#[allow(dead_code)]
pub fn enable_interrupts() {
    Current::enable_interrupts()
}
#[allow(dead_code)]
pub fn disable_interrupts() {
    Current::disable_interrupts()
}
#[allow(dead_code)]
pub fn halt() {
    Current::halt()
}
#[allow(dead_code)]
pub fn init_syscall(entry: u64) {
    Current::init_syscall(entry)
}
#[allow(dead_code)]
pub fn set_kernel_gs_base(cpulocal: u64) {
    Current::set_kernel_gs_base(cpulocal)
}

/// Leave the syscall window from a path that abandons the epilogue.
///
/// `SYS_EXIT`, a rejected syscall return, and a fault taken while the kernel
/// dereferences user memory all return to kernel context without running the
/// closing `swapgs`. Calling this first keeps GS balanced, so the next
/// `SYSCALL` exchanges in the kernel per-CPU base rather than the user one.
/// Safe to call from any context: it acts only when the window is open.
pub fn leave_syscall_window() {
    Current::leave_syscall_window()
}
pub fn jump_user(
    ctx: &mut KernelCtx,
    cr3: u64,
    stack_top: u64,
    entry: u64,
    argc: u64,
    argv: u64,
) -> u64 {
    Current::jump_user(ctx, cr3, stack_top, entry, argc, argv)
}
pub fn resume_kernel(ctx: &KernelCtx, code: u64) -> ! {
    Current::resume_kernel(ctx, code)
}
