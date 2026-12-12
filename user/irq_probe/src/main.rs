#![no_std]
#![no_main]

//! Stage A1 Ring-3 interrupt probe.
//!
//! Runs entirely at CPL 3 and answers one question the kernel cannot answer
//! for itself: *is an interrupt really invisible to interrupted user code?*
//!
//! The program parks a distinct sentinel in every general-purpose register,
//! then spins for a caller-chosen number of iterations, verifying on **every**
//! iteration that all fifteen values are still there. If the timer fires even
//! once during the loop — which it must, given a 200 µs period — a save/restore
//! bug in the IRQ entry path shows up here as a corrupted register rather than
//! as a mystery crash much later.
//!
//! Sentinels live in registers only. The whole loop is one `asm!` block so the
//! compiler cannot decide to spill a value and hide the very bug we are
//! looking for.
//!
//! Two modes, chosen by `argv[2]`:
//!
//! * `every == 0` — pure spin, all 15 registers checked. This is the strict
//!   test: nothing at all may disturb a register.
//! * `every > 0` — a `SYS_YIELD` syscall every `every` iterations. `SYSCALL`
//!   architecturally overwrites RCX (return RIP) and R11 (saved RFLAGS), so
//!   those two are reloaded from the golden table after each call and then
//!   checked as usual. This mode keeps the CPU inside the syscall window for a
//!   measurable fraction of the run, which is what
//!   `syscall_interrupt_nesting` needs.
//!
//! Arguments: `irq_probe [iterations] [syscall_every]`
//!
//! Exit codes: `0` = every register survived every iteration, `1` = a register
//! was corrupted (the index is reported), `2` = the loop never ran.

use userlib::{out, out_dec, SYS_YIELD};

/// Register names by the corruption index reported by the probe loop.
const REG_NAMES: [&str; 15] = [
    "rax", "rbx", "rcx", "rdx", "rsi", "rdi", "r8", "r9", "r10", "r11", "r12", "r13", "r14", "r15",
    "rbp",
];

/// Run the sentinel spin loop.
///
/// `iterations` — how many verification passes to make.
/// `every` — issue a `SYS_YIELD` every this many passes (0 = never).
///
/// Returns `0` on success, or the 1-based index of the register whose sentinel
/// was corrupted.
///
/// # Safety
///
/// The assembly builds its own stack frame, overwrites every GPR (restoring the
/// caller's callee-saved ones before returning), and issues `syscall`. It is
/// self-contained and touches no memory outside its own frame.
unsafe fn probe(iterations: u64, every: u64) -> u64 {
    let result: u64;
    core::arch::asm!(
        // Frame: 6 callee-saved GPRs, then a scratch area.
        "push rbx",
        "push rbp",
        "push r12",
        "push r13",
        "push r14",
        "push r15",
        "sub rsp, {frame}",

        // Arguments into the frame (RCX/RDX/R8 are about to be overwritten).
        "mov [rsp + {i_iter}], rcx",
        "mov [rsp + {i_every}], rdx",
        "mov rax, rdx",
        "mov [rsp + {i_count}], rax",
        "mov qword ptr [rsp + {i_fail}], 0",

        // Build the golden table: one distinct sentinel per register.
        "mov rax, {s0}", "mov [rsp + {g_rax}], rax",
        "mov rax, {s1}", "mov [rsp + {g_rbx}], rax",
        "mov rax, {s2}", "mov [rsp + {g_rcx}], rax",
        "mov rax, {s3}", "mov [rsp + {g_rdx}], rax",
        "mov rax, {s4}", "mov [rsp + {g_rsi}], rax",
        "mov rax, {s5}", "mov [rsp + {g_rdi}], rax",
        "mov rax, {s6}", "mov [rsp + {g_r8}], rax",
        "mov rax, {s7}", "mov [rsp + {g_r9}], rax",
        "mov rax, {s8}", "mov [rsp + {g_r10}], rax",
        "mov rax, {s9}", "mov [rsp + {g_r11}], rax",
        "mov rax, {s10}", "mov [rsp + {g_r12}], rax",
        "mov rax, {s11}", "mov [rsp + {g_r13}], rax",
        "mov rax, {s12}", "mov [rsp + {g_r14}], rax",
        "mov rax, {s13}", "mov [rsp + {g_r15}], rax",
        "mov rax, {s14}", "mov [rsp + {g_rbp}], rax",

        // Load the sentinels. From here on every GPR is live with a value the
        // loop will keep checking.
        "mov rax, [rsp + {g_rax}]",
        "mov rbx, [rsp + {g_rbx}]",
        "mov rcx, [rsp + {g_rcx}]",
        "mov rdx, [rsp + {g_rdx}]",
        "mov rsi, [rsp + {g_rsi}]",
        "mov rdi, [rsp + {g_rdi}]",
        "mov r8,  [rsp + {g_r8}]",
        "mov r9,  [rsp + {g_r9}]",
        "mov r10, [rsp + {g_r10}]",
        "mov r11, [rsp + {g_r11}]",
        "mov r12, [rsp + {g_r12}]",
        "mov r13, [rsp + {g_r13}]",
        "mov r14, [rsp + {g_r14}]",
        "mov r15, [rsp + {g_r15}]",
        "mov rbp, [rsp + {g_rbp}]",

        "2:",
        // RAX is checked first: it is the only scratch the loop uses, and the
        // countdown/syscall block below is allowed to destroy it.
        "mov qword ptr [rsp + {i_fail}], 1",
        "cmp rax, [rsp + {g_rax}]",
        "jne 5f",

        // Iteration counter lives in memory so no register is spent on it.
        "dec qword ptr [rsp + {i_iter}]",
        "jz 4f",

        "mov qword ptr [rsp + {i_fail}], 2",
        "cmp rbx, [rsp + {g_rbx}]",
        "jne 5f",
        "mov qword ptr [rsp + {i_fail}], 3",
        "cmp rcx, [rsp + {g_rcx}]",
        "jne 5f",
        "mov qword ptr [rsp + {i_fail}], 4",
        "cmp rdx, [rsp + {g_rdx}]",
        "jne 5f",
        "mov qword ptr [rsp + {i_fail}], 5",
        "cmp rsi, [rsp + {g_rsi}]",
        "jne 5f",
        "mov qword ptr [rsp + {i_fail}], 6",
        "cmp rdi, [rsp + {g_rdi}]",
        "jne 5f",
        "mov qword ptr [rsp + {i_fail}], 7",
        "cmp r8, [rsp + {g_r8}]",
        "jne 5f",
        "mov qword ptr [rsp + {i_fail}], 8",
        "cmp r9, [rsp + {g_r9}]",
        "jne 5f",
        "mov qword ptr [rsp + {i_fail}], 9",
        "cmp r10, [rsp + {g_r10}]",
        "jne 5f",
        "mov qword ptr [rsp + {i_fail}], 10",
        "cmp r11, [rsp + {g_r11}]",
        "jne 5f",
        "mov qword ptr [rsp + {i_fail}], 11",
        "cmp r12, [rsp + {g_r12}]",
        "jne 5f",
        "mov qword ptr [rsp + {i_fail}], 12",
        "cmp r13, [rsp + {g_r13}]",
        "jne 5f",
        "mov qword ptr [rsp + {i_fail}], 13",
        "cmp r14, [rsp + {g_r14}]",
        "jne 5f",
        "mov qword ptr [rsp + {i_fail}], 14",
        "cmp r15, [rsp + {g_r15}]",
        "jne 5f",
        "mov qword ptr [rsp + {i_fail}], 15",
        "cmp rbp, [rsp + {g_rbp}]",
        "jne 5f",

        // Countdown to the next syscall. `every == 0` makes this wrap on the
        // first pass, so no syscall is ever issued.
        "mov rax, [rsp + {i_count}]",
        "dec rax",
        "jnz 3f",
        "mov rax, {sys_yield}",
        "syscall",
        // SYSCALL overwrites RCX (return RIP) and R11 (saved RFLAGS); reload
        // both and re-check them on the next pass.
        "mov rcx, [rsp + {g_rcx}]",
        "mov r11, [rsp + {g_r11}]",
        "mov rax, [rsp + {i_every}]",
        "3:",
        "mov [rsp + {i_count}], rax",
        "mov rax, [rsp + {g_rax}]",
        "jmp 2b",

        "4:",
        "mov rax, 0",
        "jmp 6f",
        "5:",
        "mov rax, [rsp + {i_fail}]",
        "6:",
        "add rsp, {frame}",
        "pop r15",
        "pop r14",
        "pop r13",
        "pop r12",
        "pop rbp",
        "pop rbx",

        in("rcx") iterations,
        in("rdx") every,
        out("rax") result,
        // No `nomem`/`nostack`: the frame is written through RSP and the
        // iteration counter is a memory operand the compiler cannot see.
        frame = const 200usize,
        i_iter = const 0usize,
        i_every = const 8usize,
        i_count = const 16usize,
        i_fail = const 24usize,
        g_rax = const 32usize,
        g_rbx = const 40usize,
        g_rcx = const 48usize,
        g_rdx = const 56usize,
        g_rsi = const 64usize,
        g_rdi = const 72usize,
        g_r8 = const 80usize,
        g_r9 = const 88usize,
        g_r10 = const 96usize,
        g_r11 = const 104usize,
        g_r12 = const 112usize,
        g_r13 = const 120usize,
        g_r14 = const 128usize,
        g_r15 = const 136usize,
        g_rbp = const 144usize,
        s0 = const 0xA10A_0000_0000_0001u64,
        s1 = const 0xA10A_0000_0000_0002u64,
        s2 = const 0xA10A_0000_0000_0003u64,
        s3 = const 0xA10A_0000_0000_0004u64,
        s4 = const 0xA10A_0000_0000_0005u64,
        s5 = const 0xA10A_0000_0000_0006u64,
        s6 = const 0xA10A_0000_0000_0007u64,
        s7 = const 0xA10A_0000_0000_0008u64,
        s8 = const 0xA10A_0000_0000_0009u64,
        s9 = const 0xA10A_0000_0000_000Au64,
        s10 = const 0xA10A_0000_0000_000Bu64,
        s11 = const 0xA10A_0000_0000_000Cu64,
        s12 = const 0xA10A_0000_0000_000Du64,
        s13 = const 0xA10A_0000_0000_000Eu64,
        s14 = const 0xA10A_0000_0000_000Fu64,
        sys_yield = const SYS_YIELD,
    );
    result
}

/// Parse a decimal argument (0 when absent or malformed).
fn arg_u64(argv: *const *const u8, index: isize, default: u64) -> u64 {
    if argv.is_null() {
        return default;
    }
    // SAFETY: the kernel builds a NUL-terminated argv array inside the
    // process stack before entering the image.
    let p = unsafe { *argv.offset(index) };
    if p.is_null() {
        return default;
    }
    let mut v = 0u64;
    let mut i = 0usize;
    loop {
        // SAFETY: argv strings are NUL-terminated; the loop stops at the NUL.
        let b = unsafe { *p.add(i) };
        if b == 0 {
            break;
        }
        if !b.is_ascii_digit() {
            return default;
        }
        v = v.saturating_mul(10).saturating_add((b - b'0') as u64);
        i += 1;
        if i > 19 {
            break;
        }
    }
    v
}

#[no_mangle]
pub extern "C" fn prog_main(argc: isize, argv: *const *const u8) -> isize {
    // Defaults: a spin long enough to be interrupted many times, and a yield
    // every 4096 passes so the syscall window is entered often but not
    // constantly.
    let iterations = if argc >= 2 {
        arg_u64(argv, 1, 400_000)
    } else {
        400_000
    };
    let every = if argc >= 3 { arg_u64(argv, 2, 0) } else { 0 };

    if iterations == 0 {
        out("irq_probe: no iterations requested\n");
        return 2;
    }

    // SAFETY: self-contained assembly; see the function's safety contract.
    let rc = unsafe { probe(iterations, every) };
    if rc == 0 {
        out("irq_probe: ok iters=");
        out_dec(iterations);
        out(" every=");
        out_dec(every);
        out("\n");
        0
    } else {
        let idx = (rc as usize).saturating_sub(1).min(REG_NAMES.len() - 1);
        out("irq_probe: CORRUPT register=");
        out(REG_NAMES[idx]);
        out(" index=");
        out_dec(rc);
        out("\n");
        1
    }
}
