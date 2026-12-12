//! Per-CPU scheduler state (Stage 5, multicore).
//!
//! The scheduler used to be one global [`Sched`] (`proc::SCHED`) owned by the
//! BSP's single kernel thread of control. Stage 5 makes it per-CPU: there is
//! one [`Sched`] per logical CPU, indexed by `cpu_id`, and [`current()`]
//! resolves the slot of the CPU that is executing right now.
//!
//! The thread table itself (all `MAX_THREADS` slots, one thread per process in
//! this phase) stays global in `proc`, but each CPU's runqueue, resident
//! thread and accounting live in that CPU's [`Sched`]. Work-stealing ("pull a
//! runnable thread from another CPU's queue when this one is empty") is built
//! in `proc` on top of [`cpu_sched_mut`], not on [`current()`]: the victim's
//! queue is another CPU's slot, so a steal is the cross-CPU form and it needs
//! the scheduler lock.
//!
//! This module deliberately does not depend on GS/FS-base per-CPU access
//! (which the syscall track owns): it asks [`crate::percpu::current`] which CPU
//! it is, exactly like every other consumer of per-CPU state.

use core::cell::UnsafeCell;
use core::sync::atomic::Ordering;

use crate::arch::KernelCtx;
use crate::percpu;
use crate::proc::{Invariant, IDLE_TID, MAX_THREADS};

// ══ The scheduler lock ════════════════════════════════════════════════════
//
// Per-CPU runqueues do not remove the need for a global lock, they change what
// it has to cover. Two CPUs can be looking at the same thread at the same
// instant: one waking it while the other preempts it, or both trying to steal
// it. The thread table is one shared array and a thread's state transition is
// not a single atomic store — it is a state change plus a queue change, and the
// two must be agreed on together.
//
// Interrupts are disabled while the lock is held, which is not an optimisation:
// the timer IRQ calls back into the scheduler, so a CPU that took a timer tick
// inside a critical section would otherwise deadlock against itself.
//
// The lock itself is `crate::sync_diag::IrqDiagSpinLock` (`proc::SCHED_LOCK`,
// class instance `sched.runq`, rank 3). The old owner-tracking `IrqSpinLock`
// was removed with Lane C1: this lock now carries the full diagnostics suite —
// interrupts masked by `lock_src::KernelLock`, ownership, contention,
// hold-time, sleep gate, timeout naming the owner, and the always-on
// lock-order check — like `sched.shootdown`, `ipc.ports` and `pmm.frames`.

/// One CPU's scheduler state.
///
/// `ctx` is the scheduler loop's kernel context on that CPU: written by
/// `jump_user` / `resume_user` on the way into a thread, consumed by
/// `resume_kernel` on the way out. Each CPU that runs a scheduler loop owns
/// its own `ctx`; a CPU that never unparked into a loop simply never uses it.
pub struct Sched {
    /// This CPU's scheduler loop kernel context.
    pub(crate) ctx: KernelCtx,
    /// Thread currently resident on this CPU ([`IDLE_TID`] when none).
    pub(crate) current: u16,
    /// Guard: this CPU's loop is on its stack. Re-entry is a bug, not a race.
    pub(crate) in_loop: bool,
    /// This CPU's deterministic FIFO runqueue (ring buffer, no allocation).
    pub(crate) rq: [u16; MAX_THREADS],
    pub(crate) rq_head: usize,
    pub(crate) rq_len: usize,
    // ── counters (all cumulative since boot) ──
    pub(crate) switches: u64,
    pub(crate) wakeups: u64,
    pub(crate) timeouts: u64,
    /// Involuntary switches: the timer took the CPU from a thread that had
    /// not asked to give it up.
    pub(crate) preemptions: u64,
    /// Timer slices that expired inside the syscall window and were deferred
    /// to the syscall epilogue instead of being switched on the spot.
    pub(crate) deferred_preemptions: u64,
    /// Involuntary switches taken because another CPU had asked for one, even
    /// though this CPU had nothing else runnable.
    ///
    /// These are the switches `terminate` depends on: a remote kill waits for
    /// the target to come off the thread, and a thread that makes no syscall
    /// can only reach a scheduling point through the timer. The count is
    /// reported so a test can assert the cross-CPU path really ran rather than
    /// inferring it from a kill that happened to succeed.
    pub(crate) forced_preemptions: u64,
    /// Involuntary switches taken mid-slice because a strictly higher-class
    /// runnable thread needed this CPU (`M1-2`).
    pub(crate) priority_preemptions: u64,
    /// Preemptions a single step resumed rather than reported.
    pub(crate) preempt_skips: u64,
    /// Number of runnable threads this CPU pulled from another CPU's runqueue
    /// because its own was empty (work-stealing counter, Stage 5).
    pub(crate) stealed: u64,
    /// Number of times a deadline passed with a runnable thread left behind on
    /// another CPU, which the workload treats as a (potential) starvation
    /// event. Starvation is a policy judgement taken by `proc`, recorded here.
    pub(crate) starvation_events: u64,
    /// Cumulative count of times each scheduler invariant's guard fired,
    /// indexed by [`Invariant`] as `u8`.
    pub(crate) invariant_hits: [u64; Invariant::COUNT],
    // ── Gate 5A: multicore execution evidence ────────────────────────────
    /// The `cpu_id` this slot belongs to. Mirrors `percpu` so a report printing
    /// a `Sched` can name its CPU without a second lookup.
    pub(crate) cpu_id: usize,
    /// Times this CPU entered a *user* thread. This is the counter that says
    /// "work really happened here": a CPU that only ever ran idle has it at 0.
    pub(crate) user_entries: u64,
    /// Times this CPU found nothing to run and entered its own idle path.
    pub(crate) idle_entries: u64,
    /// Ticks spent in this CPU's idle path.
    pub(crate) idle_ticks: u64,
    /// Threads that arrived on this CPU's runqueue from another CPU's
    /// (migration in).
    pub(crate) migrations_in: u64,
    /// Threads this CPU's runqueue lost to another CPU (migration out).
    pub(crate) migrations_out: u64,
    /// Threads this CPU made runnable that belong to another CPU's runqueue,
    /// i.e. wakeups that had to travel.
    pub(crate) remote_wakeups: u64,
    /// Reschedule IPIs this CPU sent to other CPUs.
    pub(crate) resched_sent: u64,
    /// Times this CPU ran a thread whose previous run was on a different CPU.
    pub(crate) remote_entries: u64,
}

impl Sched {
    pub(crate) const fn empty() -> Self {
        Sched {
            ctx: KernelCtx {
                rbx: 0,
                rbp: 0,
                rdi: 0,
                rsi: 0,
                r12: 0,
                r13: 0,
                r14: 0,
                r15: 0,
                rsp: 0,
                rip: 0,
            },
            current: IDLE_TID,
            in_loop: false,
            rq: [0; MAX_THREADS],
            rq_head: 0,
            rq_len: 0,
            switches: 0,
            wakeups: 0,
            timeouts: 0,
            preemptions: 0,
            deferred_preemptions: 0,
            forced_preemptions: 0,
            priority_preemptions: 0,
            preempt_skips: 0,
            stealed: 0,
            starvation_events: 0,
            invariant_hits: [0; Invariant::COUNT],
            cpu_id: usize::MAX,
            user_entries: 0,
            idle_entries: 0,
            idle_ticks: 0,
            migrations_in: 0,
            migrations_out: 0,
            remote_wakeups: 0,
            resched_sent: 0,
            remote_entries: 0,
        }
    }
}

struct SchedCell(UnsafeCell<Sched>);
// SAFETY: `SCHEDS` is a `static` array, so `Sync` is what lets any CPU resolve
// any slot. Exclusive access reaches a slot through two doors. A CPU taking its
// own slot via `current` claims nothing from another CPU. A CPU taking a
// different slot goes through `cpu_sched_mut`, which requires the scheduler
// lock, and every cross-CPU mutation in `proc` — a steal, a runqueue push, a
// migration — uses that door. The lock is the entire mechanism; the
// "proc-level atomic protocol" named here originally does not exist anywhere in
// the tree, which `docs/smp-lock-audit.md` row 6 recorded as text to fix once
// Gate 5A merged. Gate 5A merged.
//
// What it does *not* cover: `current` needs no lock, so `proc::irq_preempt`
// writing this CPU's slot from the timer IRQ aliases a lock-holder's `&mut`
// over the same struct — the alias is live at the type level, and §27's field
// census is what bounds it: no field here has a writer on both doors, so the
// aliasing names no lost update. The access it did flag was a read, `runq_len`
// taken without the lock its contract requires; that lock is now held. The
// other unlocked door is `cpu_sched`, which hands out a *shared* reference to
// a slot that is not the caller's; both of its uses (`cpu_exec_stats` and the
// residency scan) are reporting, bounded by the `>= MAX_THREADS` guard.
unsafe impl Sync for SchedCell {}

/// One [`Sched`] per configured CPU slot. `percpu::MAX_CPUS` bounds the array
/// so a malformed apic-id lookup can never index out of range.
static SCHEDS: [SchedCell; percpu::MAX_CPUS] = {
    const INIT: SchedCell = SchedCell(UnsafeCell::new(Sched::empty()));
    [INIT; percpu::MAX_CPUS]
};

/// Mutable reference to the scheduler state of the *executing* CPU.
///
/// This is what `proc::sched()` delegates to, so every existing
/// `sched().field` access automatically becomes per-CPU. The slot is 0, and
/// the behaviour bit-identical to the old single-global scheduler, only while
/// one CPU schedules. `multicore.ap_schedulers_start` raises [`active_cpus`]
/// to the online count and nothing lowers it again, so for the rest of that
/// boot — the tests registered after it, and the shell once `selftest` returns
/// — an AP calling this resolves its own slot. `shell::mcprobe` raises it the
/// same way.
pub(crate) fn current() -> &'static mut Sched {
    let cpu = percpu::current().cpu_id.min(percpu::MAX_CPUS - 1);
    unsafe { &mut *SCHEDS[cpu].0.get() }
}

/// Immutable reference to the scheduler state of the *executing* CPU.
pub(crate) fn current_shared() -> &'static Sched {
    let cpu = percpu::current().cpu_id.min(percpu::MAX_CPUS - 1);
    unsafe { &*SCHEDS[cpu].0.get() }
}

/// Read-only reference to CPU `cpu_id`'s scheduler state (reporting/tests).
pub(crate) fn cpu_sched(cpu_id: usize) -> &'static Sched {
    let cpu = cpu_id.min(percpu::MAX_CPUS - 1);
    unsafe { &*SCHEDS[cpu].0.get() }
}

/// Mutable reference to CPU `cpu_id`'s scheduler state.
///
/// This is the cross-CPU form, and it is the reason the lock exists: it hands
/// out `&mut` to a slot that is not the caller's, so it is only sound while the
/// scheduler lock is held. Every caller in `proc` takes it, mutates and drops
/// it inside one critical section.
///
/// # Safety
///
/// The caller must hold the global scheduler lock.
pub(crate) unsafe fn cpu_sched_mut(cpu_id: usize) -> &'static mut Sched {
    let cpu = cpu_id.min(percpu::MAX_CPUS - 1);
    &mut *SCHEDS[cpu].0.get()
}

/// Mutable reference to the executing CPU's scheduler state, aliasing-free.
///
/// Separate from [`current`] only in name: it exists so a cross-CPU helper that
/// was handed a `cpu_id` and a local helper read the same way at the call site.
pub(crate) fn sched_mut() -> &'static mut Sched {
    current()
}

/// Stamp every slot with its `cpu_id`.
///
/// The array is built by a const initializer, so the identity of a slot is not
/// known until something writes it. Called once from `proc::init`, before any
/// CPU can schedule.
pub(crate) fn init_slots() {
    for (i, slot) in SCHEDS.iter().enumerate() {
        // SAFETY: called once before any CPU schedules; no other holder exists.
        unsafe { (*slot.0.get()).cpu_id = i };
    }
}

/// Number of CPUs the scheduler may place work on.
///
/// Gate 5A keeps this at 1 until the multicore battery turns SMP scheduling on,
/// which is what lets the existing single-stepped tests keep their meaning: with
/// one scheduler CPU, "run one thread to its next scheduling point" is still a
/// statement about the whole machine rather than about one of N CPUs.
pub(crate) fn active_cpus() -> usize {
    ACTIVE_CPUS.load(Ordering::SeqCst).max(1)
}

/// Turn multicore scheduling on. Returns the number of CPUs that joined.
///
/// Called once, by the Gate 5A battery, after every earlier test has run. It
/// only *permits* the extra CPUs to schedule; the CPUs themselves are released
/// from their park loops by `smp::start_scheduler_on_all_cpus`.
pub(crate) fn set_active_cpus(n: usize) {
    ACTIVE_CPUS.store(n.clamp(1, percpu::MAX_CPUS), Ordering::SeqCst);
}

/// CPUs the scheduler is allowed to place threads on. See [`active_cpus`].
static ACTIVE_CPUS: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(1);

/// Snapshot of one CPU's Gate 5A execution counters.
///
/// Reporting only; nothing in the scheduler reads these back.
#[derive(Clone, Copy)]
pub struct CpuExecStats {
    /// This CPU's `cpu_id`.
    pub cpu_id: usize,
    /// Times this CPU entered a user thread.
    pub user_entries: u64,
    /// Times this CPU ran idle.
    pub idle_entries: u64,
    /// Ticks spent idle.
    pub idle_ticks: u64,
    /// Threads that migrated onto this CPU.
    pub migrations_in: u64,
    /// Threads that migrated off this CPU.
    pub migrations_out: u64,
    /// Context switches performed here.
    pub switches: u64,
    /// Involuntary switches (timer preemption) performed here.
    pub preemptions: u64,
    /// Threads stolen from another CPU's runqueue.
    pub steals: u64,
    /// Threads this CPU made runnable on another CPU.
    pub remote_wakeups: u64,
    /// Reschedule IPIs this CPU sent.
    pub resched_sent: u64,
    /// Entries of threads whose previous run was elsewhere.
    pub remote_entries: u64,
    /// Whether this CPU is currently running its own scheduler loop.
    pub scheduling: bool,
    /// Whether this CPU is online at all.
    pub online: bool,
    /// Reschedule requests this CPU has consumed.
    pub resched_taken: u64,
    /// IPIs this CPU has received.
    pub ipis_received: u64,
    /// Involuntary switches taken because another CPU asked for one even though
    /// this CPU had nothing else runnable.
    ///
    /// The cross-CPU evidence for remote termination: a non-zero value here
    /// after a remote kill means the target CPU really was asked off the thread
    /// and really did come off it.
    pub forced_preemptions: u64,
    /// Involuntary mid-slice switches triggered by a higher [`SchedClass`].
    pub priority_preemptions: u64,
}

/// One CPU's Gate 5A counters, for the boot report and the test battery.
pub fn cpu_exec_stats(cpu_id: usize) -> CpuExecStats {
    let s = cpu_sched(cpu_id);
    let cl = percpu::cpu_slot(cpu_id);
    CpuExecStats {
        cpu_id,
        user_entries: s.user_entries,
        idle_entries: s.idle_entries,
        idle_ticks: s.idle_ticks,
        migrations_in: s.migrations_in,
        migrations_out: s.migrations_out,
        switches: s.switches,
        preemptions: s.preemptions,
        steals: s.stealed,
        remote_wakeups: s.remote_wakeups,
        resched_sent: s.resched_sent,
        remote_entries: s.remote_entries,
        scheduling: cl.is_scheduling(),
        online: cl.is_online(),
        resched_taken: cl.reschedules_taken(),
        ipis_received: crate::arch::x86_64::smp::ipi_stats(cpu_id).received,
        forced_preemptions: s.forced_preemptions,
        priority_preemptions: s.priority_preemptions,
    }
}

/// Global `SCHED_LOCK` (`sched.runq`) acquisition/contention diagnostics.
pub fn sched_lock_stats() -> crate::sync_diag::LockStats {
    crate::proc::sched_lock_stats()
}
