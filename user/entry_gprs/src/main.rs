#![no_std]
#![no_main]

//! Observe the general-purpose registers at the first Ring-3 instruction.
//!
//! The kernel's initial IRET frame carries only RDI (argc) and RSI (argv) as
//! user entry arguments. Every other GPR must be zero so unprivileged code
//! cannot read kernel pointers left over from `aios_jump_user`.

use core::arch::{asm, global_asm};
use core::panic::PanicInfo;

const SYS_EXIT: u64 = 0;
const SYS_WRITE: u64 = 1;
const STDOUT_FD: u64 = 1;

global_asm!(
    r#"
    .section .text.entry,"ax",@progbits
    .global _start
    .type _start,@function
_start:
    # Save every non-argument GPR on the writable user stack before executing
    # any Rust code. These stores do not modify a GPR, so they observe the
    # state delivered by IRETQ.
    sub rsp, 13 * 8
    mov [rsp + 0],  rax
    mov [rsp + 8],  rbx
    mov [rsp + 16], rcx
    mov [rsp + 24], rdx
    mov [rsp + 32], rbp
    mov [rsp + 40], r8
    mov [rsp + 48], r9
    mov [rsp + 56], r10
    mov [rsp + 64], r11
    mov [rsp + 72], r12
    mov [rsp + 80], r13
    mov [rsp + 88], r14
    mov [rsp + 96], r15

    mov rdi, rsp
    # Match a normal function-entry stack alignment, then tail-call the
    # checker; it never returns.
    and rsp, -16
    sub rsp, 8
    jmp entry_gprs_check
    .size _start, .-_start
    "#
);

#[no_mangle]
extern "C" fn entry_gprs_check(regs: *const [u64; 13]) -> ! {
    // SAFETY: `_start` reserves 13 stack slots, fills them, and passes their
    // address here. The stack remains live for the whole process.
    let regs = unsafe { &*regs };
    const NAMES: [&str; 13] = [
        "rax", "rbx", "rcx", "rdx", "rbp", "r8", "r9", "r10", "r11", "r12", "r13", "r14", "r15",
    ];

    for (&value, &name) in regs.iter().zip(NAMES.iter()) {
        if value != 0 {
            out("entry_gprs: ");
            out(name);
            out(" = ");
            out_hex(value);
            out("\n");
            exit(1);
        }
    }
    out("entry_gprs: all non-ABI GPRs zero\n");
    exit(0)
}

unsafe fn syscall(n: u64, a0: u64, a1: u64, a2: u64) -> u64 {
    let ret: u64;
    let user_rsp: u64;
    unsafe {
        asm!(
            "lea {}, [rsp]",
            out(reg) user_rsp,
            options(nomem, nostack),
        );
        asm!(
            "syscall",
            inlateout("rax") n => ret,
            in("rdi") a0,
            in("rsi") a1,
            in("rdx") a2,
            in("r10") 0u64,
            in("r8") 0u64,
            in("r9") user_rsp,
            out("rcx") _,
            out("r11") _,
        );
    }
    ret
}

fn write(data: &[u8]) {
    let _ = unsafe {
        syscall(
            SYS_WRITE,
            STDOUT_FD,
            data.as_ptr() as u64,
            data.len() as u64,
        )
    };
}

fn out(s: &str) {
    write(s.as_bytes());
}

fn out_hex(value: u64) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut buf = [0u8; 18];
    buf[0] = b'0';
    buf[1] = b'x';
    let mut i = 2;
    if value == 0 {
        buf[i] = b'0';
        i += 1;
    } else {
        let mut digits = [0u8; 16];
        let mut n = value;
        let mut d = 0;
        while n != 0 {
            digits[d] = HEX[(n & 0xf) as usize];
            n >>= 4;
            d += 1;
        }
        while d != 0 {
            d -= 1;
            buf[i] = digits[d];
            i += 1;
        }
    }
    write(&buf[..i]);
}

fn exit(code: i64) -> ! {
    let _ = unsafe { syscall(SYS_EXIT, code as u64, 0, 0) };
    loop {
        core::hint::spin_loop();
    }
}

#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
    exit(1)
}
