#![no_std]
#![no_main]

//! Cross-page read whose second page is unmapped.
//!
//! The program image covers two pages starting at 0x200000. This reads the
//! last 16 bytes of the second mapped page plus 240 bytes beyond it, so the
//! range spans one mapped page and one unmapped one: the kernel's per-page
//! probe must reach the unmapped page and terminate the process.
//!
//! Reaching "NOT CONTAINED" means the kernel copied memory the process should
//! not have been able to read.

use userlib::{out, out_hex, syscall, STDOUT_FD, SYS_WRITE};

/// The kernel reports denial as -1.
const ERR: u64 = u64::MAX;

/// A mapped static, used only to locate the image's first page.
static START: [u8; 53] = *b"syscall_second_page start marker, mapped and readable";

#[no_mangle]
pub extern "C" fn prog_main(_argc: isize, _argv: *const *const u8) -> isize {
    // Last 16 bytes of the image's second page; the read runs past 0x202000,
    // which is not mapped.
    let start = (START.as_ptr() as u64 & !0xfff) + 0x1ff0;
    let len: u64 = 256;

    out("syscall_second_page: reading across the end of the image\n  start=0x");
    out_hex(start);
    out(" len=");
    out_hex(len);
    out("\n");

    let r = syscall(SYS_WRITE, STDOUT_FD, start, len);
    if r == ERR {
        out("syscall_second_page: contained, syscall returned an error\n");
        0
    } else {
        out("syscall_second_page: NOT CONTAINED, syscall succeeded r=");
        out_hex(r);
        out("\n");
        1
    }
}
