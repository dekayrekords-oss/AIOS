#![no_std]
#![no_main]

//! Syscall issued with a noncanonical RSP.
//!
//! SYSCALL itself does not touch memory, so the instruction still reaches the
//! kernel. The saved user RSP is then noncanonical, so SYSRETQ must be refused
//! and the process terminated rather than resumed into that stack.

use userlib::{out, out_hex, SYS_GETPID};

const BAD_RSP: u64 = 0x0000_8000_0000_0000;

#[no_mangle]
pub extern "C" fn prog_main(_argc: isize, _argv: *const *const u8) -> isize {
    out("syscall_bad_rsp: syscall with a noncanonical RSP\n");
    let r: u64;
    unsafe {
        core::arch::asm!(
            "mov rsp, {bad}",
            "syscall",
            bad = in(reg) BAD_RSP,
            inlateout("rax") SYS_GETPID => r,
            in("rdi") 0u64,
            in("rsi") 0u64,
            in("rdx") 0u64,
            in("r10") 0u64,
            in("r8") 0u64,
            in("r9") BAD_RSP,
            out("rcx") _,
            out("r11") _,
        );
    }
    out("syscall_bad_rsp: NOT CONTAINED, resumed with r=");
    out_hex(r);
    out("\n");
    1
}
