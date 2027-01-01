//! Kernel panic handler.
//!
//! Dumps the panic message to the serial console and halts. A hard halt is
//! the honest behavior in the boot phase: there is no user space to unwind
//! into yet, and pretending to recover would hide the fault.
//!
//! Stage E6a-2: the handler formats nothing. It renders one fixed line
//! (`panic_line`: location, and the message when it is a plain string, else
//! `[fmt_elided]`) and hands those bytes to the serial console, the firmware
//! console (before exit) and the fatal screen. A second panic, raised while
//! one is being reported (on any CPU), writes one static line straight to the
//! UART and halts: the report never runs twice, so a panic inside it cannot
//! recurse.

use core::panic::PanicInfo;
use core::sync::atomic::{AtomicBool, Ordering};

use crate::panic_line::{render, PanicLine};

static PANICKING: AtomicBool = AtomicBool::new(false);

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    if PANICKING.swap(true, Ordering::AcqRel) {
        nested_panic();
    }
    let mut line = PanicLine::new();
    render(
        &mut line,
        info.location().map(|at| (at.file(), at.line(), at.column())),
        info.message().as_str(),
    );
    // This call alone may take over a busy console after the bounded wait.
    // Ordinary logging on another CPU never inherits panic admission.
    crate::logger::emit_fatal_bytes(line.as_bytes());
    crate::pre_exit_panic(line.as_bytes());
    crate::graphics::paint_fatal_refusal_bytes(line.as_bytes());
    loop {
        core::hint::spin_loop();
    }
}

/// A panic while a panic is reported: one static line to the UART without
/// the console lock, no formatting and no screen, then halt.
#[inline(never)]
fn nested_panic() -> ! {
    for &byte in b"\r\n!! KERNEL PANIC (nested, not reported)\r\n" {
        let _ = crate::arch::x86_64::serial::write_byte_raw_bounded(byte);
    }
    loop {
        core::hint::spin_loop();
    }
}
