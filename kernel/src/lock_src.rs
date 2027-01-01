//! Kernel [`LockSource`] for Gate 5C production diagnostics.
//!
//! `sync_diag.rs` has no `crate::` dependencies so the host suite can compile
//! it. This module is the kernel side of that split: TSC milliseconds, the
//! per-CPU id, IRQ mask/restore for the IRQ-safe lock family, the
//! `[LOCK:ORDER]` reporter, and a fatal path that prints one `[LOCK:FATAL]`
//! line then halts. Consumers: `audit.ring` (Lane B1), `pmm.frames` (Lane B2),
//! `sched.runq` and `sched.shootdown` (Lane C1).

use crate::arch::x86_64::{apic, smp};
use crate::panic_line::PanicLine;
use crate::sync_diag::{CpuId, DiagSpinLock, FatalFailure, LockSource, OrderViolation, DIAG};

/// One `[LOCK:*]` line, built without core::fmt (Stage E6a-2 r3): every lock
/// acquisition reaches these reports, so formatting here put a formatting
/// cycle under every lock. The bytes equal the old `kprintln!` output; a line
/// longer than this ends in ` [truncated]`.
type DiagLine = PanicLine<192>;

#[inline(never)]
#[cold]
fn emit_diag(line: &mut DiagLine) {
    line.seal();
    crate::logger::emit_line_bytes(line.as_bytes());
}

#[inline(never)]
#[cold]
fn report_fatal(failure: FatalFailure<'_>) {
    let mut line = DiagLine::new();
    match failure {
        FatalFailure::Recursive { lock, owner } => {
            line.push(b"[LOCK:FATAL] recursive lock=");
            line.push(lock.as_bytes());
            line.push(b" owner=");
            line.push_decimal(u64::from(owner));
        }
        FatalFailure::Poisoned { lock } => {
            line.push(b"[LOCK:FATAL] poisoned lock=");
            line.push(lock.as_bytes());
        }
        FatalFailure::Timeout { lock, owner } => {
            line.push(b"[LOCK:FATAL] timeout lock=");
            line.push(lock.as_bytes());
            line.push(b" owner=");
            line.push_decimal(u64::from(owner));
        }
        FatalFailure::RegistryOverflow { capacity } => {
            line.push(b"[LOCK:FATAL] registry overflow capacity=");
            line.push_decimal(capacity as u64);
        }
    }
    emit_diag(&mut line);
}

#[inline(never)]
#[cold]
fn report_order(v: OrderViolation<'_>) {
    let mut line = DiagLine::new();
    line.push(b"[LOCK:ORDER] acquiring=");
    line.push(v.acquiring.as_bytes());
    line.push(b"(");
    line.push_decimal(u64::from(v.acquiring_rank));
    line.push(b") held=");
    line.push(v.held.as_bytes());
    line.push(b"(");
    line.push_decimal(u64::from(v.held_rank));
    line.push(b")");
    emit_diag(&mut line);
}

/// Kernel clock/CPU/fatal source for [`crate::sync_diag::DiagSpinLock`].
pub struct KernelLock;

impl LockSource for KernelLock {
    fn now() -> u64 {
        let hz = apic::tsc_hz();
        if hz == 0 {
            return 0;
        }
        apic::rdtsc() / (hz / 1000).max(1)
    }

    fn cpu() -> CpuId {
        let id = smp::this_cpu_id();
        if id > u16::MAX as usize {
            CpuId::MAX
        } else {
            id as CpuId
        }
    }

    fn fatal(failure: FatalFailure<'_>) -> ! {
        report_fatal(failure);
        loop {
            // SAFETY: we are not returning; interrupts off, wait for reset.
            unsafe {
                core::arch::asm!("cli; hlt", options(nomem, nostack));
            }
        }
    }

    fn irq_mask() -> u64 {
        smp::flags_and_cli()
    }

    fn irq_restore(flags: u64) {
        smp::restore_flags(flags);
    }

    fn report_order_violation(v: OrderViolation<'_>) {
        // Non-fatal: the offending critical sections proceed. The marker is
        // the parseable one-line shape the host suite pins, and it is emitted
        // from a lock-failure path exactly like `[LOCK:FATAL]` lines are — the
        // console lock is innermost and owner-re-entrant, so printing here can
        // never re-deadlock on the serial lock (see `docs/lock-context-matrix.md`).
        report_order(v);
    }
}

/// Refuse to give the CPU up while a diag lock is held on this CPU.
///
/// Called from `proc::sched_yield`, `proc::sched_sleep` and
/// `proc::sched_block_on` -- the three surrender points. `IrqDiagSpinLock`
/// enters the same gate as `DiagSpinLock`, so `sched.runq` and
/// `sched.shootdown` are counted here too; the console atomics are not,
/// because they are not a diag lock. None of it is counted in a build with
/// `DIAG` off.
pub fn assert_unlocked_for_sleep(site: &'static str) {
    if !DIAG {
        return;
    }
    let cpu = KernelLock::cpu();
    if let Err(depth) = DiagSpinLock::<u8, KernelLock>::sleep_gate().check_may_sleep(cpu) {
        let mut line = DiagLine::new();
        line.push(b"[LOCK:SLEEP] ");
        line.push(site.as_bytes());
        line.push(b": cpu=");
        line.push_decimal(u64::from(cpu));
        line.push(b" spinlock depth=");
        line.push_decimal(depth as u64);
        emit_diag(&mut line);
        loop {
            unsafe {
                core::arch::asm!("cli; hlt", options(nomem, nostack));
            }
        }
    }
}
