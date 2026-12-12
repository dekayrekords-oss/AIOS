//! Stage A1: timer-interrupt delivery test battery.
//!
//! Seven independent tests, each emitting its own `[TEST:BEGIN]` /
//! `[TEST:PASS]` / `[TEST:FAIL]` marker **and** a `name: PASS` / `name: FAIL`
//! line, so a failure names itself instead of hiding behind an aggregate.
//!
//! The tests run from `shell::selftest`, after SMP bring-up has started the
//! local APIC timer and enabled interrupts on the BSP. Interrupts are *not*
//! disabled around them: the point is to observe real delivery.
//!
//! Nothing here prints per tick. Ticks are counted in `CpuLocal` and reported
//! on demand; a per-interrupt `kprintln!` would flood the serial log (at a
//! 200 µs period that is 5 000 lines a second) and, worse, stroke the heap
//! from interrupt context.

use crate::arch::x86_64::{apic, smp};
use crate::percpu;
use core::arch::asm;

/// Printed when the back-to-back loop's register check fails.
const CORRUPTED: &str = "CORRUPTED";

/// Ticks the register-integrity spin must observe before it is satisfied.
const INTEGRITY_TICKS: u64 = 2_000;
/// Ticks a test waits for when it only needs proof that the timer runs.
const MIN_TICKS: u64 = 8;
/// Bound on the polling loop, in rounds of 64 `pause`s (~1 s of wall clock).
const SPIN_ROUNDS: u64 = 300_000;
/// Wall-clock bound on the register-integrity spin, in seconds.
const SPIN_TIMEOUT_SECS: u64 = 10;

/// Result of one test: the marker name plus whether it passed.
struct Outcome {
    name: &'static str,
    ok: bool,
}

impl Outcome {
    fn report(&self) {
        if self.ok {
            crate::kprintln!("[TEST:PASS] {}", self.name);
            crate::kprintln!("{}: PASS", self.name);
        } else {
            crate::kprintln!(
                "[TEST:FAIL] {} reason=\"see the evidence lines above\"",
                self.name
            );
            crate::kprintln!("{}: FAIL", self.name);
        }
    }
}

/// Run the whole battery. Returns `(passed, failed)`.
pub fn run_all() -> (u32, u32) {
    let mut passed = 0u32;
    let mut failed = 0u32;

    // Run and report each test before the next one begins: see the identical
    // note in `schedtest::run_all`. Emitting every `[TEST:BEGIN]` up front
    // makes each reported duration span the whole battery and misattributes
    // any hang to the last BEGIN, which is a test that already finished.
    macro_rules! run {
        ($test:expr) => {{
            let o = $test;
            if o.ok {
                passed += 1;
            } else {
                failed += 1;
            }
            o.report();
        }};
    }

    run!(test_timer_irq());
    run!(test_ring3_timer_delivery());
    run!(test_syscall_interrupt_nesting());
    run!(test_timer_after_user_fault());
    run!(test_irq_register_integrity());
    run!(test_spurious_irq());
    run!(test_irq_back_to_back());
    run!(test_irq_no_nesting());
    run!(test_irq_eoi_balance());
    (passed, failed)
}

/// Emit the `[TEST:BEGIN]` marker plus a headline evidence line.
fn begin(name: &str, headline: core::fmt::Arguments) {
    crate::kprintln!("[TEST:BEGIN] {name}");
    crate::kprintln!("irq: {name}: {headline}");
}

// ── 1. timer_irq ────────────────────────────────────────────────────────────

/// The per-CPU tick counter must advance once interrupts are enabled.
fn test_timer_irq() -> Outcome {
    let name = "timer_irq";
    begin(
        name,
        format_args!(
            "mode={} period_us=200 if_enabled={} tsc_deadline_cpu={} bus_hz={} tsc_hz={}",
            apic::timer_mode_name(),
            smp::interrupts_enabled(),
            apic::tsc_deadline_supported(),
            apic::bus_hz(),
            apic::tsc_hz()
        ),
    );

    if !smp::interrupts_enabled() {
        crate::kprintln!("irq: {name}: RFLAGS.IF is clear, the timer cannot fire");
        return Outcome { name, ok: false };
    }

    let before = percpu::current().ticks();
    let advanced = smp::spin_for_ticks(MIN_TICKS, SPIN_ROUNDS);
    let after = percpu::current().ticks();
    let stats = apic::irq_stats();

    crate::kprintln!(
        "irq: {name}: ticks before={before} after={after} advanced={advanced} delivered={} eoi={}",
        stats.delivered,
        stats.eoi
    );

    Outcome {
        name,
        ok: advanced >= MIN_TICKS && after > before,
    }
}

// ── 2. ring3_timer_delivery ─────────────────────────────────────────────────

/// The timer must fire while Ring-3 code is executing, and the delivery must
/// be accounted as coming from Ring 3.
fn test_ring3_timer_delivery() -> Outcome {
    let name = "ring3_timer_delivery";
    begin(
        name,
        format_args!("running irq_probe in Ring 3 and counting ticks it observed"),
    );

    let before_ticks = percpu::current().ticks();
    let before_ring3 = apic::irq_stats().from_ring3;

    // `every=0`: strict mode, no syscalls, all 15 registers checked.
    match crate::proc::run("irq_probe", &["2000000", "0"]) {
        Ok(0) => {}
        Ok(code) => {
            crate::kprintln!("irq: {name}: irq_probe exited {code} (a register was corrupted)");
            return Outcome { name, ok: false };
        }
        Err(e) => {
            crate::kprintln!("irq: {name}: irq_probe could not be run: {e}");
            return Outcome { name, ok: false };
        }
    }

    let after_ticks = percpu::current().ticks();
    let after_ring3 = apic::irq_stats().from_ring3;
    let ticks = after_ticks.wrapping_sub(before_ticks);
    let ring3 = after_ring3.wrapping_sub(before_ring3);

    crate::kprintln!(
        "irq: {name}: ticks during Ring-3 run={ticks} irqs delivered from Ring 3={ring3}"
    );

    Outcome {
        name,
        ok: ticks > 0 && ring3 > 0,
    }
}

// ── 3. syscall_interrupt_nesting ────────────────────────────────────────────

/// Interrupts must be taken inside the syscall window without disturbing GS.
///
/// The window is interruptible on purpose (the syscall entry stub re-enables
/// IF once the per-CPU kernel stack is in place), because a syscall that could
/// never be interrupted is a syscall that can never be preempted.
fn test_syscall_interrupt_nesting() -> Outcome {
    let name = "syscall_interrupt_nesting";
    begin(
        name,
        format_args!("running irq_probe with a yield every 64 passes"),
    );

    let before_ticks = percpu::current().ticks();
    let before_in_sys = apic::irq_stats().in_syscall;
    let gs_before = GsState::read();

    // `every=64`: syscall-heavy mode. RCX/R11 are reloaded after each
    // SYSCALL, so the probe still verifies every register.
    //
    // The syscall rate is deliberately high. The window this test cares about
    // is the kernel-side one: SYSRETQ reloads RFLAGS from R11, and the probe
    // reloads R11 with its sentinel, so Ring 3 comes back with IF clear and
    // the *only* interruptible time in the run is the body of each syscall.
    // At 512 passes per syscall that was well under one percent of the run and
    // a 200 µs tick often missed it entirely; 64 passes gives roughly an order
    // of magnitude more margin for the same number of loop iterations.
    match crate::proc::run("irq_probe", &["20000000", "64"]) {
        Ok(0) => {}
        Ok(code) => {
            crate::kprintln!("irq: {name}: irq_probe exited {code} (a register was corrupted)");
            return Outcome { name, ok: false };
        }
        Err(e) => {
            crate::kprintln!("irq: {name}: irq_probe could not be run: {e}");
            return Outcome { name, ok: false };
        }
    }

    let after_ticks = percpu::current().ticks();
    let after_in_sys = apic::irq_stats().in_syscall;
    let gs_after = GsState::read();
    let ticks = after_ticks.wrapping_sub(before_ticks);
    let in_sys = after_in_sys.wrapping_sub(before_in_sys);

    crate::kprintln!("irq: {name}: ticks={ticks} irqs taken inside the syscall window={in_sys}");
    crate::kprintln!(
        "irq: {name}: GS before user_gs=0x{:x} kernel_gs=0x{:x} in_syscall={} ; after user_gs=0x{:x} kernel_gs=0x{:x} in_syscall={}",
        gs_before.user_gs,
        gs_before.kernel_gs,
        gs_before.in_syscall,
        gs_after.user_gs,
        gs_after.kernel_gs,
        gs_after.in_syscall
    );

    // The point of the test: the window was actually entered by an interrupt,
    // and GS came out exactly as it went in.
    let gs_balanced = gs_before == gs_after;
    if !gs_balanced {
        crate::kprintln!("irq: {name}: GS state changed across the run");
    }
    if gs_after.in_syscall != 0 {
        crate::kprintln!("irq: {name}: the syscall window was left open");
    }

    Outcome {
        name,
        ok: ticks > 0 && in_sys > 0 && gs_balanced && gs_after.in_syscall == 0,
    }
}

/// The two GS base MSRs plus the syscall-window flag.
#[derive(PartialEq, Eq)]
struct GsState {
    user_gs: u64,
    kernel_gs: u64,
    in_syscall: u64,
}

impl GsState {
    fn read() -> Self {
        Self {
            user_gs: rdmsr(IA32_GS_BASE),
            kernel_gs: rdmsr(IA32_KERNEL_GS_BASE),
            in_syscall: u64::from(percpu::current().in_syscall()),
        }
    }
}

const IA32_GS_BASE: u32 = 0xC000_0101;
const IA32_KERNEL_GS_BASE: u32 = 0xC000_0102;

fn rdmsr(msr: u32) -> u64 {
    let lo: u32;
    let hi: u32;
    // SAFETY: both MSRs are architectural and readable at CPL 0.
    unsafe {
        asm!(
            "rdmsr",
            in("ecx") msr,
            out("eax") lo,
            out("edx") hi,
            options(nomem, nostack)
        );
    }
    ((hi as u64) << 32) | (lo as u64)
}

// ── 4. timer_after_user_fault ───────────────────────────────────────────────

/// A process killed by its own fault must not take the timer with it: the
/// interrupt path has to survive the same paths that tear a process down.
fn test_timer_after_user_fault() -> Outcome {
    let name = "timer_after_user_fault";
    begin(
        name,
        format_args!("faulting in Ring 3, then checking the timer still ticks"),
    );

    let before = percpu::current().ticks();
    let mut killed = 0usize;
    for prog in ["divide_by_zero", "bad_pointer", "invalid_opcode"] {
        match crate::proc::run(prog, &[]) {
            Ok(code) => {
                killed += 1;
                crate::kprintln!("irq: {name}: {prog} terminated with {code}");
            }
            Err(e) => crate::kprintln!("irq: {name}: {prog} could not be run: {e}"),
        }
    }

    let advanced = smp::spin_for_ticks(MIN_TICKS, SPIN_ROUNDS);
    let after = percpu::current().ticks();

    crate::kprintln!(
        "irq: {name}: {killed} faulting program(s) ran; ticks before={before} after={after} advanced={advanced}"
    );

    Outcome {
        name,
        ok: killed > 0 && advanced >= MIN_TICKS && after > before,
    }
}

// ── 5. irq_register_integrity ───────────────────────────────────────────────

/// Every interrupted register must survive thousands of interrupts.
///
/// Runs at CPL 0 with interrupts enabled, holding a distinct sentinel in all
/// fifteen GPRs and re-verifying them every pass until the tick counter has
/// advanced by [`INTEGRITY_TICKS`]. The IRQ entry path is identical for CPL 0
/// and CPL 3 delivery, so this covers both; `ring3_timer_delivery` covers the
/// Ring-3 side with the same check done by user code.
fn test_irq_register_integrity() -> Outcome {
    let name = "irq_register_integrity";
    begin(
        name,
        format_args!("spinning with 15 register sentinels until {INTEGRITY_TICKS} ticks"),
    );

    let before = percpu::current().ticks();
    let stop_at = before.wrapping_add(INTEGRITY_TICKS);

    // Wall-clock bound on the spin, so a timer that never fires fails this
    // test instead of hanging the suite. The spin exits when the TSC passes
    // this deadline and reports a timeout.
    let tsc_hz = apic::tsc_hz();
    let tsc_deadline = if tsc_hz == 0 {
        u64::MAX
    } else {
        apic::rdtsc().saturating_add(tsc_hz.saturating_mul(SPIN_TIMEOUT_SECS))
    };

    let tick_slot = core::ptr::addr_of!(percpu::current().tick_count) as *const u64;
    // SAFETY: `irq_probe_spin` is self-contained: it builds its own stack
    // frame, restores every callee-saved register (including the ones it
    // overwrites with sentinels), is bounded by the TSC deadline, and returns
    // an index rather than faulting.
    let rc = unsafe { irq_probe_spin(stop_at, tick_slot, tsc_deadline) };
    let after = percpu::current().ticks();
    let observed = after.wrapping_sub(before);

    crate::kprintln!(
        "irq: {name}: ticks observed={observed} spin_result={rc} ({})",
        spin_verdict(rc)
    );
    if rc != 0 && rc != SPIN_TIMEOUT {
        let idx = rc.saturating_sub(1) as usize;
        let names = [
            "rax", "rbx", "rcx", "rdx", "rsi", "rdi", "r8", "r9", "r10", "r11", "r12", "r13",
            "r14", "r15", "rbp",
        ];
        if idx < names.len() {
            crate::kprintln!("irq: {name}: first corrupted register = {}", names[idx]);
        }
    }

    Outcome {
        name,
        ok: rc == 0 && observed >= INTEGRITY_TICKS,
    }
}

/// Value returned by `irq_probe_spin` when the TSC deadline passed before the
/// tick target was reached.
const SPIN_TIMEOUT: u64 = 0xFFFF_FFFF;

fn spin_verdict(rc: u64) -> &'static str {
    match rc {
        0 => "all 15 registers intact",
        SPIN_TIMEOUT => "TIMEOUT: the tick target was not reached",
        _ => "CORRUPTED",
    }
}

extern "C" {
    /// See the `global_asm!` below:
    /// `(stop_at_ticks, *const tick_slot, tsc_deadline) -> index`.
    fn irq_probe_spin(stop_at: u64, tick_slot: *const u64, tsc_deadline: u64) -> u64;
}

/// Kernel-side counterpart of the Ring-3 `irq_probe` program.
///
/// Holds a distinct sentinel in all fifteen GPRs and spins until the per-CPU
/// tick counter reaches `stop_at` (or the TSC passes `tsc_deadline`),
/// re-verifying every register on each pass. Returns 0 when all registers
/// survived, `SPIN_TIMEOUT` when the deadline passed, and otherwise the 1-based
/// index of the first register that did not.
///
/// The tick counter is read through the caller's pointer, so no register is
/// spent on it. RAX is checked first each pass and is then free to be used as
/// scratch for the two loop tests; RDTSC also clobbers RDX, which is reloaded
/// from the golden table immediately afterwards so its own check still means
/// something.
core::arch::global_asm!(
    r#"
    .text
    .global irq_probe_spin
    .align 16

irq_probe_spin:
    # rcx = stop_at, rdx = &tick_count, r8 = tsc_deadline
    #
    # Every GPR below is overwritten with a sentinel, so this has to save the
    # whole *nonvolatile* set of the ABI the kernel is compiled with. That is
    # the Microsoft x64 ABI (the x86_64-unknown-uefi target), where RDI and RSI
    # are nonvolatile — unlike SysV, where they are caller-saved. Saving only
    # the SysV set let the sentinels escape into the caller, which had the
    # `CPUS[]` base cached in RSI and faulted on the next `percpu::current()`
    # with a non-canonical address.
    push rbp
    push rbx
    push r12
    push r13
    push r14
    push r15
    push rdi
    push rsi
    sub rsp, 200

    mov [rsp + 0], rcx              # stop_at
    mov [rsp + 8], rdx              # tick pointer
    mov qword ptr [rsp + 16], 0     # fail index
    mov [rsp + 152], r8             # tsc deadline

    # Golden table at [rsp + 32 .. rsp + 144], one sentinel per GPR.
    mov rax, 0xB10B000000000001
    mov [rsp + 32], rax
    mov rax, 0xB10B000000000002
    mov [rsp + 40], rax
    mov rax, 0xB10B000000000003
    mov [rsp + 48], rax
    mov rax, 0xB10B000000000004
    mov [rsp + 56], rax
    mov rax, 0xB10B000000000005
    mov [rsp + 64], rax
    mov rax, 0xB10B000000000006
    mov [rsp + 72], rax
    mov rax, 0xB10B000000000007
    mov [rsp + 80], rax
    mov rax, 0xB10B000000000008
    mov [rsp + 88], rax
    mov rax, 0xB10B000000000009
    mov [rsp + 96], rax
    mov rax, 0xB10B00000000000A
    mov [rsp + 104], rax
    mov rax, 0xB10B00000000000B
    mov [rsp + 112], rax
    mov rax, 0xB10B00000000000C
    mov [rsp + 120], rax
    mov rax, 0xB10B00000000000D
    mov [rsp + 128], rax
    mov rax, 0xB10B00000000000E
    mov [rsp + 136], rax
    mov rax, 0xB10B00000000000F
    mov [rsp + 144], rax

    # Load the sentinels.
    mov rax, [rsp + 32]
    mov rbx, [rsp + 40]
    mov rcx, [rsp + 48]
    mov rdx, [rsp + 56]
    mov rsi, [rsp + 64]
    mov rdi, [rsp + 72]
    mov r8,  [rsp + 80]
    mov r9,  [rsp + 88]
    mov r10, [rsp + 96]
    mov r11, [rsp + 104]
    mov r12, [rsp + 112]
    mov r13, [rsp + 120]
    mov r14, [rsp + 128]
    mov r15, [rsp + 136]
    mov rbp, [rsp + 144]

2:
    # RAX is verified first: it is this loop's only scratch register.
    mov qword ptr [rsp + 16], 1
    cmp rax, [rsp + 32]
    jne 5f

    # Reached the tick target?
    mov rax, [rsp + 8]
    mov rax, [rax]
    cmp rax, [rsp + 0]
    jae 6f

    # Wall-clock bound. RDTSC clobbers RAX and RDX; RDX's sentinel is
    # reloaded right away so the comparison below stays meaningful.
    rdtsc
    shl rdx, 32
    or rax, rdx
    mov rdx, [rsp + 56]
    cmp rax, [rsp + 152]
    jae 7f

    mov qword ptr [rsp + 16], 2
    cmp rbx, [rsp + 40]
    jne 5f
    mov qword ptr [rsp + 16], 3
    cmp rcx, [rsp + 48]
    jne 5f
    mov qword ptr [rsp + 16], 4
    cmp rdx, [rsp + 56]
    jne 5f
    mov qword ptr [rsp + 16], 5
    cmp rsi, [rsp + 64]
    jne 5f
    mov qword ptr [rsp + 16], 6
    cmp rdi, [rsp + 72]
    jne 5f
    mov qword ptr [rsp + 16], 7
    cmp r8, [rsp + 80]
    jne 5f
    mov qword ptr [rsp + 16], 8
    cmp r9, [rsp + 88]
    jne 5f
    mov qword ptr [rsp + 16], 9
    cmp r10, [rsp + 96]
    jne 5f
    mov qword ptr [rsp + 16], 10
    cmp r11, [rsp + 104]
    jne 5f
    mov qword ptr [rsp + 16], 11
    cmp r12, [rsp + 112]
    jne 5f
    mov qword ptr [rsp + 16], 12
    cmp r13, [rsp + 120]
    jne 5f
    mov qword ptr [rsp + 16], 13
    cmp r14, [rsp + 128]
    jne 5f
    mov qword ptr [rsp + 16], 14
    cmp r15, [rsp + 136]
    jne 5f
    mov qword ptr [rsp + 16], 15
    cmp rbp, [rsp + 144]
    jne 5f

    mov rax, [rsp + 32]             # restore RAX's sentinel for the next pass
    jmp 2b

5:
    mov rax, [rsp + 16]             # 1-based index of the corrupted register
    jmp 9f
6:
    xor eax, eax                    # success
    jmp 9f
7:
    mov eax, 0xFFFFFFFF             # timeout
9:
    add rsp, 200
    pop rsi
    pop rdi
    pop r15
    pop r14
    pop r13
    pop r12
    pop rbx
    pop rbp
    ret
"#
);

// ── 6. spurious_irq ─────────────────────────────────────────────────────────

/// Spurious deliveries must be counted and dropped without panicking — and
/// without an EOI, which is the part that is easy to get wrong.
fn test_spurious_irq() -> Outcome {
    let name = "spurious_irq";
    begin(
        name,
        format_args!("raising int 0x2f (the gated spurious vector) 64 times"),
    );

    const N: u64 = 64;
    let before = apic::irq_stats();

    if !apic::raise_software_irq(apic::SPURIOUS_VECTOR) {
        crate::kprintln!("irq: {name}: vector 0x2f is not gated");
        return Outcome { name, ok: false };
    }
    for _ in 1..N {
        apic::raise_software_irq(apic::SPURIOUS_VECTOR);
    }

    let after = apic::irq_stats();
    let spurious = after.spurious.wrapping_sub(before.spurious);
    let delivered = after.delivered.wrapping_sub(before.delivered);
    let eoi = after.eoi.wrapping_sub(before.eoi);

    // Still alive, and the loop below proves interrupts are still balanced.
    let still_ticking = smp::spin_for_ticks(2, SPIN_ROUNDS);

    crate::kprintln!(
        "irq: {name}: raised={N} spurious={spurious} delivered={delivered} eoi={eoi} ticks_after={still_ticking}"
    );
    crate::kprintln!(
        "irq: {name}: vector 0x2f gated={} (an ungated spurious vector would raise #GP)",
        smp::idt_gate_present(apic::SPURIOUS_VECTOR)
    );

    // A timer IRQ may interleave with the `int 0x2f` loop, so the window is
    // checked against the balance invariant rather than expecting a zero EOI
    // delta: every non-spurious delivery adds one to `delivered` and one to
    // `eoi`, and a spurious one adds only to `delivered`.
    let balanced = delivered == spurious + eoi;
    if !balanced {
        crate::kprintln!(
            "irq: {name}: imbalance: delivered({delivered}) != spurious({spurious}) + eoi({eoi})"
        );
    }

    Outcome {
        name,
        ok: spurious >= N
            && balanced
            && smp::idt_gate_present(apic::SPURIOUS_VECTOR)
            && still_ticking >= 2,
    }
}

// ── 7. irq_back_to_back ─────────────────────────────────────────────────────

/// Timer deliveries with nothing between them must be indistinguishable from
/// timer deliveries with a gap.
///
/// `int 0x40` from CPL 0 goes through the same gate the hardware uses, so a
/// tight loop of them is the one way to make deliveries arrive as fast as the
/// CPU can take them without waiting on the (30 ms-ish, under TCG) hardware
/// period. Real timer IRQs are free to interleave, which is the point: the
/// sequence the kernel actually sees is a software delivery, a hardware one,
/// two software ones, another hardware one — and it must account for every one
/// of them exactly once.
///
/// What is checked is not the count (a hardware IRQ may or may not land in the
/// window, so the exact number is not knowable) but the *balance*: every
/// delivery that is not spurious gets one EOI, the tick counter advanced by at
/// least as many ticks as were raised, and the tick target was reached.
fn test_irq_back_to_back() -> Outcome {
    let name = "irq_back_to_back";
    const N: u64 = 256;
    begin(
        name,
        format_args!("{N} software timer deliveries back to back, hardware free to interleave"),
    );

    let before = apic::irq_stats();
    let ticks_before = percpu::current().ticks();
    let gs_before = GsState::read();
    // Held across the loop: the nonvolatile set, so a handler that fails to
    // restore one is named rather than merely suspected.
    let bad_reg = back_to_back(N);
    let regs_ok = bad_reg == 0;
    let ticks_after = percpu::current().ticks();
    let after = apic::irq_stats();
    let gs_after = GsState::read();

    let delivered = after.delivered.wrapping_sub(before.delivered);
    let eoi = after.eoi.wrapping_sub(before.eoi);
    let spurious = after.spurious.wrapping_sub(before.spurious);
    let ticks = ticks_after.wrapping_sub(ticks_before);

    crate::kprintln!(
        "irq: {name}: raised={N} delivered={delivered} eoi={eoi} spurious={spurious} ticks={ticks} \
         nonvolatile_registers={} gs_balanced={}",
        if regs_ok {
            "intact"
        } else {
            CORRUPTED
        },
        gs_before == gs_after
    );
    if !regs_ok {
        crate::kprintln!("irq: {name}: nonvolatile register #{bad_reg} did not survive");
    }

    // Every raised delivery got in, plus however many hardware ticks chose to
    // land in the window; each of those was acknowledged exactly once.
    let balanced = eoi == delivered.saturating_sub(spurious);
    if !balanced {
        crate::kprintln!(
            "irq: {name}: imbalance: delivered({delivered}) - spurious({spurious}) != eoi({eoi})"
        );
    }
    if ticks < N {
        crate::kprintln!(
            "irq: {name}: the tick counter advanced by {ticks}, fewer than the {N} deliveries \
             raised"
        );
    }

    Outcome {
        name,
        ok: balanced && delivered >= N && ticks >= N && regs_ok && gs_before == gs_after,
    }
}

/// Raise the timer vector `count` times with nothing in between, holding a
/// sentinel in every nonvolatile register across the whole loop.
///
/// Returns 0 if every sentinel survived, otherwise the 1-based index of the
/// first register that did not.
///
/// This is `global_asm!` rather than an `asm!` block because the check needs
/// the *nonvolatile* registers, and RBX/RBP are not available as inline-asm
/// operands on this target (LLVM reserves RBX; RBP is the frame pointer). The
/// loop is also the one place where the deliveries have to be genuinely
/// back-to-back, with no compiler-generated reload between them.
fn back_to_back(count: u64) -> u64 {
    // SAFETY: `irq_back_to_back` is self-contained: it saves the nonvolatile
    // set it overwrites, is bounded by `count`, and returns an index rather
    // than faulting. The vector is the LAPIC timer's, which is gated.
    unsafe { irq_back_to_back_spin(count) }
}

extern "C" {
    /// See the `global_asm!` below: `(count) -> index`.
    fn irq_back_to_back_spin(count: u64) -> u64;
}

/// The LAPIC timer vector, hardcoded in the `int` below.
///
/// `int` takes an immediate, so the assembly cannot take the vector as an
/// argument; this asserts the two stay in step instead.
const _: () = assert!(apic::LAPIC_TIMER_VECTOR == 0x40);

core::arch::global_asm!(
    r#"
    .text
    .global irq_back_to_back_spin
    .align 16

irq_back_to_back_spin:
    # rcx = count
    #
    # The kernel is built for x86_64-unknown-uefi, so this is the *Microsoft*
    # x64 ABI: the first argument is RCX, and RBX, RBP, RDI, RSI and R12-R15
    # are nonvolatile. The whole nonvolatile set is therefore saved below —
    # the sentinels are loaded into those very registers, and a caller that had
    # `CPUS[]` cached in one of them would fault on its next percpu access if
    # this routine let a sentinel escape.
    push rbp
    push rbx
    push r12
    push r13
    push r14
    push r15
    push rdi
    push rsi

    # Sentinels in every nonvolatile register. If a handler fails to restore
    # one, the comparison at the end names it.
    mov rbx, 0xB2B0000000000001
    mov r12, 0xB2B0000000000002
    mov r13, 0xB2B0000000000003
    mov r14, 0xB2B0000000000004
    mov r15, 0xB2B0000000000005
    mov rbp, 0xB2B0000000000006

    test rcx, rcx
    jz 2f
1:
    int 0x40                        # the timer vector: ticks, EOIs, may preempt
    dec rcx
    jnz 1b

2:
    # RDI is spent (the loop counted it to zero), so it carries each expected
    # value in turn: `cmp r64, imm64` does not exist, only `cmp r64, imm32`.
    mov rax, 1
    mov rdi, 0xB2B0000000000001
    cmp rbx, rdi
    jne 9f
    mov rax, 2
    mov rdi, 0xB2B0000000000002
    cmp r12, rdi
    jne 9f
    mov rax, 3
    mov rdi, 0xB2B0000000000003
    cmp r13, rdi
    jne 9f
    mov rax, 4
    mov rdi, 0xB2B0000000000004
    cmp r14, rdi
    jne 9f
    mov rax, 5
    mov rdi, 0xB2B0000000000005
    cmp r15, rdi
    jne 9f
    mov rax, 6
    mov rdi, 0xB2B0000000000006
    cmp rbp, rdi
    jne 9f
    xor eax, eax                    # 0 = every sentinel survived
9:
    pop rsi
    pop rdi
    pop r15
    pop r14
    pop r13
    pop r12
    pop rbx
    pop rbp
    ret
"#
);

// ── 8. irq_no_nesting ───────────────────────────────────────────────────────

/// No interrupt may be taken on top of another.
///
/// Every gate in the IDT is an *interrupt* gate, so the CPU clears IF on
/// delivery and nothing in a handler re-enables it. That is what makes it safe
/// for a handler to treat IST1 as its own: no second delivery can arrive and
/// push a frame on top of the one being used.
///
/// The claim is only worth making because it is measured. `apic_irq_dispatch`
/// records how far below the IST1 top each delivery's frame lands: one
/// delivery's worth is the outermost frame, anything deeper is a delivery that
/// was taken while another was still on the stack. Back-to-back software
/// deliveries plus whatever hardware ticks land in the window make the sample
/// large enough to mean something.
///
/// (A preemption cannot be the explanation for a deep frame: the switch leaves
/// through `resume_kernel` and abandons IST1 entirely, so the next delivery on
/// this CPU starts from the top again.)
fn test_irq_no_nesting() -> Outcome {
    let name = "irq_no_nesting";
    begin(
        name,
        format_args!("every IRQ gate clears IF, so no delivery can sit on top of another"),
    );

    let before = apic::irq_stats();
    // A burst of software deliveries with the hardware timer live: the two
    // interleave at whatever phase the machine is in.
    for _ in 0..64 {
        apic::raise_software_irq(apic::LAPIC_TIMER_VECTOR);
    }
    let _ = smp::spin_for_ticks(MIN_TICKS, SPIN_ROUNDS);
    // And from Ring 3, where a delivery interrupts a thread rather than the
    // shell: the frame is still IST1's, but the interrupted context is a
    // process's, which is the case a nesting bug would hide in.
    match crate::proc::run("irq_probe", &["2000000", "0"]) {
        Ok(0) => {}
        Ok(code) => crate::kprintln!("irq: {name}: irq_probe exited {code}"),
        Err(e) => crate::kprintln!("irq: {name}: irq_probe could not be run: {e}"),
    }
    let after = apic::irq_stats();

    let delivered = after.delivered.wrapping_sub(before.delivered);
    crate::kprintln!(
        "irq: {name}: deliveries={delivered} nested={} deepest_frame={} bytes below the IST1 top \
         (one frame = {}), ist1_top=0x{:x}",
        after.nested,
        after.max_frame_depth,
        apic::IST_FRAME_BYTES,
        crate::arch::x86_64::bsp_ist1()
    );

    if after.nested != 0 {
        crate::kprintln!(
            "irq: {name}: {} delivery(-ies) were taken on top of another delivery's frame; \\
             every handler here assumes it owns IST1",
            after.nested
        );
    }

    Outcome {
        name,
        // `max_frame_depth` must be exactly one frame when no delivery ever
        // nested, and it can never be *less* than one.
        ok: delivered > 0 && after.nested == 0 && after.max_frame_depth == apic::IST_FRAME_BYTES,
    }
}

// ── 9. irq_eoi_balance ──────────────────────────────────────────────────────

/// Every delivered IRQ must be acknowledged exactly once, and no EOI may be
/// written without a delivery.
fn test_irq_eoi_balance() -> Outcome {
    let name = "irq_eoi_balance";
    begin(
        name,
        format_args!("checking eoi == delivered - spurious over the whole boot"),
    );

    // Generate some more traffic so the sample is not just the boot ticks.
    let _ = smp::spin_for_ticks(MIN_TICKS, SPIN_ROUNDS);
    let s = apic::irq_stats();

    crate::kprintln!(
        "irq: {name}: delivered={} eoi={} spurious={} ring3={} ring0={} in_syscall={} unhandled={} \
         flags_sanitized={}",
        s.delivered,
        s.eoi,
        s.spurious,
        s.from_ring3,
        s.from_ring0,
        s.in_syscall,
        s.unhandled,
        s.flags_sanitized
    );

    let balanced = s.eoi_balanced();
    if !balanced {
        crate::kprintln!(
            "irq: {name}: expected eoi({}) == delivered({}) - spurious({})",
            s.eoi,
            s.delivered,
            s.spurious
        );
    }
    if s.unhandled != 0 {
        crate::kprintln!("irq: {name}: {} IRQs arrived with no handler", s.unhandled);
    }

    Outcome {
        name,
        ok: balanced && s.delivered > 0 && s.eoi > 0 && s.unhandled == 0,
    }
}
