//! Kernel panic handler.
//!
//! Dumps the panic message to the serial console and halts. A hard halt is
//! the honest behavior in the boot phase: there is no user space to unwind
//! into yet, and pretending to recover would hide the fault.

use core::panic::PanicInfo;

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    // This call alone may take over a busy console after the bounded wait.
    // Ordinary logging on another CPU never inherits panic admission.
    crate::logger::emit_fatal(format_args!("!! KERNEL PANIC: {info}"));
    crate::pre_exit_panic(info);
    crate::graphics::paint_fatal_panic(info);
    loop {
        core::hint::spin_loop();
    }
}
