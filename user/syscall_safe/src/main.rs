#![no_std]
#![no_main]

//! Hostile syscall inputs that the kernel must REJECT, not fault on.
//!
//! Every case here must return an error to the caller and leave the process
//! running: the bad address or length is caught by validation before the
//! kernel ever dereferences it. If any case kills this program, the
//! containment boundary has failed.

use userlib::{out, syscall, write, STDOUT_FD, SYS_GETPID, SYS_WRITE};

/// Kernel-space address: above the canonical user bound.
const KERNEL_ADDR: u64 = 0xffff_8000_0000_0000;
/// Noncanonical hole address (also above the user bound).
const NONCANONICAL: u64 = 0x0000_8000_0000_0000;
/// Mirrors the kernel's USER_TOP.
const USER_TOP: u64 = 0x0000_7fff_ffff_ffff;
/// The kernel reports denial as -1.
const ERR: u64 = u64::MAX;

fn check(name: &str, cond: bool) -> bool {
    if cond {
        out("  ok: ");
    } else {
        out("  FAIL: ");
    }
    out(name);
    out("\n");
    cond
}

#[no_mangle]
pub extern "C" fn prog_main(_argc: isize, _argv: *const *const u8) -> isize {
    out("syscall_safe: rejected inputs must return errors, not kill the caller\n");
    let mut ok = true;

    // 1. A valid write still works.
    ok &= check("valid write", write(STDOUT_FD, b"  valid write\n") > 0);

    // 2. Valid buffer straddling a page boundary.
    let mut buf = [0u8; 8192];
    let base = buf.as_mut_ptr() as u64;
    let boundary = (base + 0xfff) & !0xfff;
    let cross = (boundary - 16) as *mut u8;
    let slice = unsafe { core::slice::from_raw_parts_mut(cross, 32) };
    for b in slice.iter_mut() {
        *b = b'X';
    }
    ok &= check(
        "cross-page write",
        syscall(SYS_WRITE, STDOUT_FD, cross as u64, 32) == 32,
    );

    // 3. Kernel-space pointer.
    ok &= check(
        "kernel pointer rejected",
        syscall(SYS_WRITE, STDOUT_FD, KERNEL_ADDR, 8) == ERR,
    );

    // 4. Noncanonical pointer.
    ok &= check(
        "noncanonical pointer rejected",
        syscall(SYS_WRITE, STDOUT_FD, NONCANONICAL, 8) == ERR,
    );

    // 5. Length that overflows the address space.
    ok &= check(
        "length overflow rejected",
        syscall(SYS_WRITE, STDOUT_FD, base, usize::MAX as u64) == ERR,
    );

    // 6. Length beyond the kernel's copy limit.
    ok &= check(
        "excessive length rejected",
        syscall(SYS_WRITE, STDOUT_FD, base, 1 << 20) == ERR,
    );

    // 7. Buffer crossing from user space into kernel space.
    ok &= check(
        "user->kernel crossing rejected",
        syscall(SYS_WRITE, STDOUT_FD, USER_TOP - 8, 32) == ERR,
    );

    // 8. Undefined syscall number.
    ok &= check(
        "invalid syscall number rejected",
        syscall(0xdead_beef, 0, 0, 0) == ERR,
    );

    // 9. Syscall issued with the direction flag set: force a real user->kernel
    //    copy, then require both the copy result and the user's DF to survive.
    let (flags_before, flags_after): (u64, u64);
    let payload = b"DF-copy\n";
    let copied: u64;
    unsafe {
        core::arch::asm!("std", options(nostack));
        core::arch::asm!("pushfq; pop {}", out(reg) flags_before, options(nomem));
    }
    copied = syscall(
        SYS_WRITE,
        STDOUT_FD,
        payload.as_ptr() as u64,
        payload.len() as u64,
    );
    unsafe {
        core::arch::asm!("pushfq; pop {}", out(reg) flags_after, options(nomem));
        core::arch::asm!("cld", options(nomem, nostack));
    }
    ok &= check(
        "syscall copy succeeds with DF set",
        copied == payload.len() as u64,
    );
    ok &= check(
        "DF preserved across syscall",
        (flags_before & (1 << 10)) != 0 && (flags_after & (1 << 10)) != 0,
    );

    // 10. Repeated syscall stress.
    let mut stress = true;
    let mut i = 0;
    while i < 200 {
        if syscall(SYS_GETPID, 0, 0, 0) == ERR {
            stress = false;
            break;
        }
        i += 1;
    }
    ok &= check("200-syscall stress", stress);

    if ok {
        0
    } else {
        1
    }
}
