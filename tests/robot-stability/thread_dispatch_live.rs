//! Host stand-in for `thread_kernel::live` (Stage D).
//!
//! In the kernel, `live::thread_syscall` is `call(&mut Live, frame)` over
//! `proc` and `mm`, and only the UEFI build compiles it. On the host, the
//! dispatch arm extracted unchanged from `kernel/src/syscall.rs` resolves
//! `crate::thread_kernel::live::thread_syscall` to this module, which counts
//! the call and hands the frame to the function the test installed. That
//! function runs the same `call` over a model kernel.
extern crate std;

use crate::syscall::SyscallFrame;
use core::cell::Cell;

std::thread_local! {
    static KERNEL: Cell<Option<fn(&SyscallFrame) -> u64>> = const { Cell::new(None) };
    static CALLS: Cell<u64> = const { Cell::new(0) };
}

/// The kernel the next calls run on.
pub fn install(kernel: fn(&SyscallFrame) -> u64) {
    KERNEL.with(|k| k.set(Some(kernel)));
}

/// How many times the dispatch arm reached this module on this thread.
pub fn calls() -> u64 {
    CALLS.with(Cell::get)
}

pub fn thread_syscall(frame: &SyscallFrame) -> u64 {
    CALLS.with(|c| c.set(c.get() + 1));
    let kernel = KERNEL.with(Cell::get).expect("no model kernel installed");
    kernel(frame)
}
