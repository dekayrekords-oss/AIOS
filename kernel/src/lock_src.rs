//! Kernel [`LockSource`] for Gate 5C production diagnostics.
//!
//! `sync_diag.rs` has no `crate::` dependencies so the host suite can compile
//! it. This module is the kernel side of that split: TSC milliseconds, the
//! per-CPU id, IRQ mask/restore for the IRQ-safe lock family, the
//! `[LOCK:ORDER]` reporter, and a fatal path that prints one `[LOCK:FATAL]`
//! line then halts. Consumers: `audit.ring` (Lane B1), `pmm.frames` (Lane B2),
//! `sched.runq` and `sched.shootdown` (Lane C1).

use crate::arch::x86_64::{apic, smp};
use crate::sync_diag::{CpuId, DiagSpinLock, FatalFailure, LockSource, OrderViolation, DIAG};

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
        match failure {
            FatalFailure::Recursive { lock, owner } => {
                crate::kprintln!("[LOCK:FATAL] recursive lock={lock} owner={owner}");
            }
            FatalFailure::Poisoned { lock } => {
                crate::kprintln!("[LOCK:FATAL] poisoned lock={lock}");
            }
            FatalFailure::Timeout { lock, owner } => {
                crate::kprintln!("[LOCK:FATAL] timeout lock={lock} owner={owner}");
            }
            FatalFailure::RegistryOverflow { capacity } => {
                crate::kprintln!("[LOCK:FATAL] registry overflow capacity={capacity}");
            }
        }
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
        crate::kprintln!(
            "[LOCK:ORDER] acquiring={}({}) held={}({})",
            v.acquiring,
            v.acquiring_rank,
            v.held,
            v.held_rank
        );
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
        crate::kprintln!("[LOCK:SLEEP] {site}: cpu={cpu} spinlock depth={depth}");
        loop {
            unsafe {
                core::arch::asm!("cli; hlt", options(nomem, nostack));
            }
        }
    }
}
