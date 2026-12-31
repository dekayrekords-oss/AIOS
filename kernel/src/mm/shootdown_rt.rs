//! Kernel binding for the host-proven TLB-shootdown model (Gate 5B, slice 2).
//!
//! [`crate::mm::shootdown`] is the *decision* half of the protocol — who must
//! be IPI'd, when an unmap may return, when an address space may be destroyed.
//! It is deliberately free of `crate::` dependencies so the xtask host suite
//! can compile and test the same state machine the kernel runs. This module is
//! the other half: the single place that knows about CPUs, spinlocks, IPIs and
//! page tables, and that drives the model on the kernel's behalf.
//!
//! # What `SpaceId` means here
//!
//! An address-space slot is a **pid**. One process owns one address space
//! today, so the model's fixed 64 slots cover `MAX_PROCS` with room to spare,
//! and a pid is already generation-tagged (`p.generation` bumps on every
//! recycle), so a stale id cannot name a re-used slot.
//!
//! # The clock
//!
//! The model measures elapsed time in abstract ticks, and its timeout is the
//! thing that turns "a CPU never answered" into a reportable event instead of
//! a hang. It is driven from the TSC in **milliseconds**: every entry into the
//! lock advances the model's clock to the current millisecond count. Before
//! the LAPIC timer is calibrated `tsc_hz()` is 0, the clock stays at 0 and no
//! operation can time out — which is sound, because at that point in boot
//! there is one CPU and every operation takes the `immediate` path anyway.
//!
//! # Locking, and the one rule that matters
//!
//! The model is `&mut self`-based, so it lives behind an IRQ-masking spinlock.
//! The rule is: **never wait for a remote CPU while holding that lock.** A
//! target discharges its obligation by taking the lock inside its IPI handler,
//! so an initiator that waited under it would deadlock against the very
//! acknowledgement it is waiting for. Every operation is therefore three
//! phases:
//!
//! 1. **begin** — under the lock: publish the operation, learn the targets.
//! 2. **send** — *outside* the lock: flush locally, IPI the targets, and let
//!    the IPI transport bound the wait.
//! 3. **complete** — under the lock again: ask whether every target flushed.
//!
//! Phase 2 is the only one that can take time, and it holds nothing a handler
//! needs.
//!
//! # What is deliberately not handled
//!
//! PCID/ASID-tagged TLB entries. Nothing in this kernel sets `flags::GLOBAL`
//! and PCID is not enabled, so a CR3 load drops every translation a CPU could
//! hold for the space it is leaving — which is exactly the assumption the
//! model's `enter`/`leave` rules rest on. Turning either on invalidates that
//! assumption and this module would need a real flush on the enter path.

use crate::arch::x86_64::{apic, smp};
use crate::lock_src::KernelLock;
use crate::mm::shootdown::{
    AckResult, Completion, Cpu, CpuList, CpuMask, EnterReceipt, Gen, Op, Shootdown, ShootdownError,
    SpaceId, Ticket, VaRange, MAX_CPUS,
};
use crate::percpu;
use crate::sync_diag::IrqDiagSpinLock;
use core::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, AtomicU64, AtomicU8, Ordering};

// ── State ──────────────────────────────────────────────────────────────────

/// The deadline the model applies to a shootdown, in its own tick unit — which
/// [`with_sd`] defines as milliseconds. Kept equal to the IPI transport's
/// deadline so the two agree about when a target is a straggler.
const TIMEOUT_TICKS: u64 = smp::TLB_SHOOTDOWN_TIMEOUT_MS;

/// `SpaceId` meaning "the global (kernel) mapping, not one space".
///
/// Published to the IPI handler alongside the generation so a target knows
/// whether to call `ack` or `ack_global`. No real pid can collide with it:
/// [`SpaceId`] is a `u16` and pids are bounded by `MAX_PROCS`.
///
/// It is a **real** space id, not a sentinel, and the transport must treat it
/// as one. The handler used to read `u16::MAX` as "this caller has no model"
/// and skip the ack, which made every global shootdown uncompletable:
/// `begin_global`'s generation never drained, every later global shootdown
/// answered `Busy`, and `unmap_cr3` released frames on the strength of a
/// shootdown that had silently failed. See [`smp::tlb_shootdown_targets`].
pub const GLOBAL_SPACE: SpaceId = u16::MAX;

/// Fault-injection: make [`destroy_gate`] report `Resident` for `pid` even
/// when the real active mask is empty.
///
/// `proc::drain_space` is otherwise unreachable. `wait_not_resident` has
/// already established `run_cpu == NO_CPU` by the time the reaper asks, so
/// the mask is empty and the first `destroy_gate` returns `Free`. This hook
/// is the only way to take the wait / refuse branches on purpose. `pid == 0`
/// disables it. Each matching call consumes one hit; at zero the hook
/// disarms. Nothing sets this on a normal boot.
static INJECT_DESTROY_PID: AtomicU16 = AtomicU16::new(0);
static INJECT_DESTROY_HITS: AtomicU32 = AtomicU32::new(0);

/// Arm the delayed-destruction fault injection for `pid`.
///
/// The next `hits` calls to [`destroy_gate`] for this pid return
/// `DestroyGate::Resident` regardless of the real mask. `hits == 1` is the
/// wait-then-succeed path (`drain_space` logs `waiting on` once, then
/// proceeds). A large `hits` keeps the gate closed through the reaper's
/// deadline so `drain_space` returns false and the reap is `REFUSED`.
pub fn inject_destroy_resident(pid: SpaceId, hits: u32) {
    INJECT_DESTROY_PID.store(pid, Ordering::SeqCst);
    INJECT_DESTROY_HITS.store(hits, Ordering::SeqCst);
}

/// Disarm [`inject_destroy_resident`]. Safe to call when nothing is armed.
pub fn clear_destroy_inject() {
    INJECT_DESTROY_PID.store(0, Ordering::SeqCst);
    INJECT_DESTROY_HITS.store(0, Ordering::SeqCst);
}

/// Fault-injection: make one target skip [`ack_from_handler`] for `gen`.
///
/// The IPI still flushes and still acknowledges the transport, so
/// [`drive`] does not hang — the wait is the existing [`TIMEOUT_TICKS`]
/// bound, then `try_complete` sees the missing CPU and returns
/// [`Outcome::Incomplete`]. `cpu` is a real CPU index; `hits == 0` after
/// [`clear_missing_ack`] (or after the matching ack is consumed). Nothing
/// sets this on a normal boot.
static INJECT_SKIP_ACK_CPU: AtomicU8 = AtomicU8::new(0);
static INJECT_SKIP_ACK_GEN: AtomicU64 = AtomicU64::new(0);
static INJECT_SKIP_ACK_HITS: AtomicU32 = AtomicU32::new(0);

/// Arm a one-shot skip of `cpu`'s model ack for generation `gen`.
pub fn inject_missing_ack(cpu: Cpu, gen: Gen) {
    INJECT_SKIP_ACK_CPU.store(cpu, Ordering::SeqCst);
    INJECT_SKIP_ACK_GEN.store(gen, Ordering::SeqCst);
    INJECT_SKIP_ACK_HITS.store(1, Ordering::SeqCst);
}

/// Disarm [`inject_missing_ack`]. Safe to call when nothing is armed.
pub fn clear_missing_ack() {
    INJECT_SKIP_ACK_HITS.store(0, Ordering::SeqCst);
    INJECT_SKIP_ACK_GEN.store(0, Ordering::SeqCst);
}

/// Consume one injected skip if this `(cpu, gen)` matches. Returns true
/// when the handler must not record the ack.
fn take_missing_ack(cpu: Cpu, gen: Gen) -> bool {
    if INJECT_SKIP_ACK_HITS.load(Ordering::SeqCst) == 0 {
        return false;
    }
    if INJECT_SKIP_ACK_CPU.load(Ordering::SeqCst) != cpu {
        return false;
    }
    if INJECT_SKIP_ACK_GEN.load(Ordering::SeqCst) != gen {
        return false;
    }
    loop {
        let hits = INJECT_SKIP_ACK_HITS.load(Ordering::SeqCst);
        if hits == 0 {
            return false;
        }
        if INJECT_SKIP_ACK_HITS
            .compare_exchange(hits, hits - 1, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            return true;
        }
    }
}

/// Consume one injected hit for `pid`. Returns true when this call should
/// lie about residency.
fn take_destroy_inject(pid: SpaceId) -> bool {
    if pid == 0 {
        return false;
    }
    if INJECT_DESTROY_PID.load(Ordering::SeqCst) != pid {
        return false;
    }
    loop {
        let hits = INJECT_DESTROY_HITS.load(Ordering::SeqCst);
        if hits == 0 {
            INJECT_DESTROY_PID.store(0, Ordering::SeqCst);
            return false;
        }
        if INJECT_DESTROY_HITS
            .compare_exchange(hits, hits - 1, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            if hits == 1 {
                INJECT_DESTROY_PID.store(0, Ordering::SeqCst);
            }
            return true;
        }
    }
}

/// Lane C1: the shootdown model is the `sched.shootdown` instance (rank 3) of
/// the fully instrumented IRQ-safe lock. It gets the same diagnostics — IRQ
/// masking, ownership, contention, hold-time, sleep gate, timeout naming the
/// owner, and the always-on lock-order check — as `sched.runq` / `ipc.ports` /
/// `pmm.frames`, instead of the bare `IrqSpinLock` it used to be.
static SD: IrqDiagSpinLock<Shootdown, KernelLock> =
    IrqDiagSpinLock::new_named("sched.shootdown", Shootdown::new(TIMEOUT_TICKS));

/// Run `f` against the model, with the lock held and the clock advanced.
///
/// Interrupts are off for the duration (the guard masks them), which is what
/// makes it safe to call from an IPI handler: the handler can never find the
/// lock held by its own interrupted code on this CPU.
fn with_sd<R>(f: impl FnOnce(&mut Shootdown) -> R) -> R {
    let mut sd = SD.lock();
    let now = now_ticks();
    let cur = sd.tick();
    if now > cur {
        sd.advance_ticks(now - cur);
    }
    f(&mut sd)
}

/// Milliseconds since boot, from the TSC. 0 when the TSC is not calibrated.
fn now_ticks() -> u64 {
    let hz = apic::tsc_hz();
    if hz == 0 {
        return 0;
    }
    apic::rdtsc() / (hz / 1000).max(1)
}

/// This CPU's model index, or `None` when it cannot resolve its own id.
///
/// `smp::this_cpu_id` answers `usize::MAX` for a CPU whose per-CPU lookup is
/// misrouted. Shootdowns from such a CPU cannot be tracked — a target has no
/// way to name it back — so calls from it are refused rather than recorded
/// under a wrong index.
fn this_cpu() -> Option<Cpu> {
    let id = smp::this_cpu_id();
    if id >= MAX_CPUS {
        None
    } else {
        Some(id as Cpu)
    }
}

// ── Outcomes ───────────────────────────────────────────────────────────────

/// What a shootdown concluded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Every target flushed and acknowledged. The mapping change is globally
    /// visible and any frame it freed may be reused.
    Complete(Gen),
    /// Nothing was sent because no other CPU was resident. The generation is
    /// still recorded as complete, so frame reuse is allowed immediately —
    /// the single-CPU fast path.
    NoTargets(Gen),
    /// Another mapping change on this space is still in flight. Only one may
    /// be in flight at a time, because a single `TLB_REQ` slot carries the
    /// range and every target is asked to do the same thing.
    Busy(Gen),
    /// At least one target did not flush before the deadline. **Frames freed
    /// by this change must not be reused and the caller must not report
    /// success.** `missing` names the CPUs.
    Incomplete {
        gen: Gen,
        missing: CpuList,
        /// Milliseconds the initiator waited before giving up.
        elapsed: u64,
    },
    /// No slot: an unregistered pid, an unresolvable CPU, or pid 0.
    NoSpace,
}

impl Outcome {
    /// True when the caller may proceed (reuse frames, report success).
    pub fn is_complete(self) -> bool {
        matches!(self, Outcome::Complete(_) | Outcome::NoTargets(_))
    }
}

/// Whether a destruction may go ahead, and why not when it may not.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DestroyGate {
    /// Every user is gone and no shootdown is outstanding.
    Free,
    /// CPUs are still resident in the space.
    Resident(CpuList),
    /// A shootdown on this space has not been acknowledged.
    ///
    /// Unreachable in a correct model — see [`destroy_gate`] — and retained
    /// as a consistency check. If it is ever returned, the wait set has
    /// escaped the active mask and the state machine is broken: report it
    /// loudly rather than spinning on residency that will never drain.
    Pending(Gen),
    /// The pid has no slot (never registered, or pid 0).
    NoSpace,
}

// ── Topology and lifecycle ─────────────────────────────────────────────────

/// Bring the model's online set up to date with `percpu`.
///
/// Called at the top of every operation rather than from SMP bring-up, so the
/// model can never be asked about a CPU that is still coming up — and so a
/// shootdown issued during bring-up targets exactly the CPUs that exist at that
/// moment, not the ones that will exist. `set_online` is idempotent and the
/// set is 16 bits wide, so this is a handful of atomic loads on a path that
/// runs once per unmap, not once per instruction.
fn sync_online() {
    with_sd(|sd| {
        for cpu in 0..percpu::MAX_CPUS {
            if smp::cpu_online(cpu) {
                // Register 1.8's verdict at this site: correctly ignored.
                // `set_online`'s only failure is `CpuOutOfRange`, raised at the
                // model's own `MAX_CPUS` (64), and this loop cannot produce a
                // cpu that wide -- it is bounded by `percpu::MAX_CPUS`, which is
                // 16. On success it sets one bit of the model's online mask, and
                // a caller has nothing to act on either way: `shootdown` and
                // `shootdown_global` re-sync before every issue.
                let _ = sd.set_online(cpu as Cpu);
            }
        }
    });
}

/// Reserve the shootdown slot for `pid`. Called when the pid is allocated.
///
/// A pid that outlives its registration (an error path between allocation and
/// spawn) leaves the slot registered; [`destroy_space`] at reap is what
/// releases it, and it tolerates being called for an unregistered pid.
pub fn register_space(pid: SpaceId) -> bool {
    with_sd(|sd| sd.register_space(pid)).is_ok()
}

/// Mark `pid`'s space retired: no further `enter` is accepted.
///
/// Called at the top of reap, before anything is freed. The point is to close
/// the window where a CPU that was about to be dispatched into a dying process
/// re-populates the active mask after the reaper has already looked at it.
pub fn retire_space(pid: SpaceId) {
    let _ = with_sd(|sd| sd.retire(pid));
}

/// Ask whether `pid`'s page tables may be freed.
///
/// This is the delayed-destruction gate: the CR3 value and every page-table
/// page have to stay alive until no CPU is resident *and* no shootdown on the
/// space is outstanding. Only a [`DestroyGate::Free`] answer is the
/// precondition for `AddressSpace::destroy`.
///
/// Residency is checked first because it is the *actionable* cause: the wait
/// set of any outstanding generation is always a subset of the active mask
/// (`leave` drops the leaver from the wait set — its CR3 switch flushed it —
/// and clears the op when the last target goes; `set_offline` is refused for
/// a CPU that owes an ack). So while a generation is outstanding at least one
/// CPU is still resident, and that CPU leaving is always progress. Checking
/// pending-ness first would report `Pending` and stop the reaper from waiting
/// on the very departure that discharges the generation.
///
/// `DestroyGate::Pending` is therefore only reachable if that invariant is
/// violated, which is why it exists as a diagnostic rather than a case the
/// caller plans for. The host test
/// `an_outstanding_generation_always_has_a_resident_cpu_to_wait_for` pins it.
pub fn destroy_gate(pid: SpaceId) -> DestroyGate {
    if take_destroy_inject(pid) {
        // CPU 0 is a diagnostic name only. The real mask is empty — that is
        // the whole point of the injection — and drain_space only cares that
        // the answer is not Free/NoSpace.
        return DestroyGate::Resident(CpuList::from_mask(1));
    }
    with_sd(|sd| {
        let active = match sd.active_mask(pid) {
            Ok(m) => m,
            Err(_) => return DestroyGate::NoSpace,
        };
        if active != 0 {
            return DestroyGate::Resident(CpuList::from_mask(active));
        }
        match sd.pending(pid) {
            Ok(Some((gen, _, _))) => DestroyGate::Pending(gen),
            _ => DestroyGate::Free,
        }
    })
}

/// Release `pid`'s slot. Returns false when the gate refused, in which case
/// the caller must keep the page tables alive and retry.
pub fn destroy_space(pid: SpaceId) -> bool {
    let ok = with_sd(|sd| sd.destroy(pid)).is_ok();
    if ok {
        STATS.destroyed.fetch_add(1, Ordering::Relaxed);
        with_recs(|| clear_reclaim_recs(pid));
    }
    ok
}

/// Record this CPU entering `pid`'s address space.
///
/// Called in the scheduler immediately before the CR3 load. Returns true when
/// a shootdown was in flight at that moment, which — given that no mapping in
/// this kernel is `GLOBAL` and PCID is off — the CR3 load itself satisfies.
pub fn enter_space(pid: SpaceId) -> bool {
    if pid == 0 {
        return false;
    }
    let Some(me) = this_cpu() else {
        return false;
    };
    match with_sd(|sd| sd.enter(pid, me)) {
        Ok(EnterReceipt::FlushPending { .. }) => {
            STATS.enter_flush_pending.fetch_add(1, Ordering::Relaxed);
            true
        }
        _ => false,
    }
}

/// Record this CPU leaving `pid`'s address space.
///
/// Called the moment the thread is off the CPU and the kernel CR3 is back —
/// which is the top of `finish_thread`, before it takes the scheduler lock.
/// Leaving discharges the CPU's acknowledgement obligation, because the CR3
/// switch dropped everything it held: this is what lets "migrate a thread,
/// then destroy its process" complete without waiting on a CPU that is gone.
pub fn leave_space(pid: SpaceId) {
    if pid == 0 {
        return;
    }
    let Some(me) = this_cpu() else {
        return;
    };
    // Register 1.30: the `Ok` arm is not information this path needs -- the CR3
    // switch has already flushed, and a departure that completes an operation
    // is counted by the model's own bookkeeping -- so only the refusal is
    // reported. `with_sd` has released the model lock by the time this prints.
    if let Err(e) = with_sd(|sd| sd.leave(pid, me)) {
        note_leave_refused(e);
    }
}

/// Diagnostic dump for the runtime test: `(registered, active_mask, online)`.
///
/// `NoSpace` from [`shootdown`] has three possible causes and they are
/// indistinguishable from the outside — the slot was never registered, this
/// CPU could not resolve its own id, or the model thinks nobody is online.
/// This names which.
pub fn debug_state(pid: SpaceId) -> (bool, CpuMask, CpuMask) {
    with_sd(|sd| {
        let registered = sd.active_mask(pid).is_ok();
        (registered, sd.active_mask(pid).unwrap_or(0), sd.online())
    })
}

// ── Issuing a shootdown ────────────────────────────────────────────────────

/// Drop cached translations for `range` in `pid`'s address space, everywhere.
///
/// The page-table change must already have been made; this only removes the
/// cached translations it left behind. Returns [`Outcome::Complete`] only once
/// every CPU that could hold a stale entry for that range has flushed.
///
/// Must not be called holding the scheduler lock or the frame allocator: a
/// target cannot run its handler until its interrupt lands, and its interrupt
/// cannot be taken while this CPU spins on a lock the handler needs.
pub fn shootdown(pid: SpaceId, op: Op, range: VaRange) -> Outcome {
    if pid == 0 {
        return Outcome::NoSpace;
    }
    let Some(me) = this_cpu() else {
        return Outcome::NoSpace;
    };
    sync_online();
    let ticket = match with_sd(|sd| sd.begin(pid, op, range, me)) {
        Ok(t) => t,
        Err(ShootdownError::OpInFlight { gen, .. }) => return Outcome::Busy(gen),
        Err(_) => return Outcome::NoSpace,
    };
    drive(ticket, pid, op, range)
}

/// Drop cached translations for `range` in *every* address space.
///
/// For mapping changes to the kernel's own view — the identity map, the shared
/// kernel mirror every address space carries, or a shared region mapped into
/// more than one space. Every online CPU is a target regardless of what it
/// happens to be running.
///
/// The model allows one global flush in flight. A second caller used to get
/// [`Outcome::Busy`] at once, even when the flush in its way belonged to
/// another CPU and would finish within microseconds. Callers treat every
/// non-complete outcome as a failed shootdown, so two processes unmapping
/// shared memory on two CPUs at the same moment made one of them keep its
/// frames and report "tlb shootdown incomplete" to user space. The bus
/// registry tests saw that as refused registrations and leaked handles.
/// Now the caller waits while the flush in its way is still inside its own
/// deadline, and answers `Busy` only when that flush has timed out (a real
/// straggler) or the wait itself passes [`BUSY_WAIT_TICKS`].
pub fn shootdown_global(op: Op, range: VaRange) -> Outcome {
    let mut deadline: Option<u64> = None;
    loop {
        let Some(me) = this_cpu() else {
            return Outcome::NoSpace;
        };
        sync_online();
        match with_sd(|sd| sd.begin_global(me)) {
            Ok(ticket) => return drive(ticket, GLOBAL_SPACE, op, range),
            Err(ShootdownError::GlobalFlushInFlight { gen }) => {
                if !wait_global_flush(gen, &mut deadline) {
                    GLOBAL_BUSY_REFUSED.fetch_add(1, Ordering::Relaxed);
                    return Outcome::Busy(gen);
                }
                GLOBAL_BUSY_WAITS.fetch_add(1, Ordering::Relaxed);
            }
            Err(_) => return Outcome::NoSpace,
        }
    }
}

/// Upper bound on the total time one [`shootdown_global`] call waits for
/// other CPUs' global flushes: twice the per-flush deadline. Each flush it
/// waits on is itself bounded by [`TIMEOUT_TICKS`]; this only caps a chain of
/// back-to-back successors.
const BUSY_WAIT_TICKS: u64 = 2 * TIMEOUT_TICKS;

/// Global flushes that found another one in flight and waited it out.
static GLOBAL_BUSY_WAITS: AtomicU64 = AtomicU64::new(0);
/// Global flushes that still answered `Busy` after waiting (or could not wait).
static GLOBAL_BUSY_REFUSED: AtomicU64 = AtomicU64::new(0);

/// `(waited, refused)` counts for the `Busy` path of [`shootdown_global`].
pub fn global_busy_stats() -> (u64, u64) {
    (
        GLOBAL_BUSY_WAITS.load(Ordering::Relaxed),
        GLOBAL_BUSY_REFUSED.load(Ordering::Relaxed),
    )
}

/// Wait for global flush `blocking` to stop being in flight.
///
/// True when it completed, or a different generation is now in flight (the
/// previous one finished: progress), so the caller should try `begin_global`
/// again. False when waiting is unsafe or pointless:
/// - interrupts are off on this CPU, so it cannot take the IPI the in-flight
///   initiator may be waiting on; waiting would only run that flush to its
///   deadline;
/// - the TSC is not calibrated, so no deadline can be measured;
/// - the blocking flush has passed its own deadline (a CPU never acked);
/// - this call has waited [`BUSY_WAIT_TICKS`] in total.
fn wait_global_flush(blocking: Gen, deadline: &mut Option<u64>) -> bool {
    if !smp::interrupts_enabled() || apic::tsc_hz() == 0 {
        return false;
    }
    let until = *deadline.get_or_insert_with(|| now_ticks().saturating_add(BUSY_WAIT_TICKS));
    loop {
        match with_sd(|sd| sd.try_complete_global(blocking)) {
            Completion::Complete(_) => return true,
            Completion::Pending { .. } => {}
            Completion::TimedOut(_) => return false,
        }
        if now_ticks() >= until {
            return false;
        }
        for _ in 0..256 {
            core::hint::spin_loop();
        }
    }
}

/// Phases 2 and 3: flush, send, then ask whether everyone flushed.
fn drive(ticket: Ticket, space: SpaceId, op: Op, range: VaRange) -> Outcome {
    STATS.issued.fetch_add(1, Ordering::Relaxed);

    if ticket.immediate {
        STATS.no_targets.fetch_add(1, Ordering::Relaxed);
        STATS.completed.fetch_add(1, Ordering::Relaxed);
        return Outcome::NoTargets(ticket.gen);
    }

    // The model left the initiator out of the target set on the strength of
    // this flush happening before the IPIs go out. It is not an optimisation:
    // the initiator's own answer has to be honest before it starts waiting on
    // anyone else's.
    flush_local(op, range);

    // Phase 2. Bounded by the transport's own deadline, and holding nothing a
    // handler needs — the handler takes the *model* lock, which is free here.
    let started = now_ticks();
    let _unacked = smp::tlb_shootdown_targets(
        mask_of(&ticket.targets),
        range.start,
        range.end(),
        tlb_op(op),
        space,
        ticket.gen,
        TIMEOUT_TICKS,
    );

    // Phase 3. `Pending` after a bounded await is not "still going", it is
    // "that CPU never flushed" — the transport gave it the whole deadline.
    let completion = if space == GLOBAL_SPACE {
        Ok(with_sd(|sd| sd.try_complete_global(ticket.gen)))
    } else {
        with_sd(|sd| sd.try_complete(space))
    };
    let outcome = match completion {
        Ok(Completion::Complete(g)) => Outcome::Complete(g),
        Ok(Completion::TimedOut(d)) => {
            STATS.timed_out.fetch_add(1, Ordering::Relaxed);
            Outcome::Incomplete {
                gen: d.gen,
                missing: d.missing,
                elapsed: d.elapsed_ticks,
            }
        }
        Ok(Completion::Pending { gen, missing, .. }) => {
            STATS.timed_out.fetch_add(1, Ordering::Relaxed);
            Outcome::Incomplete {
                gen,
                missing,
                elapsed: now_ticks().saturating_sub(started),
            }
        }
        Err(_) => Outcome::NoSpace,
    };
    if outcome.is_complete() {
        STATS.completed.fetch_add(1, Ordering::Relaxed);
    } else {
        STATS.incomplete.fetch_add(1, Ordering::Relaxed);
    }
    outcome
}

/// Called by the IPI handler on a target, after it has flushed and before it
/// acknowledges the interrupt.
///
/// The handler knows the operation only by what the initiator published, which
/// is why the space and generation ride along with the range: an
/// acknowledgement has to name a specific generation, or a late interrupt from
/// an older operation could complete a newer one.
pub fn ack_from_handler(space: SpaceId, cpu: Cpu, gen: Gen) {
    if take_missing_ack(cpu, gen) {
        return;
    }
    let outcome = with_sd(|sd| {
        if space == GLOBAL_SPACE {
            sd.ack_global(cpu, gen)
        } else {
            sd.ack(space, cpu, gen)
        }
    });
    // Register 1.30: three of the four verdicts this returns mean "nothing was
    // recorded", and the discard dropped all four. Counted, never printed --
    // `ack_from_handler` runs on the IPI vector, where taking the console lock
    // would let an interrupted `kprintln!` deadlock the CPU the shootdown is
    // waiting for. `Stale` is separated from `Unexpected` because the
    // missing-ack injection is supposed to produce the first and must never
    // produce the second, and the battery asserts exactly that split.
    match outcome {
        Ok(AckResult::Recorded) => {}
        Ok(AckResult::Stale) => {
            STATS.ack_stale.fetch_add(1, Ordering::Relaxed);
        }
        Ok(AckResult::Unexpected) | Err(_) => {
            STATS.ack_unrecorded.fetch_add(1, Ordering::Relaxed);
        }
    }
}

// ── Translation between the model and the transport ────────────────────────

fn flush_local(op: Op, range: VaRange) {
    // SAFETY: `invlpg` and the CR3 reload touch no memory the compiler tracks,
    // and neither can invalidate the identity mapping the kernel runs from.
    unsafe {
        match op {
            Op::FullFlush => crate::mm::vmm::flush_tlb(),
            _ => {
                // Past a handful of pages a CR3 reload is cheaper than the
                // `invlpg` stream, and it is the safe fallback for an absurd
                // range too.
                if range.pages > smp::TLB_RANGE_PAGE_LIMIT {
                    crate::mm::vmm::flush_tlb();
                    return;
                }
                let mut v = range.start;
                let end = range.end();
                while v < end {
                    crate::mm::vmm::invlpg(v);
                    v += crate::mm::vmm::PAGE_SIZE;
                }
            }
        }
    }
}

fn tlb_op(op: Op) -> smp::TlbOp {
    match op {
        Op::FullFlush => smp::TlbOp::All,
        _ => smp::TlbOp::Range,
    }
}

fn mask_of(list: &CpuList) -> u32 {
    let mut mask = 0u32;
    for &cpu in list.as_slice() {
        if (cpu as usize) < percpu::MAX_CPUS {
            mask |= 1u32 << cpu;
        }
    }
    mask
}

// ── Counters ───────────────────────────────────────────────────────────────

/// Counters for the boot report and the multicore battery.
///
/// Lock-free on purpose: they are bumped from inside the model lock, from the
/// IPI handler and from plain kernel context, and a counter is not worth
/// widening any of those critical sections for.
#[derive(Default)]
struct Stats {
    /// Shootdowns issued through this module.
    issued: AtomicU64,
    /// Operations that finished with at least one silent target.
    incomplete: AtomicU64,
    /// Operations that took the no-targets fast path.
    no_targets: AtomicU64,
    /// Reaps that had to wait for the active mask to drain.
    destroy_waits: AtomicU64,
    /// Reaps that gave up with CPUs still resident.
    destroy_refused: AtomicU64,
    /// Entries into a space while a shootdown was in flight on it.
    enter_flush_pending: AtomicU64,
    /// Successful [`destroy_space`] calls (slot released).
    destroyed: AtomicU64,
    /// Production unmap that kept frames because shootdown did not complete
    /// or `can_reuse` refused.
    reclaim_retained: AtomicU64,
    /// Register 1.30: attempts to mark a retained run busy in the reclaim
    /// record table that found no record to mark. Seven sites used to discard
    /// that bool, and a missing state-1 record is what lets a later pass take
    /// the same run again -- so this counts a hazard, not a detail.
    record_retain_missed: AtomicU64,
    /// `leave` calls the model refused. [`leave_space`] discarded the `Result`,
    /// and the `Err` it dropped is the only sign that a CPU stopped being
    /// tracked against a space nobody expected to be gone.
    leave_refused: AtomicU64,
    /// Acknowledgements the model did not record for a generation it says is
    /// current: a double ack, a CPU that entered after the operation began, or
    /// an ack for a slot that is gone.
    ack_unrecorded: AtomicU64,
    /// Acknowledgements for a generation no longer in flight. Expected after
    /// [`inject_missing_ack`], which is why a battery reports this one rather
    /// than asserting it zero.
    ack_stale: AtomicU64,
    /// Operations that returned Complete or NoTargets.
    completed: AtomicU64,
    /// Operations whose wait hit the bounded deadline.
    timed_out: AtomicU64,
    /// Page-table frames a teardown could not give back, per level of the
    /// hierarchy. `destroy_refused` above counts *reaps* that gave up while CPUs
    /// were still resident; these count frames, and a space can be destroyed and
    /// still lose one. Register 1.29: before `free_frame` returned its `Err`
    /// these had no source to count.
    table_refused_pml4: AtomicU64,
    table_refused_pdpt: AtomicU64,
    table_refused_pd: AtomicU64,
    table_refused_pt: AtomicU64,
}

static STATS: Stats = Stats {
    issued: AtomicU64::new(0),
    incomplete: AtomicU64::new(0),
    no_targets: AtomicU64::new(0),
    destroy_waits: AtomicU64::new(0),
    destroy_refused: AtomicU64::new(0),
    enter_flush_pending: AtomicU64::new(0),
    destroyed: AtomicU64::new(0),
    reclaim_retained: AtomicU64::new(0),
    record_retain_missed: AtomicU64::new(0),
    leave_refused: AtomicU64::new(0),
    ack_unrecorded: AtomicU64::new(0),
    ack_stale: AtomicU64::new(0),
    completed: AtomicU64::new(0),
    timed_out: AtomicU64::new(0),
    table_refused_pml4: AtomicU64::new(0),
    table_refused_pdpt: AtomicU64::new(0),
    table_refused_pd: AtomicU64::new(0),
    table_refused_pt: AtomicU64::new(0),
};

/// Snapshot of the counters.
#[derive(Clone, Copy)]
pub struct StatsSnapshot {
    pub issued: u64,
    pub incomplete: u64,
    pub no_targets: u64,
    pub destroy_waits: u64,
    pub destroy_refused: u64,
    pub enter_flush_pending: u64,
    pub destroyed: u64,
    pub reclaim_retained: u64,
    pub record_retain_missed: u64,
    pub leave_refused: u64,
    pub ack_unrecorded: u64,
    pub ack_stale: u64,
    pub completed: u64,
    pub timed_out: u64,
    pub table_refused_pml4: u64,
    pub table_refused_pdpt: u64,
    pub table_refused_pd: u64,
    pub table_refused_pt: u64,
}

/// Snapshot of the shootdown counters.
pub fn stats() -> StatsSnapshot {
    StatsSnapshot {
        issued: STATS.issued.load(Ordering::Relaxed),
        incomplete: STATS.incomplete.load(Ordering::Relaxed),
        no_targets: STATS.no_targets.load(Ordering::Relaxed),
        destroy_waits: STATS.destroy_waits.load(Ordering::Relaxed),
        destroy_refused: STATS.destroy_refused.load(Ordering::Relaxed),
        enter_flush_pending: STATS.enter_flush_pending.load(Ordering::Relaxed),
        destroyed: STATS.destroyed.load(Ordering::Relaxed),
        reclaim_retained: STATS.reclaim_retained.load(Ordering::Relaxed),
        record_retain_missed: STATS.record_retain_missed.load(Ordering::Relaxed),
        leave_refused: STATS.leave_refused.load(Ordering::Relaxed),
        ack_unrecorded: STATS.ack_unrecorded.load(Ordering::Relaxed),
        ack_stale: STATS.ack_stale.load(Ordering::Relaxed),
        completed: STATS.completed.load(Ordering::Relaxed),
        timed_out: STATS.timed_out.load(Ordering::Relaxed),
        table_refused_pml4: STATS.table_refused_pml4.load(Ordering::Relaxed),
        table_refused_pdpt: STATS.table_refused_pdpt.load(Ordering::Relaxed),
        table_refused_pd: STATS.table_refused_pd.load(Ordering::Relaxed),
        table_refused_pt: STATS.table_refused_pt.load(Ordering::Relaxed),
    }
}

/// Note that a reap had to wait for the space's active mask to drain.
pub fn note_destroy_wait() {
    STATS.destroy_waits.fetch_add(1, Ordering::Relaxed);
}

/// Note that a reap was refused because the space never drained.
pub fn note_destroy_refused() {
    STATS.destroy_refused.fetch_add(1, Ordering::Relaxed);
}

/// How many refusal lines this module prints before it goes quiet. The counters
/// keep counting; only the printing is bounded, so a flooding refusal cannot
/// drown the rest of the log.
const REFUSAL_LOG_LIMIT: u64 = 8;

/// Note that the model refused to untrack a CPU, and name the cause while the
/// refusals are still rare enough to be worth reading line by line.
fn note_leave_refused(cause: ShootdownError) {
    let n = STATS.leave_refused.fetch_add(1, Ordering::Relaxed) + 1;
    if n <= REFUSAL_LOG_LIMIT {
        crate::kprintln!("shootdown: leave refused ({cause:?}) x{n}");
    }
}

/// Which level of a space's own page-table hierarchy a refused frame belonged
/// to.
///
/// [`crate::mm::vmm::TableLevel`] is the same idea for the entry a *walk*
/// terminated at, and has no PML4 case because a walk cannot end there. This one
/// exists for that case: a refused root is the level at which the entire space is
/// still claimed by somebody else.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PageTableLevel {
    Pml4,
    Pdpt,
    Pd,
    Pt,
}

impl PageTableLevel {
    pub const fn name(self) -> &'static str {
        match self {
            PageTableLevel::Pml4 => "pml4",
            PageTableLevel::Pdpt => "pdpt",
            PageTableLevel::Pd => "pd",
            PageTableLevel::Pt => "pt",
        }
    }

    /// Position in a teardown's once-per-level print guard.
    pub const fn index(self) -> usize {
        match self {
            PageTableLevel::Pml4 => 0,
            PageTableLevel::Pdpt => 1,
            PageTableLevel::Pd => 2,
            PageTableLevel::Pt => 3,
        }
    }

    fn counter(self) -> &'static AtomicU64 {
        match self {
            PageTableLevel::Pml4 => &STATS.table_refused_pml4,
            PageTableLevel::Pdpt => &STATS.table_refused_pdpt,
            PageTableLevel::Pd => &STATS.table_refused_pd,
            PageTableLevel::Pt => &STATS.table_refused_pt,
        }
    }
}

/// Note that a page-table teardown could not give one of its frames back.
///
/// Called from `mm::address_space::give_frame_back`, after `pmm.frames` has
/// dropped and before that site's own line, so the reporting happens outside the
/// allocator lock and this only touches an atomic.
pub fn note_table_frame_refused(level: PageTableLevel) {
    level.counter().fetch_add(1, Ordering::Relaxed);
}

// ── Inspection ─────────────────────────────────────────────────────────────

/// The CPUs currently resident in `pid`'s address space, as a mask.
///
/// Diagnostics and tests only: 0 both for an unregistered pid and for a space
/// with no resident CPUs, so it cannot distinguish "no slot" from "no users".
pub fn active_mask(pid: SpaceId) -> CpuMask {
    with_sd(|sd| sd.active_mask(pid).unwrap_or(0))
}

/// The generation `pid`'s space has reached (0 when it has no slot).
pub fn generation(pid: SpaceId) -> Gen {
    with_sd(|sd| sd.gen(pid).unwrap_or(0))
}

/// Highest global-flush generation issued (0 if none).
pub fn global_generation() -> Gen {
    with_sd(|sd| sd.global_gen())
}

/// True when generation `gen` of `pid` has completed: the precondition for
/// reusing a frame that generation's unmap freed.
///
/// Cross-CPU publication of that fact is the shootdown protocol itself:
/// `completed_gen` is stored under `SD.lock` (`cli`, acquire) after every
/// target has acknowledged, and this load takes the same lock. A `true`
/// answer is therefore synchronized-with every remote INVLPG. A `false`
/// answer (or an unregistered pid) must not return the frame to PMM.
pub fn can_reuse(pid: SpaceId, gen: Gen) -> bool {
    with_sd(|sd| sd.can_reuse(pid, gen).unwrap_or(false))
}

/// Production private-page unmap: a reclaim *transaction*.
///
/// 1. Reject shared frames, overflow, and unaligned inputs.
/// 2. Classify every leaf in the run: all original, all absent, partial
///    original, conflicting replacement, or missing address space.
/// 3. Never release while any original alias remains. Replacements are
///    left mapped.
/// 4. Reserve a progress record *before* PTE edits. Table exhaustion is
///    an explicit retain error.
/// 5. Unmap remaining original leaves; an `unmap_page` error retains.
/// 6. Shoot down resident CPUs. Do not hold scheduler, PMM, or the
///    reclaim-table lock here.
/// 7. `can_reuse`, then `fa.free` exactly once. FREED/Ok only when `free`
///    returned true, or when a Freed record already proved AllAbsent /
///    ConflictingReplacement / MissingSpace (idempotent success).
///    Moving the record to state 2 is an annotation on that outcome, not a
///    condition for it: a state-2 write that finds no matching record is
///    reported (`record=missing` on the FREED line) and still returns `Ok`,
///    because the frames are already back and a retry that cannot see a Freed
///    record is exactly the second `fa.free` this rule forbids.
///
/// Concurrent `unmap_reclaim` of the same run is refused (`in flight`).
/// Production callers are sequential (reap on the waiter; tests on the
/// initiator). destroy_space clears the pid's records.
pub fn unmap_reclaim(pid: SpaceId, vaddr: u64, pages: u64, phys: u64) -> Result<(), &'static str> {
    if pid == 0 || pages == 0 {
        return Err("unmap_reclaim: invalid pid or pages");
    }
    if vaddr % 4096 != 0 || phys % 4096 != 0 {
        return Err("unmap_reclaim: unaligned");
    }
    let range =
        crate::mm::shootdown::VaRange::new(vaddr, pages).ok_or("unmap_reclaim: range overflow")?;
    if crate::mm::shared_channel::phys_is_shared(phys, pages) {
        note_retain();
        crate::kprintln!(
            "shootdown: unmap-reclaim RETAINED pid={pid} va=0x{vaddr:x} pages={pages} \
             phys=0x{phys:x} (shared mapping)"
        );
        return Err("unmap_reclaim: shared mapping, frames retained");
    }
    let action = match with_recs(|| prepare_reclaim(pid, vaddr, pages, phys)) {
        Ok(a) => a,
        Err(e) => {
            note_retain();
            crate::kprintln!(
                "shootdown: unmap-reclaim RETAINED pid={pid} va=0x{vaddr:x} pages={pages} \
                 phys=0x{phys:x} ({e})"
            );
            return Err(e);
        }
    };
    match action {
        RecAction::IdempotentOk => Ok(()),
        RecAction::FinishOnly => finish_reclaim(pid, range, phys, pages),
        RecAction::UnmapThenFinish { already_freed } => {
            if let Err(e) = unmap_original_leaves(pid, vaddr, pages, phys) {
                let rec_missing = mark_retained(pid, vaddr, pages, phys);
                note_retain();
                crate::kprintln!(
                    "shootdown: unmap-reclaim RETAINED pid={pid} va=0x{vaddr:x} ({e}) \
                     record={}",
                    rec_clause(rec_missing)
                );
                return Err(e);
            }
            let class = classify_mapping(pid, vaddr, pages, phys);
            if any_original_alias(class) {
                let rec_missing = mark_retained(pid, vaddr, pages, phys);
                note_retain();
                crate::kprintln!(
                    "shootdown: unmap-reclaim RETAINED pid={pid} va=0x{vaddr:x} pages={pages} \
                     phys=0x{phys:x} class={class:?} (original alias remains) record={}",
                    rec_clause(rec_missing)
                );
                return Err("unmap_reclaim: original alias remains, frames retained");
            }
            if already_freed {
                // The frames went back on an earlier pass, so `Ok` is the
                // right answer whatever the record table says now. But state 2
                // is what stops a later pass from treating this run as still
                // owed, and this is the branch that claims it without doing
                // the free - so a record that is no longer there is worth a
                // line rather than a discard.
                if !with_recs(|| release_busy_to(pid, vaddr, pages, phys, 2)) {
                    crate::kprintln!(
                        "shootdown: unmap-reclaim already-freed pid={pid} va=0x{vaddr:x} \
                         pages={pages} phys=0x{phys:x} (no reclaim record matched)"
                    );
                }
                return Ok(());
            }
            finish_reclaim(pid, range, phys, pages)
        }
    }
}

fn finish_reclaim(pid: SpaceId, range: VaRange, phys: u64, pages: u64) -> Result<(), &'static str> {
    let class = classify_mapping(pid, range.start, pages, phys);
    if any_original_alias(class) {
        let rec_missing = mark_retained(pid, range.start, pages, phys);
        note_retain();
        crate::kprintln!(
            "shootdown: unmap-reclaim RETAINED pid={pid} va=0x{:x} pages={pages} \
             phys=0x{phys:x} class={class:?} (refusing free with original alias) record={}",
            range.start,
            rec_clause(rec_missing)
        );
        return Err("unmap_reclaim: original alias remains, frames retained");
    }
    let already_freed = with_recs(|| rec_state(pid, range.start, pages, phys) == RecState::Freed);
    if already_freed {
        return Ok(());
    }
    let outcome = shootdown(pid, Op::Unmap, range);
    match outcome {
        Outcome::Complete(gen) | Outcome::NoTargets(gen) => {
            if !can_reuse(pid, gen) {
                let rec_missing = mark_retained(pid, range.start, pages, phys);
                note_retain();
                crate::kprintln!(
                    "shootdown: unmap-reclaim RETAINED pid={pid} gen={gen} \
                     va=0x{:x} pages={pages} phys=0x{phys:x} (can_reuse=false) record={}",
                    range.start,
                    rec_clause(rec_missing)
                );
                return Err("unmap_reclaim: can_reuse refused");
            }
            let skip_free =
                with_recs(|| rec_state(pid, range.start, pages, phys) == RecState::Freed);
            if skip_free {
                return Ok(());
            }
            let freed = crate::mm::with(|fa| fa.free(phys, pages));
            if !freed {
                let rec_missing = mark_retained(pid, range.start, pages, phys);
                note_retain();
                crate::kprintln!(
                    "shootdown: unmap-reclaim RETAINED pid={pid} gen={gen} \
                     va=0x{:x} pages={pages} phys=0x{phys:x} (pmm free refused) record={}",
                    range.start,
                    rec_clause(rec_missing)
                );
                return Err("unmap_reclaim: pmm free refused, frames retained");
            }
            // `fa.free` succeeded above, so this run is finished and the
            // verdict is `Ok` regardless of what the record table does next.
            // Returning `Err` here would be the wrong fix in the dangerous
            // direction: the frames are already back, `Err` aborts the
            // caller's sweep over the other runs, and a retry would read a
            // missing record as `Empty` rather than `Freed` and free the same
            // run a second time. What a missing record *does* deserve is a
            // line that says so, because state 2 is the only thing that tells
            // a later pass this run is done.
            let recorded = with_recs(|| release_busy_to(pid, range.start, pages, phys, 2));
            // Keep ordinary teardown noise out of the desktop's shell mirror.
            // Only read the atomic ownership flag here, never the BSP session.
            // A lost record is actionable even though the frames were freed.
            let report = |line: core::fmt::Arguments<'_>| {
                if recorded && crate::desktop::wm::compositor_installed() {
                    log::info!("{line}");
                } else {
                    crate::kprintln!("{line}");
                }
            };
            report(format_args!(
                "shootdown: unmap-reclaim FREED pid={pid} gen={gen} \
                 va=0x{:x} pages={pages} phys=0x{phys:x} outcome={outcome:?} record={}",
                range.start,
                if recorded { "freed" } else { "missing" }
            ));
            Ok(())
        }
        Outcome::Incomplete {
            gen,
            missing,
            elapsed,
        } => {
            let rec_missing = mark_retained(pid, range.start, pages, phys);
            note_retain();
            crate::kprintln!(
                "shootdown: unmap-reclaim RETAINED pid={pid} gen={gen} \
                 va=0x{:x} pages={pages} phys=0x{phys:x} missing={:?} elapsed={elapsed} \
                 record={}",
                range.start,
                missing.as_slice(),
                rec_clause(rec_missing)
            );
            Err("unmap_reclaim: shootdown incomplete, frames retained")
        }
        other => {
            let rec_missing = mark_retained(pid, range.start, pages, phys);
            note_retain();
            crate::kprintln!(
                "shootdown: unmap-reclaim RETAINED pid={pid} \
                 va=0x{:x} pages={pages} phys=0x{phys:x} outcome={other:?} record={}",
                range.start,
                rec_clause(rec_missing)
            );
            Err("unmap_reclaim: shootdown not complete, frames retained")
        }
    }
}

/// Reclaim-progress record so a retry cannot double-free or skip a
/// still-quarantined run.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum RecState {
    Empty,
    Unmapped,
    Freed,
    Busy,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MapClass {
    MissingSpace,
    AllOriginal,
    AllAbsent,
    PartialOriginal,
    ConflictingReplacement,
}

fn any_original_alias(class: MapClass) -> bool {
    matches!(class, MapClass::AllOriginal | MapClass::PartialOriginal)
}

fn classify_mapping(pid: SpaceId, vaddr: u64, pages: u64, phys: u64) -> MapClass {
    let Some(pml4) = crate::proc::pml4_of(pid) else {
        return MapClass::MissingSpace;
    };
    let mut original = 0u64;
    let mut absent = 0u64;
    for i in 0..pages {
        let va = vaddr.saturating_add(i.saturating_mul(4096));
        let expect = phys.saturating_add(i.saturating_mul(4096));
        match crate::mm::vmm::walk(pml4, va) {
            None => absent += 1,
            Some(m) if (m.phys & !0xfff) == expect => original += 1,
            Some(_) => {}
        }
    }
    if original == pages {
        MapClass::AllOriginal
    } else if absent == pages {
        MapClass::AllAbsent
    } else if original > 0 {
        MapClass::PartialOriginal
    } else {
        MapClass::ConflictingReplacement
    }
}

enum RecAction {
    IdempotentOk,
    FinishOnly,
    UnmapThenFinish { already_freed: bool },
}

const MAX_RECLAIM_RECS: usize = 64;

struct ReclaimRec {
    pid: AtomicU16,
    state: AtomicU8,
    va: AtomicU64,
    pages: AtomicU64,
    phys: AtomicU64,
}

impl ReclaimRec {
    const fn new() -> Self {
        Self {
            pid: AtomicU16::new(0),
            state: AtomicU8::new(0),
            va: AtomicU64::new(0),
            pages: AtomicU64::new(0),
            phys: AtomicU64::new(0),
        }
    }
}

static RECLAIM_RECS: [ReclaimRec; MAX_RECLAIM_RECS] = {
    const Z: ReclaimRec = ReclaimRec::new();
    [Z; MAX_RECLAIM_RECS]
};

/// Serializes multi-field record updates. Never held across shootdown wait
/// or PMM/scheduler locks. Not taken from the IPI handler.
static REC_LOCK: AtomicBool = AtomicBool::new(false);

fn with_recs<T>(f: impl FnOnce() -> T) -> T {
    while REC_LOCK
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        core::hint::spin_loop();
    }
    let out = f();
    REC_LOCK.store(false, Ordering::SeqCst);
    out
}

fn rec_state(pid: SpaceId, va: u64, pages: u64, phys: u64) -> RecState {
    for rec in &RECLAIM_RECS {
        if rec.pid.load(Ordering::SeqCst) != pid {
            continue;
        }
        if rec.va.load(Ordering::SeqCst) != va
            || rec.pages.load(Ordering::SeqCst) != pages
            || rec.phys.load(Ordering::SeqCst) != phys
        {
            continue;
        }
        return match rec.state.load(Ordering::SeqCst) {
            1 => RecState::Unmapped,
            2 => RecState::Freed,
            3 => RecState::Busy,
            _ => RecState::Empty,
        };
    }
    RecState::Empty
}

fn prepare_reclaim(
    pid: SpaceId,
    vaddr: u64,
    pages: u64,
    phys: u64,
) -> Result<RecAction, &'static str> {
    let class = classify_mapping(pid, vaddr, pages, phys);
    match rec_state(pid, vaddr, pages, phys) {
        RecState::Busy => Err("unmap_reclaim: in flight"),
        RecState::Freed => {
            if !any_original_alias(class) {
                Ok(RecAction::IdempotentOk)
            } else if class == MapClass::AllOriginal {
                claim_busy(pid, vaddr, pages, phys)?;
                Ok(RecAction::UnmapThenFinish {
                    already_freed: false,
                })
            } else {
                claim_busy(pid, vaddr, pages, phys)?;
                Ok(RecAction::UnmapThenFinish {
                    already_freed: true,
                })
            }
        }
        RecState::Unmapped => {
            if !any_original_alias(class) {
                claim_busy(pid, vaddr, pages, phys)?;
                Ok(RecAction::FinishOnly)
            } else {
                claim_busy(pid, vaddr, pages, phys)?;
                Ok(RecAction::UnmapThenFinish {
                    already_freed: false,
                })
            }
        }
        RecState::Empty => match class {
            MapClass::MissingSpace => Err("unmap_reclaim: no pml4"),
            MapClass::AllAbsent => Err("unmap_reclaim: absent mapping"),
            MapClass::ConflictingReplacement => Err("unmap_reclaim: phys mismatch"),
            MapClass::PartialOriginal => Err("unmap_reclaim: absent mapping"),
            MapClass::AllOriginal => {
                claim_busy(pid, vaddr, pages, phys)?;
                Ok(RecAction::UnmapThenFinish {
                    already_freed: false,
                })
            }
        },
    }
}

/// Publish va/pages/phys first, then state, then pid so a racing reader
/// cannot observe a pid with stale identity. Called under [`REC_LOCK`].
fn claim_busy(pid: SpaceId, va: u64, pages: u64, phys: u64) -> Result<(), &'static str> {
    for rec in &RECLAIM_RECS {
        if rec.pid.load(Ordering::SeqCst) == pid
            && rec.va.load(Ordering::SeqCst) == va
            && rec.pages.load(Ordering::SeqCst) == pages
            && rec.phys.load(Ordering::SeqCst) == phys
        {
            rec.state.store(3, Ordering::SeqCst);
            return Ok(());
        }
    }
    for rec in &RECLAIM_RECS {
        if rec.pid.load(Ordering::SeqCst) != 0 {
            continue;
        }
        rec.va.store(va, Ordering::SeqCst);
        rec.pages.store(pages, Ordering::SeqCst);
        rec.phys.store(phys, Ordering::SeqCst);
        rec.state.store(3, Ordering::SeqCst);
        if rec
            .pid
            .compare_exchange(0, pid, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            return Ok(());
        }
        rec.state.store(0, Ordering::SeqCst);
        rec.va.store(0, Ordering::SeqCst);
        rec.pages.store(0, Ordering::SeqCst);
        rec.phys.store(0, Ordering::SeqCst);
    }
    Err("unmap_reclaim: reclaim record table full")
}

fn release_busy_to(pid: SpaceId, va: u64, pages: u64, phys: u64, state: u8) -> bool {
    for rec in &RECLAIM_RECS {
        if rec.pid.load(Ordering::SeqCst) == pid
            && rec.va.load(Ordering::SeqCst) == va
            && rec.pages.load(Ordering::SeqCst) == pages
            && rec.phys.load(Ordering::SeqCst) == phys
        {
            rec.state.store(state, Ordering::SeqCst);
            return true;
        }
    }
    false
}

fn clear_reclaim_recs(pid: SpaceId) {
    for rec in &RECLAIM_RECS {
        if rec.pid.load(Ordering::SeqCst) == pid {
            rec.state.store(0, Ordering::SeqCst);
            rec.va.store(0, Ordering::SeqCst);
            rec.pages.store(0, Ordering::SeqCst);
            rec.phys.store(0, Ordering::SeqCst);
            rec.pid.store(0, Ordering::SeqCst);
        }
    }
}

fn note_retain() {
    STATS.reclaim_retained.fetch_add(1, Ordering::Relaxed);
}

/// Mark a retained run state 1 (busy) in the reclaim record table and report
/// whether the table had nothing to mark.
///
/// Register 1.30: seven call sites discarded this bool. `false` means the
/// RETAINED line printed beside it describes frames the table does not know
/// are retained, so the next pass reads `Empty` instead of "busy" and can take
/// the same run again -- the one outcome the record table exists to prevent.
/// Counted so a battery can assert it never happens, and named on the line so
/// a log says which of the two cases it is reading.
fn mark_retained(pid: SpaceId, va: u64, pages: u64, phys: u64) -> bool {
    let marked = with_recs(|| release_busy_to(pid, va, pages, phys, 1));
    if !marked {
        STATS.record_retain_missed.fetch_add(1, Ordering::Relaxed);
    }
    !marked
}

/// The `record=` clause of a RETAINED line: whether the retain reached the
/// record table. Same shape as the FREED line's `record=freed|missing`.
fn rec_clause(missing: bool) -> &'static str {
    if missing {
        "missing"
    } else {
        "busy"
    }
}

static UNMAP_FAIL_AFTER: AtomicU64 = AtomicU64::new(0);
static UNMAP_FAIL_COUNT: AtomicU64 = AtomicU64::new(0);

/// Fail the Nth `unmap_page` in a reclaim (1-based). Test-only.
pub fn inject_unmap_fail_after(n: u64) {
    UNMAP_FAIL_COUNT.store(0, Ordering::SeqCst);
    UNMAP_FAIL_AFTER.store(n, Ordering::SeqCst);
}

/// Disarm [`inject_unmap_fail_after`].
pub fn clear_unmap_fail() {
    UNMAP_FAIL_AFTER.store(0, Ordering::SeqCst);
    UNMAP_FAIL_COUNT.store(0, Ordering::SeqCst);
}

fn unmap_original_leaves(
    pid: SpaceId,
    vaddr: u64,
    pages: u64,
    phys: u64,
) -> Result<(), &'static str> {
    let Some(pml4) = crate::proc::pml4_of(pid) else {
        return Err("unmap_reclaim: no pml4");
    };
    // Stage E5a: the leaf removals run under `vmm.pt` (rank 1), like every
    // other user page-table write; no other lock is held here.
    let _pt = crate::mm::vmm::lock_pt();
    for i in 0..pages {
        let va = vaddr.saturating_add(i.saturating_mul(4096));
        let expect = phys.saturating_add(i.saturating_mul(4096));
        match crate::mm::vmm::walk(pml4, va) {
            Some(m) if (m.phys & !0xfff) == expect => {
                let n = UNMAP_FAIL_AFTER.load(Ordering::SeqCst);
                if n != 0 {
                    let c = UNMAP_FAIL_COUNT.fetch_add(1, Ordering::SeqCst) + 1;
                    if c == n {
                        return Err("unmap_reclaim: unmap_page failed, frames retained");
                    }
                }
                if crate::mm::vmm::unmap_page(pml4, va).is_err() {
                    return Err("unmap_reclaim: unmap_page failed, frames retained");
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// Occupied reclaim-record slots (tests).
pub fn reclaim_slot_count() -> usize {
    with_recs(|| {
        RECLAIM_RECS
            .iter()
            .filter(|r| r.pid.load(Ordering::SeqCst) != 0)
            .count()
    })
}

/// Fill `n` dummy Unmapped records for `pid`. Returns how many were stored.
pub fn occupy_reclaim_slots(pid: SpaceId, n: usize) -> usize {
    with_recs(|| {
        let mut got = 0usize;
        for rec in &RECLAIM_RECS {
            if got >= n {
                break;
            }
            if rec.pid.load(Ordering::SeqCst) != 0 {
                continue;
            }
            let i = got as u64;
            rec.va.store(0x5000_0000 + i * 0x1000, Ordering::SeqCst);
            rec.pages.store(1, Ordering::SeqCst);
            rec.phys.store(0x9000_0000 + i * 0x1000, Ordering::SeqCst);
            rec.state.store(1, Ordering::SeqCst);
            if rec
                .pid
                .compare_exchange(0, pid, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                got += 1;
            } else {
                rec.state.store(0, Ordering::SeqCst);
            }
        }
        got
    })
}

/// Mark a run Busy so a concurrent reclaim is refused. Test-only.
pub fn inject_reclaim_busy(pid: SpaceId, va: u64, pages: u64, phys: u64) -> bool {
    with_recs(|| claim_busy(pid, va, pages, phys).is_ok())
}

/// Drop every reclaim record for `pid`. Test-only (production uses destroy_space).
pub fn clear_reclaim_recs_for_test(pid: SpaceId) {
    with_recs(|| clear_reclaim_recs(pid));
}

/// Drop a Busy mark back to Empty. Test-only.
pub fn clear_reclaim_busy(pid: SpaceId, va: u64, pages: u64, phys: u64) {
    with_recs(|| {
        for rec in &RECLAIM_RECS {
            if rec.pid.load(Ordering::SeqCst) == pid
                && rec.va.load(Ordering::SeqCst) == va
                && rec.pages.load(Ordering::SeqCst) == pages
                && rec.phys.load(Ordering::SeqCst) == phys
            {
                rec.state.store(0, Ordering::SeqCst);
                rec.va.store(0, Ordering::SeqCst);
                rec.pages.store(0, Ordering::SeqCst);
                rec.phys.store(0, Ordering::SeqCst);
                rec.pid.store(0, Ordering::SeqCst);
                return;
            }
        }
    });
}

/// `(generation, pending)` for diagnostics. `pending` is true when a
/// shootdown has not been acknowledged.
pub fn pending_info(pid: SpaceId) -> (Gen, bool) {
    with_sd(|sd| {
        let gen = sd.gen(pid).unwrap_or(0);
        let pending = matches!(sd.pending(pid), Ok(Some(_)));
        (gen, pending)
    })
}

/// When set, remote CPUs ack a shootdown without INVLPG. Test-only negative
/// control; never enabled on a normal boot.
static SKIP_REMOTE_INVLPG: AtomicU8 = AtomicU8::new(0);

/// Arm the skip-remote-INVLPG negative control.
pub fn inject_skip_remote_invlpg() {
    SKIP_REMOTE_INVLPG.store(1, Ordering::SeqCst);
}

/// Disarm [`inject_skip_remote_invlpg`].
pub fn clear_skip_remote_invlpg() {
    SKIP_REMOTE_INVLPG.store(0, Ordering::SeqCst);
}

/// Called from the IPI flush path: true means do not INVLPG.
/// IPI-path flushes actually issued by targets. The negative control uses the
/// delta across a shootdown: nonzero with the hook disarmed, zero with it
/// armed. Global because tests are sequential; the initiator's own
/// `flush_local` is a different path and never counted.
static REMOTE_FLUSH_COUNT: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Called by the transport's target-side flush after the negative-control
/// gate — i.e. exactly when invalidation was really issued.
pub fn note_remote_flush() {
    REMOTE_FLUSH_COUNT.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
}

/// Flushes actually issued on remote (target IPI) paths so far (tests).
pub fn remote_flush_count() -> u64 {
    REMOTE_FLUSH_COUNT.load(core::sync::atomic::Ordering::Relaxed)
}

pub fn skip_remote_invlpg() -> bool {
    SKIP_REMOTE_INVLPG.load(Ordering::SeqCst) != 0
}

const HS_PHASE_MASK: u64 = 0xff;
const HS_IDLE: u64 = 0;
const HS_PENDING: u64 = 1;
const HS_DONE: u64 = 2;
const HS_GEN_MAX: u64 = (1u64 << 40) - 1;

#[inline]
const fn hs_with_phase(token: u64, phase: u64) -> u64 {
    (token & !HS_PHASE_MASK) | phase
}

#[inline]
const fn hs_phase(state: u64) -> u64 {
    state & HS_PHASE_MASK
}

#[inline]
const fn hs_owner(state: u64) -> u8 {
    ((state >> 8) & 0xff) as u8
}

#[inline]
const fn hs_target(state: u64) -> u8 {
    ((state >> 16) & 0xff) as u8
}

#[inline]
const fn hs_generation(state: u64) -> u64 {
    state >> 24
}

#[derive(Clone, Copy)]
pub(crate) struct HandshakeRequest {
    pending_state: u64,
    pid: SpaceId,
    pml4: u64,
    va: u64,
}

struct HandshakePayload {
    next_gen: u64,
    pid: SpaceId,
    pml4: u64,
    va: u64,
    value: u64,
}

static HANDSHAKE: IrqDiagSpinLock<HandshakePayload, KernelLock> = IrqDiagSpinLock::new_named(
    "sched.handshake",
    HandshakePayload {
        next_gen: 1,
        pid: 0,
        pml4: 0,
        va: 0,
        value: 0,
    },
);

/// Coherent request state: phase, owner CPU, target CPU and generation.
#[link_section = ".data"]
static HANDSHAKE_STATE: AtomicU64 = AtomicU64::new(HS_IDLE);

/// Stale target completions discarded after timeout/reissue (diagnostic/test).
#[link_section = ".data"]
static HANDSHAKE_STALE_COMPLETIONS: AtomicU64 = AtomicU64::new(0);

/// Per-target repair metadata. The token is published last by assembly and is
/// the sole authority for repairing a fault at the guarded load RIP.
#[repr(C)]
pub(crate) struct HandshakeFixup {
    token: AtomicU64,
    fault_ip: AtomicU64,
    fixup_ip: AtomicU64,
}

impl HandshakeFixup {
    const fn new() -> Self {
        Self {
            token: AtomicU64::new(0),
            fault_ip: AtomicU64::new(0),
            fixup_ip: AtomicU64::new(0),
        }
    }
}

const _: () = {
    assert!(core::mem::size_of::<HandshakeFixup>() == 24);
    assert!(core::mem::offset_of!(HandshakeFixup, token) == 0);
    assert!(core::mem::offset_of!(HandshakeFixup, fault_ip) == 8);
    assert!(core::mem::offset_of!(HandshakeFixup, fixup_ip) == 16);
};

#[link_section = ".data"]
pub(crate) static HS_FIXUPS: [HandshakeFixup; percpu::MAX_CPUS] =
    [const { HandshakeFixup::new() }; percpu::MAX_CPUS];

// The handshake read happens inside a timer interrupt, with no syscall window
// to turn a bad user address into a process kill and no EOI yet: a page fault
// there used to halt the CPU with the timer still in service (the smp4 stop).
// Publish the exact faulting RIP and a fixup RIP around the load so the page
// fault handler can report failure through a separate status out-parameter.
// The read still goes through the interrupted CR3 and its TLB — reading the
// frame via the identity map would defeat the stale-translation test this
// handshake exists for.
extern "C" {
    fn aios_handshake_read_guarded(
        addr: *const u64,
        ok: *mut u32,
        meta: *mut HandshakeFixup,
        token: u64,
    ) -> u64;
}

core::arch::global_asm!(
    r#"
    .text
    .globl aios_handshake_read_guarded
    .align 16
aios_handshake_read_guarded:
    # Microsoft x64: RCX = user address, RDX = writable u32 status out,
    # R8 = this CPU's fixup slot, R9 = request token.
    # Default to failure; success is published separately from the payload so
    # every u64 bit pattern, including u64::MAX, remains valid data.
    mov dword ptr [rdx], 0
    mov r11, r8
    mov r10, r9
    lea r8, [rip + .Lhs_load]
    mov qword ptr [r11 + {hs_fault_ip}], r8
    lea r8, [rip + .Lhs_recover]
    mov qword ptr [r11 + {hs_fixup_ip}], r8
    mfence
    # Publish the token last: the #PF helper treats it as the repair authority.
    mov qword ptr [r11 + {hs_token}], r10

    # SMAP is normally on; open the read explicitly and close it on both the
    # success and the recovery path (the fault frame carries AC=1 to IRET).
    mov r9, cr4
    test r9, {smap}
    jz .Lhs_load
    stac
.Lhs_load:
    mov rax, qword ptr [rcx]
.Lhs_done:
    # `clac` is only legal when CR4.SMAP is set; TCG's default qemu64 CPU does
    # not advertise SMAP, so an unconditional clac raises #UD (vector 6).
    test r9, {smap}
    jz .Lhs_done_nosmap
    clac
.Lhs_done_nosmap:
    mov qword ptr [r11 + {hs_token}], 0
    mfence
    mov dword ptr [rdx], 1
    ret
.Lhs_recover:
    # Do not rely on r9 surviving the fault/iret path; re-read CR4 before
    # deciding whether clac is legal. The frame's RFLAGS still carries AC=1
    # when SMAP was enabled at the fault, so clac is safe there too.
    mov r9, cr4
    test r9, {smap}
    jz .Lhs_recover_nosmap
    clac
.Lhs_recover_nosmap:
    mov qword ptr [r11 + {hs_token}], 0
    mfence
    mov rax, -1
    ret
"#,
    smap = const 1u64 << 21,
    hs_token = const core::mem::offset_of!(HandshakeFixup, token),
    hs_fault_ip = const core::mem::offset_of!(HandshakeFixup, fault_ip),
    hs_fixup_ip = const core::mem::offset_of!(HandshakeFixup, fixup_ip),
);

/// True when `va` names a complete qword in canonical userspace.
///
/// The software page-table walk masks its indices and therefore cannot be used
/// as a canonicality check: a noncanonical address can alias a present entry
/// there, then raise #GP (not #PF) on the hardware load.
pub(crate) fn handshake_va_valid(va: u64) -> bool {
    crate::sched_model::canonical_user(va)
        && va <= crate::mm::usercopy::USER_TOP - (core::mem::size_of::<u64>() as u64 - 1)
}

impl HandshakeRequest {
    pub(crate) fn token(&self) -> u64 {
        self.pending_state
    }

    pub(crate) fn target(&self) -> Cpu {
        hs_target(self.pending_state)
    }
}

fn this_handshake_cpu() -> Option<Cpu> {
    let cpu = this_cpu()?;
    ((cpu as usize) < percpu::MAX_CPUS).then_some(cpu)
}

/// Reserve the single active handshake slot. Overlap is refused rather than
/// overwriting another initiator's request.
pub(crate) fn begin_handshake(target: Cpu, pid: SpaceId, va: u64) -> Option<HandshakeRequest> {
    if target as usize >= percpu::MAX_CPUS || !handshake_va_valid(va) {
        return None;
    }
    let owner = this_handshake_cpu()?;
    let pml4 = crate::proc::pml4_of(pid)?;
    let mut h = HANDSHAKE.lock();
    if HANDSHAKE_STATE.load(Ordering::Relaxed) != HS_IDLE {
        return None;
    }
    if h.next_gen > HS_GEN_MAX {
        return None;
    }
    let gen = h.next_gen;
    h.next_gen += 1;
    h.pid = pid;
    h.pml4 = pml4;
    h.va = va;
    h.value = 0;
    let pending_state = gen << 24 | (target as u64) << 16 | (owner as u64) << 8 | HS_PENDING;
    HANDSHAKE_STATE.store(pending_state, Ordering::Release);
    Some(HandshakeRequest {
        pending_state,
        pid,
        pml4,
        va,
    })
}

fn take_done_locked(
    h: &mut HandshakePayload,
    req: HandshakeRequest,
) -> Option<(Cpu, SpaceId, u64, u64)> {
    let done = hs_with_phase(req.pending_state, HS_DONE);
    if HANDSHAKE_STATE.load(Ordering::Relaxed) != done {
        return None;
    }
    let out = (req.target(), req.pid, req.va, h.value);
    HANDSHAKE_STATE.store(HS_IDLE, Ordering::Release);
    Some(out)
}

pub(crate) fn take_handshake_result(req: HandshakeRequest) -> Option<(Cpu, SpaceId, u64, u64)> {
    let mut h = HANDSHAKE.lock();
    take_done_locked(&mut h, req)
}

pub(crate) fn timeout_handshake(req: HandshakeRequest) -> Option<(Cpu, SpaceId, u64, u64)> {
    let mut h = HANDSHAKE.lock();
    let state = HANDSHAKE_STATE.load(Ordering::Relaxed);
    if state == req.pending_state {
        HANDSHAKE_STATE.store(HS_IDLE, Ordering::Release);
        None
    } else if state == hs_with_phase(req.pending_state, HS_DONE) {
        take_done_locked(&mut h, req)
    } else {
        None
    }
}

pub(crate) fn complete_handshake(req: HandshakeRequest, value: u64) {
    let mut h = HANDSHAKE.lock();
    if HANDSHAKE_STATE.load(Ordering::Relaxed) == req.pending_state {
        h.value = value;
        HANDSHAKE_STATE.store(hs_with_phase(req.pending_state, HS_DONE), Ordering::Release);
    } else {
        HANDSHAKE_STALE_COMPLETIONS.fetch_add(1, Ordering::Relaxed);
    }
}

pub(crate) fn handshake_stale_completions() -> u64 {
    HANDSHAKE_STALE_COMPLETIONS.load(Ordering::Relaxed)
}

pub(crate) fn handshake_fixup_ptr(cpu: Cpu) -> Option<*mut HandshakeFixup> {
    ((cpu as usize) < percpu::MAX_CPUS)
        .then_some(core::ptr::addr_of!(HS_FIXUPS[cpu as usize]) as *mut HandshakeFixup)
}

pub(crate) fn handshake_fixup_idle(cpu: Cpu) -> bool {
    ((cpu as usize) < percpu::MAX_CPUS)
        .then_some(HS_FIXUPS[cpu as usize].token.load(Ordering::Acquire) == 0)
        .unwrap_or(false)
}

/// Consume this CPU's local repair token for an exact guarded-load RIP.
///
/// This deliberately does not re-check the global request: a request may time
/// out after the token is published but before its load faults. The local token
/// authorizes the repair; the owner/generation check later discards any stale
/// result attribution.
pub(crate) fn take_handshake_fixup(rip: u64) -> Option<u64> {
    let cpu = this_handshake_cpu()?;
    let meta = &HS_FIXUPS[cpu as usize];
    let token = meta.token.load(Ordering::Acquire);
    if token == 0
        || hs_phase(token) != HS_PENDING
        || hs_generation(token) == 0
        || hs_owner(token) as usize >= percpu::MAX_CPUS
        || hs_target(token) != cpu
    {
        return None;
    }
    let fault_ip = meta.fault_ip.load(Ordering::Acquire);
    let fixup_ip = meta.fixup_ip.load(Ordering::Acquire);
    if fault_ip == 0 || rip != fault_ip || fixup_ip == 0 {
        return None;
    }
    if meta
        .token
        .compare_exchange(token, 0, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
    {
        Some(fixup_ip)
    } else {
        None
    }
}

/// Target-side handshake: read `va` on this CPU's current CR3 (no invlpg,
/// no CR3 switch — a CR3 load would flush the cached translation).
pub fn handshake_from_handler() {
    let state = HANDSHAKE_STATE.load(Ordering::Acquire);
    if hs_phase(state) != HS_PENDING {
        return;
    }
    let Some(me) = this_handshake_cpu() else {
        return;
    };
    if hs_target(state) != me {
        return;
    }
    let req = {
        let h = HANDSHAKE.lock();
        if HANDSHAKE_STATE.load(Ordering::Relaxed) != state {
            return;
        }
        HandshakeRequest {
            pending_state: state,
            pid: h.pid,
            pml4: h.pml4,
            va: h.va,
        }
    };
    if !handshake_va_valid(req.va) || crate::proc::pml4_of(req.pid) != Some(req.pml4) {
        return;
    }
    let cur = unsafe { crate::mm::vmm::read_cr3() };
    if cur != req.pml4 || crate::mm::vmm::walk(req.pml4, req.va).is_none() {
        return;
    }
    if HANDSHAKE_STATE.load(Ordering::Acquire) != req.pending_state {
        return;
    }
    let Some(meta) = handshake_fixup_ptr(me) else {
        return;
    };
    let mut ok = 0u32;
    let v = unsafe {
        aios_handshake_read_guarded(req.va as *const u64, &mut ok, meta, req.pending_state)
    };
    if ok == 0 {
        // The mapping disappeared (or lost read permission) between the
        // walk and the load. Leave the handshake pending: the initiator's
        // bounded timeout reports a miss instead of this CPU halting.
        return;
    }
    complete_handshake(req, v);
}

/// Ask `cpu` (must be resident in `pid`) to read `va` without flushing.
///
/// The remote timer IRQ (same CR3 as the hog, no CR3 load) performs the
/// load. This CPU spins with interrupts on; it does not hold IPI_LOCK.
pub fn handshake_remote(cpu: Cpu, pid: SpaceId, va: u64) -> Option<(Cpu, SpaceId, u64, u64)> {
    let req = begin_handshake(cpu, pid, va)?;
    let done = hs_with_phase(req.pending_state, HS_DONE);
    let started = now_ticks();
    let mut spins: u64 = 0;
    loop {
        if HANDSHAKE_STATE.load(Ordering::Acquire) == done {
            return take_handshake_result(req);
        }
        spins = spins.saturating_add(1);
        if spins > 50_000_000 {
            break;
        }
        if started != 0 && now_ticks().saturating_sub(started) >= TIMEOUT_TICKS {
            break;
        }
        core::hint::spin_loop();
    }
    timeout_handshake(req)
}

/// Read `va` in `pid`'s address space from this CPU (CR3 switch, IF off).
///
/// Proves the user translation is installed and this CPU can fill a TLB
/// entry for it. Restores the previous CR3. Does **not** call `enter_space`:
/// a diagnostic read must not publish residency the scheduler did not.
pub fn touch_user(pid: SpaceId, va: u64) -> Option<u64> {
    let pml4 = crate::proc::pml4_of(pid)?;
    if crate::mm::vmm::walk(pml4, va).is_none() {
        return None;
    }
    let flags = crate::arch::x86_64::smp::flags_and_cli();
    let got = unsafe {
        let prev = crate::mm::vmm::read_cr3();
        crate::mm::vmm::load_cr3(pml4);
        let v = core::ptr::read_volatile(va as *const u64);
        crate::mm::vmm::load_cr3(prev);
        v
    };
    crate::arch::x86_64::smp::restore_flags(flags);
    Some(got)
}

/// One mapped run to unmap through [`unmap_reclaim`].
#[derive(Clone, Copy, Debug)]
pub struct ReclaimRun {
    pub vaddr: u64,
    pub pages: u64,
    pub phys: u64,
}

/// Unmap every run in `pid` through [`unmap_reclaim`].
///
/// Stops at the first retain. Earlier runs in the slice may already have
/// been freed; later runs and the page tables stay. The caller must not
/// destroy the space or recycle the pid on `Err`.
pub fn reap_user_memory(pid: SpaceId, runs: &[ReclaimRun]) -> Result<(), &'static str> {
    for run in runs {
        if run.pages == 0 {
            continue;
        }
        unmap_reclaim(pid, run.vaddr, run.pages, run.phys)?;
    }
    Ok(())
}

/// Per-space full flush used immediately before page-table teardown.
///
/// After `drain_space` the active mask is empty, so this is typically
/// `NoTargets` plus `can_reuse`. An `Incomplete`/`Busy` answer means a
/// generation is still outstanding and the CR3/PT frames must stay.
pub fn flush_before_destroy(pid: SpaceId) -> Result<Gen, &'static str> {
    let outcome = shootdown(pid, Op::FullFlush, VaRange::EVERYTHING);
    match outcome {
        Outcome::Complete(gen) | Outcome::NoTargets(gen) => {
            if !can_reuse(pid, gen) {
                STATS.reclaim_retained.fetch_add(1, Ordering::Relaxed);
                crate::kprintln!(
                    "shootdown: pt-flush RETAINED pid={pid} gen={gen} (can_reuse=false)"
                );
                return Err("flush_before_destroy: can_reuse refused");
            }
            Ok(gen)
        }
        other => {
            STATS.reclaim_retained.fetch_add(1, Ordering::Relaxed);
            crate::kprintln!("shootdown: pt-flush RETAINED pid={pid} outcome={other:?}");
            Err("flush_before_destroy: shootdown not complete")
        }
    }
}

/// Demote write on `pid`'s `[vaddr, vaddr+pages)` and shoot down the stale
/// writable translation. Does not free frames. On Incomplete the PTEs are
/// already RO; the caller must not treat the demotion as globally visible.
pub fn revoke_write_reclaim(pid: SpaceId, vaddr: u64, pages: u64) -> Result<Outcome, &'static str> {
    if pid == 0 || pages == 0 {
        return Err("revoke_write_reclaim: invalid pid or pages");
    }
    let Some(pml4) = crate::proc::pml4_of(pid) else {
        return Err("revoke_write_reclaim: no pml4");
    };
    crate::mm::vmm::revoke_write(pml4, vaddr, pages)?;
    let len = pages
        .checked_mul(4096)
        .ok_or("revoke_write_reclaim: range overflow")?;
    let range = crate::mm::shootdown::VaRange::covering(vaddr, len)
        .ok_or("revoke_write_reclaim: range overflow")?;
    let outcome = shootdown(pid, Op::RevokeWrite, range);
    match outcome {
        Outcome::Complete(gen) | Outcome::NoTargets(gen) => {
            if !can_reuse(pid, gen) {
                STATS.reclaim_retained.fetch_add(1, Ordering::Relaxed);
                crate::kprintln!(
                    "shootdown: revoke-reclaim RETAINED pid={pid} gen={gen} va=0x{:x} pages={}",
                    range.start,
                    range.pages
                );
                return Err("revoke_write_reclaim: can_reuse refused");
            }
            Ok(outcome)
        }
        other => {
            STATS.reclaim_retained.fetch_add(1, Ordering::Relaxed);
            crate::kprintln!(
                "shootdown: revoke-reclaim RETAINED pid={pid} va=0x{:x} pages={} outcome={other:?}",
                range.start,
                range.pages
            );
            Err("revoke_write_reclaim: shootdown not complete")
        }
    }
}
