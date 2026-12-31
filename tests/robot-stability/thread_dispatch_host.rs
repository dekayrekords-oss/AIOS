//! Host stand-ins for the rest of `dispatch_syscall` (Stage D).
//!
//! The host build of `dispatch_syscall` keeps the real locals, the real
//! thread arm and the real `other =>` arm, all extracted unchanged from
//! `kernel/src/syscall.rs`. Every older arm is replaced by a call to
//! `existing` under its own `SYS_*` pattern, so a test can see which arm a
//! number reached. `deny` records what the `other =>` arm reports.
extern crate std;

use core::cell::RefCell;
use std::vec::Vec;

/// Returned by every older arm on the host: this tag, or-ed with the number.
pub const EXISTING: u64 = 0x5afe_0000_0000_0000;

std::thread_local! {
    static ROUTED: RefCell<Vec<&'static str>> = const { RefCell::new(Vec::new()) };
    static DENIED: RefCell<Vec<(u64, &'static str)>> = const { RefCell::new(Vec::new()) };
}

/// An older arm, named by its `SYS_*` constant.
pub fn existing(number: u64, name: &'static str) -> u64 {
    ROUTED.with(|r| r.borrow_mut().push(name));
    EXISTING | number
}

/// The kernel's `deny(op, why)`, as the `other =>` arm calls it.
pub fn deny(op: u64, why: &'static str) {
    DENIED.with(|d| d.borrow_mut().push((op, why)));
}

/// Older arms reached on this thread, in order.
pub fn routed() -> Vec<&'static str> {
    ROUTED.with(|r| r.borrow().clone())
}

/// `other =>` reports on this thread, in order.
pub fn denied() -> Vec<(u64, &'static str)> {
    DENIED.with(|d| d.borrow().clone())
}
