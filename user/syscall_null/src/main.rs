#![no_std]
#![no_main]

//! Syscall reading from a NULL pointer.
//!
//! The kernel runs at CPL 0 on the process page table, so it can read pages
//! that user code cannot — the low pages are mapped supervisor-only. A NULL
//! source must therefore be refused by validation, not read.
//!
//! Exit 0 = contained (error returned or process terminated). Exit 1 = the
//! kernel used the pointer.

use userlib::{out, out_hex, syscall, STDOUT_FD, SYS_WRITE};

/// The kernel reports denial as -1.
const ERR: u64 = u64::MAX;

#[no_mangle]
pub extern "C" fn prog_main(_argc: isize, _argv: *const *const u8) -> isize {
    out("syscall_null: syscall reading from a NULL pointer\n");
    let r = syscall(SYS_WRITE, STDOUT_FD, 0u64, 8u64);
    if r == ERR {
        out("syscall_null: contained, syscall returned an error\n");
        0
    } else {
        out("syscall_null: NOT CONTAINED, syscall succeeded r=");
        out_hex(r);
        out("\n");
        1
    }
}
