//! Placeholder for the aarch64 architecture.
//!
//! Phase 1 targets x86_64 UEFI exclusively, but the `Architecture` trait is
//! the seam where aarch64 ("ARM64 + UEFI", the second boot target) will plug
//! in. Nothing x86-specific may leak into `arch.rs` or any generic module.

use super::Architecture;

#[allow(dead_code)]
pub struct Aarch64;

#[allow(unused_variables)]
impl Architecture for Aarch64 {
    fn name() -> &'static str {
        "aarch64"
    }

    fn initialize() {
        // Future: UART / pl011 console.
        unimplemented!("aarch64 support lands after the x86_64 milestone")
    }

    fn serial_read_byte() -> Option<u8> {
        None
    }

    fn serial_write(what: &str) {
        let _ = what;
    }

    fn serial_write_byte(byte: u8) {
        let _ = byte;
    }

    fn shutdown() -> ! {
        loop {
            core::hint::spin_loop();
        }
    }

    fn reboot() -> ! {
        loop {
            core::hint::spin_loop();
        }
    }

    fn jump_user(
        _ctx: &mut super::KernelCtx,
        _cr3: u64,
        _stack: u64,
        _entry: u64,
        _argc: u64,
        _argv: u64,
    ) -> u64 {
        unimplemented!("aarch64 userland lands after the x86_64 milestone")
    }

    fn resume_kernel(_ctx: &super::KernelCtx, _code: u64) -> ! {
        unimplemented!("aarch64 userland lands after the x86_64 milestone")
    }

    fn init_gdt(_kernel_stack_top: u64) {}
    fn init_idt() {}
    fn load_idt(_idt_base: u64, _idt_limit: u16) {}
    fn enable_interrupts() {}
    fn disable_interrupts() {}
    fn halt() {}
    fn init_syscall(_entry: u64) {}
    fn set_kernel_gs_base(_cpulocal: u64) {}
    fn leave_syscall_window() {}
}
