#![no_std]
#![no_main]

//! Syscall reading from an unmapped user address.
//!
//! The address is inside the canonical user range but has no mapping, so
//! validation alone cannot reject it: the kernel's per-page probe must fault
//! and terminate the process instead of the kernel.
//!
//! Exit 0 = contained. Exit 1 = the kernel used the pointer.

use userlib::{out, out_hex, syscall, STDOUT_FD, SYS_WRITE};

/// The kernel reports denial as -1.
const ERR: u64 = u64::MAX;

/// Canonical user range, far above this program's mappings: unmapped.
const UNMAPPED: u64 = 0x0000_7000_0000_0000;

#[no_mangle]
pub extern "C" fn prog_main(_argc: isize, _argv: *const *const u8) -> isize {
    out("syscall_unmapped: syscall reading from an unmapped user address\n");
    let r = syscall(SYS_WRITE, STDOUT_FD, UNMAPPED, 8u64);
    if r == ERR {
        out("syscall_unmapped: contained, syscall returned an error\n");
        0
    } else {
        out("syscall_unmapped: NOT CONTAINED, syscall succeeded r=");
        out_hex(r);
        out("\n");
        1
    }
}
