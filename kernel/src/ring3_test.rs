//! Regression tests for the Ring-3 entry/exit and exception-return paths.
//!
//! Every test here is a *kernel-mode* test: it drives `proc::run`, which is
//! `spawn` + `wait`, so each case is a full Ring-3 round trip — build argv,
//! `aios_jump_user`, run at CPL 3, syscall, `aios_resume_kernel`, return into
//! `proc::exec`, reap.
//!
//! These exist because that round trip is reached through hand-written
//! assembly, and the failure it used to produce was invisible to any test that
//! only checked the exit code of a single process run. See
//! `arch::x86_64::X8664::jump_user` for the defect: the return path resumed
//! `proc::exec` with a stale volatile register, so the first thing `exec` did
//! afterwards — a `kprintln!` through `core::fmt::write` — dispatched through
//! a corrupted `Arguments` and the CPU landed at RIP=0.
//!
//! What each test catches:
//!
//! * `rapid_exit` — per-exit context/stack damage. One exit works by luck;
//!   a leak in the saved context or the syscall stack shows up by the second.
//! * `syscall_storm` — syscall-return (`SYSRETQ`) state damage across many
//!   transitions, and register/stack drift accumulated per syscall.
//! * `fault_continue` — the *exception* return path (`proc::exit_current` from
//!   `generic_exception_handler`) versus the syscall exit path. A fault kills
//!   the process from interrupt context, which is a different route back into
//!   `aios_resume_kernel`.
//! * `abi_nonvolatile` / `abi_register_pressure` — the optimizer-sensitive
//!   case directly: they assert the calling-convention contract that
//!   `aios_jump_user` must honour, under register pressure high enough to
//!   force the compiler to park live state in the nonvolatile registers.
//!   These are the tests that fail if the entry ever goes back to inline asm
//!   with fixed-register operands, and whether they fail depends on how the
//!   allocator lays out the enclosing function.

/// Number of back-to-back exits in [`rapid_exit`].
const RAPID_EXITS: usize = 6;
/// Number of syscall-heavy runs in [`syscall_storm`].
const STORM_RUNS: usize = 4;

/// Run `name` and require it to exit with `want`.
fn must_exit(name: &str, want: i64) -> Result<(), &'static str> {
    match crate::proc::run(name, &[]) {
        Ok(code) if code == want => Ok(()),
        Ok(code) => Err(exit_mismatch(code)),
        Err(e) => Err(e),
    }
}

fn exit_mismatch(_code: i64) -> &'static str {
    "unexpected exit code"
}

/// A value the optimiser cannot fold, so the derived state in
/// [`abi_register_pressure`] has to be kept live rather than rematerialised.
#[inline(never)]
fn runtime_seed() -> u64 {
    let rsp: u64;
    // SAFETY: reading RSP into a register; no memory or flag effect.
    unsafe { core::arch::asm!("mov {}, rsp", out(reg) rsp, options(nomem, nostack)) };
    rsp
}

// Poison every nonvolatile register, run one process, and report what came
// back. `(out, poison) -> ()`, with `out` a `[u64; 9]`: eight registers
// followed by the process exit code.
//
// This lives in `global_asm!` on purpose. The whole point is that nothing may
// sit between the poisoning and the read-back except the call under test, and
// that is not something Rust source can promise. Written in Rust, the compiler
// is free to use RBX or R12 for its own purposes in between (it did exactly
// that: an earlier version of this test kept `proc::run`'s result in RBX
// across the read-back and reported a clobber that was not one). In assembly
// the bracket is explicit, so a mismatch can only mean the callee broke the
// ABI.
//
// `RCX` is volatile, so `out` is stashed above the callee's shadow space
// (`[rsp + 32]` and up at the call) where the callee may not write.
core::arch::global_asm!(
    r#"
    .text
    .global aios_abi_probe
    .align 16

aios_abi_probe:
    push rbx
    push rbp
    push rsi
    push rdi
    push r12
    push r13
    push r14
    push r15

    # 32 bytes of shadow space for the callee plus 8 for our stash, keeping
    # RSP 16-byte aligned at the `call`.
    sub rsp, 40
    mov [rsp + 32], rcx

    mov rbx, rdx
    mov rbp, rdx
    mov rsi, rdx
    mov rdi, rdx
    mov r12, rdx
    mov r13, rdx
    mov r14, rdx
    mov r15, rdx

    call aios_ring3_probe_run

    mov r10, [rsp + 32]
    mov [r10 + 0],  rbx
    mov [r10 + 8],  rbp
    mov [r10 + 16], rdi
    mov [r10 + 24], rsi
    mov [r10 + 32], r12
    mov [r10 + 40], r13
    mov [r10 + 48], r14
    mov [r10 + 56], r15
    mov [r10 + 64], rax

    add rsp, 40
    pop r15
    pop r14
    pop r13
    pop r12
    pop rdi
    pop rsi
    pop rbp
    pop rbx
    ret
"#
);

extern "C" {
    fn aios_abi_probe(out: *mut u64, poison: u64);
}

/// The call under test, isolated so `aios_abi_probe` brackets exactly one
/// thing. Returns the process exit code, or `i64::MIN` if it did not run.
#[no_mangle]
extern "C" fn aios_ring3_probe_run() -> i64 {
    crate::proc::run("hello", &[]).unwrap_or(i64::MIN)
}

/// Names for the register snapshot, for a readable failure line.
const REG_NAMES: [&str; 8] = ["rbx", "rbp", "rdi", "rsi", "r12", "r13", "r14", "r15"];

/// Back-to-back process exits: every run must report the same exit code.
///
/// Catches state that a single exit leaves dirty — a saved context that is not
/// fully re-initialised, or a syscall stack that is not rewound — which is
/// invisible when the suite only ever runs one process twice.
pub fn rapid_exit() -> Result<(), &'static str> {
    for _ in 0..RAPID_EXITS {
        must_exit("hello", 0)?;
    }
    Ok(())
}

/// Repeated syscall-heavy runs.
///
/// `syscall_safe` issues syscalls with deliberately bad operands and checks
/// the errors itself; `echo` turns each argument into a `SYS_WRITE`. Both
/// exercise the `SYSRETQ` return far more heavily than `hello` does, so this
/// is what catches a return path that only survives a handful of transitions.
pub fn syscall_storm() -> Result<(), &'static str> {
    for _ in 0..STORM_RUNS {
        must_exit("syscall_safe", 0)?;
        // echo x y z: three writes plus the exit, all through the syscall path.
        match crate::proc::run("echo", &["x", "y", "z"]) {
            Ok(0) => {}
            Ok(_) => return Err("echo: unexpected exit code"),
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Fault-and-continue: a process killed by a fault must not damage the next
/// one.
///
/// A faulting process is terminated from `generic_exception_handler`, i.e.
/// from interrupt context, which reaches `aios_resume_kernel` by a different
/// route than `SYS_EXIT` does. Interleaving faults with clean runs is what
/// proves the kernel survives the exception return and can still run a
/// process afterwards.
pub fn fault_continue() -> Result<(), &'static str> {
    const FAULTING: [&str; 3] = ["divide_by_zero", "invalid_opcode", "bad_pointer"];
    for name in FAULTING {
        // The exit code of a killed process is not specified; surviving is.
        if crate::proc::run(name, &[]).is_err() {
            return Err("faulting program did not run to completion");
        }
        must_exit("hello", 0)?;
    }
    Ok(())
}

/// The calling-convention contract, stated directly.
///
/// Poisons every nonvolatile register with a distinctive pattern, performs a
/// full Ring-3 round trip, and requires every one of them to come back with
/// that pattern intact. This is the assertion `aios_jump_user` and
/// `aios_resume_kernel` exist to satisfy: if either clobbers a callee-saved
/// register, or if `KernelCtx` is missing one, the round trip corrupts
/// whatever the compiler happened to park there.
///
/// The probe is `global_asm` so the poison/read-back bracket cannot be
/// widened by the optimiser — see `aios_abi_probe`.
pub fn abi_nonvolatile() -> Result<(), &'static str> {
    const POISON: u64 = 0x5A5A_A5A5_1234_5678;
    let mut out = [0u64; 9];
    // SAFETY: `out` is a live `[u64; 9]`; the probe writes eight register
    // values plus the exit code into exactly those slots.
    unsafe {
        aios_abi_probe(out.as_mut_ptr(), POISON);
    }

    for i in 0..REG_NAMES.len() {
        if out[i] != POISON {
            crate::kprintln!(
                "abi_nonvolatile: {} clobbered 0x{:x} -> 0x{:x}",
                REG_NAMES[i],
                POISON,
                out[i]
            );
            return Err(reg_clobbered(i));
        }
    }
    // The exit code rides along in slot 8 so the round trip is asserted to
    // have actually happened, not merely to have returned.
    if out[8] != 0 {
        return Err("hello: unexpected exit code");
    }
    Ok(())
}

const REG_CLOBBER_MESSAGES: [&str; 8] = [
    "rbx clobbered across the Ring-3 round trip",
    "rbp clobbered across the Ring-3 round trip",
    "rdi clobbered across the Ring-3 round trip",
    "rsi clobbered across the Ring-3 round trip",
    "r12 clobbered across the Ring-3 round trip",
    "r13 clobbered across the Ring-3 round trip",
    "r14 clobbered across the Ring-3 round trip",
    "r15 clobbered across the Ring-3 round trip",
];

fn reg_clobbered(i: usize) -> &'static str {
    REG_CLOBBER_MESSAGES[i]
}

/// The same contract, under register pressure.
///
/// Sixteen independent values derived from a runtime seed are held live across
/// the round trip. They cannot be rematerialised (the seed is not a constant),
/// so with only a handful of volatile registers available the allocator must
/// spill them into the callee-saved set and into stack slots — which is
/// exactly the situation that made the old inline-asm entry path fail only for
/// some inlining decisions.
///
/// This is the optimizer-sensitive test: it is the one whose outcome used to
/// flip when unrelated code was added nearby, because it depends on where the
/// allocator puts things rather than on any property of the program.
#[inline(never)]
pub fn abi_register_pressure() -> Result<(), &'static str> {
    let seed = runtime_seed();
    const N: usize = 16;
    let mut live = [0u64; N];
    let mut i = 0;
    while i < N {
        live[i] = seed
            .wrapping_mul(0x9E37_79B9_7F4A_7C15)
            .wrapping_add((i as u64 + 1).wrapping_mul(0x2545_F491_4F6C_DD1D));
        i += 1;
    }
    let want = live;

    let code = crate::proc::run("hello", &[]);

    if code != Ok(0) {
        return Err("hello: unexpected exit code");
    }
    if live != want {
        return Err("live state across the Ring-3 round trip was corrupted");
    }
    Ok(())
}

/// The first user instruction must not expose kernel pointers.
///
/// `entry_gprs` snapshots every GPR that is not an entry argument before its
/// first call or syscall. RDI/RSI are deliberately excluded: they carry the
/// documented argc/argv pair.
pub fn entry_gprs_are_zero() -> Result<(), &'static str> {
    must_exit("entry_gprs", 0)
}

/// Run every Ring-3 exit/return regression test.
///
/// Returns `(passed, failed)`; each case emits its own
/// `[TEST:BEGIN]`/`[TEST:PASS]`/`[TEST:FAIL]` markers so the harness reports
/// which case broke instead of one aggregate result.
pub fn run() -> (u32, u32) {
    let mut passed = 0u32;
    let mut failed = 0u32;

    macro_rules! case {
        ($name:expr, $body:expr) => {{
            let name: &str = $name;
            crate::kprintln!("[TEST:BEGIN] {}", name);
            match $body {
                Ok(()) => {
                    crate::kprintln!("[TEST:PASS] {}", name);
                    passed += 1;
                }
                Err(reason) => {
                    crate::kprintln!("[TEST:FAIL] {} reason=\"{}\"", name, reason);
                    failed += 1;
                }
            }
        }};
    }

    case!("ring3_exit.rapid", rapid_exit());
    case!("ring3_exit.syscall_storm", syscall_storm());
    case!("ring3_exit.fault_continue", fault_continue());
    case!("ring3_exit.abi_nonvolatile", abi_nonvolatile());
    case!("ring3_exit.abi_register_pressure", abi_register_pressure());
    case!("ring3_exit.entry_gprs_are_zero", entry_gprs_are_zero());

    (passed, failed)
}
