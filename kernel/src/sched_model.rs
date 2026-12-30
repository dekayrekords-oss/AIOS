//! The scheduler's pure rules: runqueue discipline, slice accounting and
//! thread-state transitions.
//!
//! This module exists so the rules that decide *which thread runs next and
//! for how long* can be unit tested on the host, off-target. It is written
//! with **no `crate::` dependencies, no allocator and no `arch` types** —
//! only `core` — for exactly the same reason `mm::audit` is: so
//! `xtask/src/sched_model_tests.rs` can pull it in with
//! `#[path = "../../kernel/src/sched_model.rs"] mod sched_model;` and test
//! the same arithmetic the kernel runs on real hardware, rather than a
//! paraphrase of it.
//!
//! # What belongs here and what does not
//!
//! Here: everything that is a *decision* — is the slice over, who is at the
//! head of the queue, is this transition legal, does this deadline fire,
//! should a preemption be allowed to switch. Those are the things a test can
//! check exhaustively, and they are the things that are expensive to debug
//! through a serial port.
//!
//! Not here: anything that touches a register, a page table, a TCB slot or an
//! interrupt frame. The switch itself lives in `proc` and
//! `arch::x86_64`; see `docs/interrupt-context-contract.md` for its contract.
//!
//! # Why the guards are modelled
//!
//! The preemption guards (`preemption_allowed`) are pure predicates over
//! values already in the frame and the per-CPU state, so they are checked
//! here rather than left implicit. That matters because the guards are the
//! whole reason `KernelCtx` does not have to describe an arbitrary
//! interrupted kernel path: no guard, no soundness argument.

/// Timer ticks in one scheduling slice.
///
/// The timer runs at 200 µs, so one slice is 50 ticks = 10 ms.
pub const SLICE_TICKS: u64 = 50;

/// Maximum number of threads the model's runqueue can hold.
///
/// Matches `proc::MAX_THREADS` on the scheduler branch. The queue is a fixed
/// ring buffer because the scheduler must never allocate: it runs on an
/// interrupt stack with a process address space possibly loaded.
pub const MAX_THREADS: usize = 32;

/// The idle thread's tid. It is never on the runqueue and never scheduled
/// through a frame — the scheduler loop executes it in place on the kernel
/// stack.
pub const IDLE_TID: u16 = 0;

/// Bits a resume path is allowed to take from a user-influenced RFLAGS.
///
/// Everything else is dropped before the value can be handed back to Ring 3:
/// IOPL (13:12), NT (14) and RF (16) would let userspace widen the privilege
/// of the context it is resumed into. This is the mask, stated once, so the
/// model can assert that both epilogues and the preemption path agree on it.
pub const RFLAGS_SANITIZE_MASK: u64 = !(RFLAGS_IOPL | RFLAGS_NT | RFLAGS_RF);

/// IOPL, bits 13:12.
pub const RFLAGS_IOPL: u64 = 0b11 << 12;
/// Nested task, bit 14.
pub const RFLAGS_NT: u64 = 1 << 14;
/// Resume flag, bit 16.
pub const RFLAGS_RF: u64 = 1 << 16;
/// Direction Flag, bit 10. User state on return; never live in kernel code.
pub const RFLAGS_DF: u64 = 1 << 10;
/// Alignment Check flag, bit 18. User state on return; never live in kernel
/// code unless an explicit SMAP window has armed it.
pub const RFLAGS_AC: u64 = 1 << 18;

/// Mask for the *live* RFLAGS image at a kernel entry/resume point. Saved user
/// frames keep DF/AC so iretq/sysretq restore them; only the executing kernel
/// image drops them alongside IOPL/NT/RF.
pub const RFLAGS_KERNEL_ENTRY_MASK: u64 = RFLAGS_SANITIZE_MASK & !(RFLAGS_DF | RFLAGS_AC);

// ── Thread states ──────────────────────────────────────────────────────────

/// Thread states.
///
/// Named after the scheduler branch's model, not after
/// `contract::ThreadState`, which has no `Sleeping`/`Faulted` and is owned by
/// the supervisor.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum ThreadState {
    /// On the runqueue, waiting for the CPU.
    Runnable = 0,
    /// Currently resident on this CPU.
    Running = 1,
    /// Parked on a wait object (an IPC port); not on the runqueue.
    Blocked = 2,
    /// Parked until its tick deadline expires; not on the runqueue.
    Sleeping = 3,
    /// Exited or killed; awaiting reap.
    Terminated = 4,
    /// Terminated by a fault or a kill with a negative code.
    Faulted = 5,
}

impl ThreadState {
    /// The lowercase name the test battery and `ps` print.
    pub fn name(self) -> &'static str {
        match self {
            ThreadState::Runnable => "runnable",
            ThreadState::Running => "running",
            ThreadState::Blocked => "blocked",
            ThreadState::Sleeping => "sleeping",
            ThreadState::Terminated => "terminated",
            ThreadState::Faulted => "faulted",
        }
    }

    /// True when the thread will never run again (it awaits a reap).
    pub fn is_dead(self) -> bool {
        matches!(self, ThreadState::Terminated | ThreadState::Faulted)
    }

    /// True when the thread is a candidate for the CPU: either resident or
    /// enqueued. `Blocked` and `Sleeping` threads are parked elsewhere and
    /// are put back on the queue by a wake, not by the round-robin.
    pub fn is_live(self) -> bool {
        matches!(self, ThreadState::Runnable | ThreadState::Running)
    }

    /// True when the thread's state implies it is on the runqueue.
    pub fn on_runqueue(self) -> bool {
        self == ThreadState::Runnable
    }
}

/// Scheduling priority class (`M1-2`).
///
/// Ordered from lowest (`BestEffort`) to highest (`Rt`):
/// - `Rt`: deterministic control / safety threads, eligible to run on isolated
///   RT cores and able to preempt lower classes mid-slice.
/// - `Normal`: default OS / bus services and existing callers.
/// - `BestEffort`: background AI inference and heavy CPU/cache consumers.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
#[repr(u8)]
pub enum SchedClass {
    BestEffort = 0,
    Normal = 1,
    Rt = 2,
}

impl SchedClass {
    /// True when this thread belongs to the real-time class (`SchedClass::Rt`).
    pub const fn is_rt(self) -> bool {
        matches!(self, SchedClass::Rt)
    }

    /// Short human-readable label for logs and diagnostics.
    pub const fn name(self) -> &'static str {
        match self {
            SchedClass::BestEffort => "best_effort",
            SchedClass::Normal => "normal",
            SchedClass::Rt => "rt",
        }
    }
}

/// True when `cpu` is permitted by `affinity` AND is not reserved strictly
/// for `Rt` threads against a lower-class thread.
pub const fn cpu_admits_class(
    affinity: u32,
    cpu: usize,
    class: SchedClass,
    rt_isolated_mask: u32,
) -> bool {
    if cpu >= 32 {
        return false;
    }
    let bit = 1u32 << cpu;
    if (affinity & bit) == 0 {
        return false;
    }
    if (rt_isolated_mask & bit) != 0 && !class.is_rt() {
        return false;
    }
    true
}

/// Why a state transition was refused.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TransitionError {
    /// The source state has no edge for this event.
    Illegal,
    /// The transition would put a dead thread back on the CPU.
    FromDead,
}

/// The events that move a thread between states.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Event {
    /// The scheduler picked it: `Runnable -> Running`.
    ScheduleIn,
    /// It came off the CPU voluntarily and keeps its place in the rotation:
    /// `Running -> Runnable`.
    Yield,
    /// It parked on a wait object: `Running -> Blocked`.
    Block,
    /// It parked until a deadline: `Running -> Sleeping`.
    Sleep,
    /// A peer or a timeout woke it: `Blocked | Sleeping -> Runnable`.
    Wake,
    /// It returned from its entry point: `Running -> Terminated`.
    Exit,
    /// A fault or a negative-code kill took it: `Running -> Faulted`.
    Fault,
    /// The timer took the CPU from it involuntarily: `Running -> Runnable`.
    ///
    /// Distinct from [`Event::Yield`] only in the counter it bumps; the
    /// *state* edge is the same, which is the point: a preempted thread is
    /// re-queued exactly like one that yielded, and the scheduler loop does
    /// not need to know which happened.
    Preempt,
}

/// Apply `event` to `state`, or say why it cannot be applied.
///
/// Centralising the table is what makes "a terminated thread is never
/// re-queued" a property of the model rather than a property of each caller.
pub fn transition(state: ThreadState, event: Event) -> Result<ThreadState, TransitionError> {
    if state.is_dead() {
        return Err(TransitionError::FromDead);
    }
    let next = match (state, event) {
        (ThreadState::Runnable, Event::ScheduleIn) => ThreadState::Running,
        (ThreadState::Running, Event::Yield | Event::Preempt) => ThreadState::Runnable,
        (ThreadState::Running, Event::Block) => ThreadState::Blocked,
        (ThreadState::Running, Event::Sleep) => ThreadState::Sleeping,
        (ThreadState::Running, Event::Exit) => ThreadState::Terminated,
        (ThreadState::Running, Event::Fault) => ThreadState::Faulted,
        (ThreadState::Blocked | ThreadState::Sleeping, Event::Wake) => ThreadState::Runnable,
        _ => return Err(TransitionError::Illegal),
    };
    Ok(next)
}

// ── Runqueue ───────────────────────────────────────────────────────────────

/// A fixed-capacity FIFO runqueue.
///
/// A ring buffer over thread ids, with no allocation and no duplicates: a
/// thread that is already queued is not enqueued again, because a duplicate
/// would hand it two turns per rotation and break both the fairness the
/// battery asserts and the `rq_len <= MAX_THREADS` bound the ring relies on.
///
/// Deterministic: the same sequence of pushes and pops always yields the same
/// schedule, which is what lets the QEMU battery assert exact counts.
#[derive(Clone, Copy, Debug)]
pub struct RunQueue {
    slots: [u16; MAX_THREADS],
    head: usize,
    len: usize,
}

impl RunQueue {
    /// An empty queue.
    pub const fn new() -> Self {
        RunQueue {
            slots: [0; MAX_THREADS],
            head: 0,
            len: 0,
        }
    }

    /// How many threads are queued.
    pub const fn len(&self) -> usize {
        self.len
    }

    /// True when nothing is runnable.
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// True when no further push can be accepted.
    pub const fn is_full(&self) -> bool {
        self.len >= MAX_THREADS
    }

    /// The tid at the front, without removing it.
    pub fn peek(&self) -> Option<u16> {
        if self.len == 0 {
            return None;
        }
        Some(self.slots[self.head])
    }

    /// The tid `index` positions ahead of the front.
    ///
    /// `nth(0)` is [`RunQueue::peek`]. This is the read-only view a fairness
    /// argument needs: "the thread behind the head" without disturbing it.
    pub fn nth(&self, index: usize) -> Option<u16> {
        if index >= self.len {
            return None;
        }
        Some(self.slots[(self.head + index) % MAX_THREADS])
    }

    /// True when `tid` is already queued.
    pub fn contains(&self, tid: u16) -> bool {
        (0..self.len).any(|i| self.slots[(self.head + i) % MAX_THREADS] == tid)
    }

    /// Append `tid` to the back. Returns false when the queue is full or the
    /// thread is already queued, i.e. the two conditions under which the
    /// scheduler's `runq_push` is a no-op.
    pub fn push(&mut self, tid: u16) -> bool {
        if self.is_full() || self.contains(tid) {
            return false;
        }
        let tail = (self.head + self.len) % MAX_THREADS;
        self.slots[tail] = tid;
        self.len += 1;
        true
    }

    /// Remove and return the front tid.
    pub fn pop(&mut self) -> Option<u16> {
        if self.len == 0 {
            return None;
        }
        let tid = self.slots[self.head];
        self.head = (self.head + 1) % MAX_THREADS;
        self.len -= 1;
        Some(tid)
    }

    /// Drop every occurrence of `tid`.
    ///
    /// Used when a thread is terminated while still queued: a dead tid left
    /// on the queue would be scheduled into a reaped slot. Returns how many
    /// entries were removed, which is 0 or 1 for a queue without duplicates.
    pub fn remove(&mut self, tid: u16) -> usize {
        let mut kept = [0u16; MAX_THREADS];
        let mut n = 0usize;
        for i in 0..self.len {
            let slot = self.slots[(self.head + i) % MAX_THREADS];
            if slot != tid {
                kept[n] = slot;
                n += 1;
            }
        }
        let removed = self.len - n;
        self.slots = kept;
        self.head = 0;
        self.len = n;
        removed
    }
}

impl Default for RunQueue {
    fn default() -> Self {
        RunQueue::new()
    }
}

// ── Slice accounting ───────────────────────────────────────────────────────

/// Ticks elapsed between `start` and `now`.
///
/// `wrapping_sub`, because the tick counter is free-running and a thread can
/// be descheduled across a wrap in principle; in practice the counter is
/// 64-bit and the wrap is unreachable, but the arithmetic must not be
/// *conditionally* correct.
pub const fn elapsed(start: u64, now: u64) -> u64 {
    now.wrapping_sub(start)
}

/// True when a thread scheduled in at `start_tick` has used up its slice.
///
/// This is the scheduler's slice-expiry *query* and nothing more: it says the
/// thread owes the CPU back, not that this is a legal moment to take it. The
/// guards live in [`preemption_allowed`], which is the only thing permitted
/// to act on the answer.
pub const fn slice_expired(start_tick: u64, now: u64) -> bool {
    elapsed(start_tick, now) >= SLICE_TICKS
}

/// True when a sleeper's deadline has passed at `now`.
pub const fn deadline_reached(wake_tick: u64, now: u64) -> bool {
    now >= wake_tick
}

/// Bill `delta` ticks to a thread's running total and report the new total.
///
/// Saturating, because a tick total is a statistic: a counter that wraps is
/// strictly worse than one that stops, and nothing in the scheduler branches
/// on it.
pub const fn bill(ticks: u64, delta: u64) -> u64 {
    ticks.saturating_add(delta)
}

/// Per-thread accounting the scheduler keeps across a switch.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct ThreadAccounting {
    /// Times scheduled in.
    pub sched_count: u64,
    /// Times descheduled, however it happened.
    pub switches: u64,
    /// Voluntary `SYS_YIELD`s.
    pub yields: u64,
    /// Timer ticks billed to this thread.
    pub ticks: u64,
    /// Tick stamp at the last schedule-in; the billing base.
    pub start_tick: u64,
    /// Times it held the CPU for a full slice or more between two voluntary
    /// points — the number preemption would have interrupted.
    pub slice_overruns: u64,
    /// Times the timer took the CPU away involuntarily.
    pub preemptions: u64,
    /// Times woken by a peer rather than by a timeout.
    pub wakeups: u64,
}

impl ThreadAccounting {
    /// Record a schedule-in at `now`: the thread becomes resident and its
    /// slice starts here.
    pub fn schedule_in(&mut self, now: u64) {
        self.sched_count = self.sched_count.saturating_add(1);
        self.start_tick = now;
    }

    /// Bill the ticks used since the last schedule-in and record the switch.
    ///
    /// Returns the number of ticks billed, so the caller can decide whether
    /// the thread overran its slice.
    pub fn schedule_out(&mut self, now: u64) -> u64 {
        let used = elapsed(self.start_tick, now);
        self.ticks = bill(self.ticks, used);
        self.switches = self.switches.saturating_add(1);
        if used >= SLICE_TICKS {
            self.slice_overruns = self.slice_overruns.saturating_add(1);
        }
        used
    }

    /// True when the thread has used up its slice as of `now`.
    pub fn expired(&self, now: u64) -> bool {
        slice_expired(self.start_tick, now)
    }
}

// ── Preemption guards ──────────────────────────────────────────────────────

/// Why a timer tick may not switch right now.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PreemptBlock {
    /// `CpuLocal::in_syscall` is set: the thread's resume state is the
    /// syscall frame on this CPU's syscall stack, not the IRQ frame on IST1,
    /// and the two live on different stacks. Defer to the syscall epilogue.
    InSyscallWindow,
    /// The delivery interrupted Ring 0. A Ring-0 delivery interrupted a
    /// *kernel* control path — the syscall window, an exception handler, the
    /// scheduler loop, or the entry stubs' return sequences — and in none of
    /// those is the thread's state fully described by the frame.
    FromKernel,
    /// The idle thread is current. It has no frame and is never re-queued;
    /// the scheduler loop *is* the idle thread.
    IdleCurrent,
    /// The thread is not resident: it has already yielded, blocked, slept,
    /// exited or faulted, so there is nothing to switch away from.
    NotRunning,
    /// The slice is not over; the thread keeps the CPU.
    SliceLeft,
}

/// The preemption decision, as a pure function of the interrupted state.
///
/// This is `proc::preempt_check`'s guard list, stated so it can be tested
/// without an interrupt. `Ok(())` means "switch"; each [`PreemptBlock`] names
/// the guard that said no, or the reason to defer instead.
///
/// The ordering is deliberate and is part of the contract:
///
/// 1. the syscall window is checked *first*, because that is the one guard
///    that produces a *deferral* rather than a drop, and the deferral has to
///    be recorded even when the slice has not expired;
/// 2. the privilege check comes before anything that reads the thread table,
///    so no thread state is consulted for a delivery that cannot switch
///    regardless;
/// 3. the slice query comes last, because it is the only guard that is a
///    policy rather than a correctness condition.
pub fn preemption_decision(
    in_syscall: bool,
    from_user: bool,
    current: u16,
    current_state: Option<ThreadState>,
    start_tick: u64,
    now: u64,
) -> Result<(), PreemptBlock> {
    preemption_decision_with_class(
        in_syscall,
        from_user,
        current,
        current_state,
        start_tick,
        now,
        false,
    )
}

/// Class-aware preemption decision (`M1-2`).
///
/// Enforces the identical correctness guard order as [`preemption_decision`],
/// but overrides [`PreemptBlock::SliceLeft`] when `higher_class_ready` is true
/// so an arriving higher-class thread does not wait a full `SLICE_TICKS`.
pub fn preemption_decision_with_class(
    in_syscall: bool,
    from_user: bool,
    current: u16,
    current_state: Option<ThreadState>,
    start_tick: u64,
    now: u64,
    higher_class_ready: bool,
) -> Result<(), PreemptBlock> {
    if in_syscall {
        return Err(PreemptBlock::InSyscallWindow);
    }
    if !from_user {
        return Err(PreemptBlock::FromKernel);
    }
    if current == IDLE_TID {
        return Err(PreemptBlock::IdleCurrent);
    }
    match current_state {
        None => return Err(PreemptBlock::NotRunning),
        Some(state) if state != ThreadState::Running => {
            return Err(PreemptBlock::NotRunning);
        }
        Some(_) => {}
    }
    if !higher_class_ready && !slice_expired(start_tick, now) {
        return Err(PreemptBlock::SliceLeft);
    }
    Ok(())
}

/// True when `highest_ready` contains a strictly higher [`SchedClass`] than
/// `current_class`.
pub const fn class_preempt_needed(
    current_class: SchedClass,
    highest_ready: Option<SchedClass>,
) -> bool {
    match highest_ready {
        Some(c) => (c as u8) > (current_class as u8),
        None => false,
    }
}

/// Class-aware version of [`switch_worthwhile`]: switches if any runnable peer
/// has at least `current_class` priority (lower-class queued work does not justify
/// preempting a running `Rt` thread) or if a leave is explicitly demanded.
pub const fn switch_worthwhile_for_class(
    current_class: SchedClass,
    highest_ready: Option<SchedClass>,
    demanded: bool,
) -> bool {
    let has_peer_or_higher = match highest_ready {
        Some(c) => (c as u8) >= (current_class as u8),
        None => false,
    };
    switch_worthwhile(has_peer_or_higher, demanded)
}

/// Whether the "is there anything else to run" guard may veto a switch.
///
/// The guard exists because a switch with an empty machine normally only
/// bounces: `finish_thread` puts the preempted thread back on a runqueue, and
/// the same CPU takes it straight off again. That is a reason to *avoid* a
/// pointless context switch — not a reason to refuse the one switch another CPU
/// is blocked waiting for.
///
/// `demanded` is "another CPU sent a reschedule request" — `terminate` raises
/// exactly one at the owner CPU when its kill target is resident there, and
/// `wait_kill_finalized` then polls. A thread that makes no syscall reaches a
/// scheduling point only through the timer, so when the kill target is also the
/// only runnable thread, honouring the request is the *only* way the kill can
/// complete. Refusing it there is what made remote termination of a lone hog
/// impossible.
///
/// The correctness guards are untouched by this: an unsafe frame, the syscall
/// window or a non-resident thread still refuse the switch, because
/// `preemption_decision` has already said `Ok(())` by the time this is asked.
pub const fn switch_worthwhile(has_other: bool, demanded: bool) -> bool {
    has_other || demanded
}

/// The syscall-epilogue half of a deferred preemption.
///
/// `InSyscallWindow` is the only guard that defers; this says whether the
/// request recorded by that deferral is still owed when the epilogue runs. It
/// is a separate predicate because the thread's state can change between the
/// deferral and the exit — it may have blocked or exited inside the very
/// syscall that is returning.
pub fn deferred_switch_allowed(
    pending: bool,
    current: u16,
    current_state: Option<ThreadState>,
) -> bool {
    if !pending {
        return false;
    }
    if current == IDLE_TID {
        return false;
    }
    matches!(current_state, Some(ThreadState::Running))
}

/// Sanitize a user-influenced RFLAGS before it can be handed back to Ring 3.
///
/// Drops IOPL, NT and RF. Both epilogues and the preemption path do this; the
/// mask lives here so a test can assert they agree.
pub const fn sanitize_rflags(rflags: u64) -> u64 {
    rflags & RFLAGS_SANITIZE_MASK
}

/// True when `addr` is a canonical userspace address under 4-level paging:
/// bits 63:47 must be zero.
///
/// Both the syscall return and the preemption path refuse to resume a thread
/// into a frame whose RIP or RSP fails this, because a non-canonical value
/// faults inside the kernel's own `iretq` rather than in the process.
pub const fn canonical_user(addr: u64) -> bool {
    addr >> 47 == 0
}

/// The number of whole pages `bytes` occupies, rounded up.
///
/// Sizing helper for the IST1 headroom argument: a handler that grows the
/// stack by `n` bytes costs `pages_needed(n)` pages, and the measurement that
/// justifies the current size is in `docs/interrupt-context-contract.md` §8.
pub const fn pages_needed(bytes: u64, page: u64) -> u64 {
    bytes.div_ceil(page)
}

/// Optional aggregate CPU reservation. The caller holds the scheduler lock.
/// A reservation has one owner at a time across all threads and CPUs. Moving
/// the ledger to a replacement worker preserves the entire charge history.
pub mod cpu_budget {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Limit {
        period: u64,
        quota: u64,
        mask: u32,
    }

    impl Limit {
        pub fn new(period: u64, quota: u64, mask: u64, eligible: u32) -> Option<Self> {
            let raw = u32::try_from(mask).ok()?;
            let mask = if raw == 0 { eligible } else { raw & eligible };
            if quota == 0 || quota > period || period > i64::MAX as u64 || mask == 0 {
                return None;
            }
            Some(Self { period, quota, mask })
        }

        pub const fn mask(self) -> u32 {
            self.mask
        }

        fn permits(self, cpu: usize) -> bool {
            cpu < 32 && self.mask & (1u32 << cpu) != 0
        }
    }

    /// Only exact, generation-qualified members of the caller's group.
    pub fn requested_thread(selector: u64, caller: u64, member: u64) -> bool {
        let target = if selector == 0 { caller } else { selector };
        let valid = |id: u64| id >> 32 != 0 && (id as u32) > 0 && (id as u32) < super::MAX_THREADS as u32;
        valid(caller) && valid(member) && member == target
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct Running {
        thread: u64,
        cpu: usize,
        local: u64,
        global: u64,
    }

    #[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
    pub struct Usage {
        pub dispatches: u64,
        pub charges: u64,
        pub cap_hits: u64,
        pub overruns: u64,
        pub elapsed: u64,
        pub charged: u64,
        pub periods: u64,
    }

    // Deliberately neither Clone nor Copy. There is only one ledger, even
    // between supervisor incarnations. Time in a previous period cannot be
    // reclaimed by calling the syscall again or changing CPU.
    #[derive(Debug, PartialEq, Eq)]
    pub struct Budget {
        limit: Limit,
        pinned: bool,
        phase: u64,
        debit: u128,
        active: Option<Running>,
        usage: Usage,
    }

    impl Budget {
        pub fn new(limit: Limit, pinned: bool, now: u64) -> Self {
            Self {
                limit,
                pinned,
                phase: now,
                debit: 0,
                active: None,
                usage: Usage::default(),
            }
        }

        pub const fn mask(&self) -> u32 {
            self.limit.mask
        }

        pub const fn pinned(&self) -> bool {
            self.pinned
        }

        pub const fn idle(&self) -> bool {
            self.active.is_none()
        }

        pub const fn usage(&self) -> Usage {
            self.usage
        }

        /// Keep original phase, outstanding debt and the live dispatch.
        pub fn tighten(&mut self, next: Limit, thread: u64) -> bool {
            if self.pinned
                || next.period != self.limit.period
                || next.quota > self.limit.quota
                || next.mask & !self.limit.mask != 0
                || self.active.is_none_or(|r| r.thread != thread)
            {
                return false;
            }
            self.limit = next;
            true
        }

        // Replenishment has a fixed phase. Subtract exactly one allowance
        // per elapsed period and discard unused credit. A delayed return can
        // incur multiple periods of debt. No per-tick loop on a long sleep.
        fn projected(&self, now: u64) -> Option<(u64, u128)> {
            let age = now.wrapping_sub(self.phase);
            if age > i64::MAX as u64 {
                return None;
            }
            let periods = age / self.limit.period;
            let paid = u128::from(periods) * u128::from(self.limit.quota);
            Some((periods, self.debit.saturating_sub(paid)))
        }

        pub fn remaining(&self, now: u64) -> u64 {
            if !self.idle() {
                return 0;
            }
            self.projected(now).map_or(0, |(_, debit)| {
                u128::from(self.limit.quota).saturating_sub(debit) as u64
            })
        }

        pub fn eligible(&self, cpu: usize, now: u64) -> bool {
            self.limit.permits(cpu) && self.remaining(now) != 0
        }

        pub fn start(&mut self, thread: u64, cpu: usize, local: u64, now: u64) -> bool {
            if !requested_thread(0, thread, thread) || !self.eligible(cpu, now) {
                return false;
            }
            let Some((periods, debit)) = self.projected(now) else {
                return false;
            };
            self.phase = self.phase.wrapping_add(periods * self.limit.period);
            self.debit = debit;
            self.usage.periods = self.usage.periods.saturating_add(periods);
            self.active = Some(Running { thread, cpu, local, global: now });
            self.usage.dispatches = self.usage.dispatches.saturating_add(1);
            true
        }

        /// Global time advances on CPU 0. A local timer may run ahead. Use
        /// the larger elapsed amount, including a delayed syscall return.
        pub fn due(&self, thread: u64, cpu: usize, local: u64, now: u64) -> bool {
            let Some(r) = self.active else { return true };
            let elapsed = local.wrapping_sub(r.local).max(now.wrapping_sub(r.global));
            r.thread != thread || cpu != r.cpu || !self.limit.permits(cpu)
                || now.wrapping_sub(self.phase) >= self.limit.period
                || self.debit.saturating_add(u128::from(elapsed)) >= u128::from(self.limit.quota)
        }

        pub fn finish(&mut self, thread: u64, cpu: usize, local: u64, now: u64) -> bool {
            let Some(r) = self.active else { return false };
            if r.thread != thread || r.cpu != cpu {
                return false;
            }
            let elapsed = local.wrapping_sub(r.local).max(now.wrapping_sub(r.global));
            if elapsed > i64::MAX as u64 || now.wrapping_sub(self.phase) > i64::MAX as u64 {
                return false;
            }
            let charge = elapsed.max(1);
            let cap = u128::from(self.limit.quota);
            let age = now.wrapping_sub(self.phase);
            let periods = age / self.limit.period;
            let until_edge = self.limit.period - r.global.wrapping_sub(self.phase);
            let remaining = cap.saturating_sub(self.debit) as u64;
            self.usage.elapsed = self.usage.elapsed.saturating_add(elapsed);
            self.usage.charged = self.usage.charged.saturating_add(charge);
            self.usage.charges = self.usage.charges.saturating_add(1);
            if charge >= remaining {
                self.usage.cap_hits = self.usage.cap_hits.saturating_add(1);
            }
            if charge > remaining.min(until_edge) {
                self.usage.overruns = self.usage.overruns.saturating_add(1);
            }
            if periods == 0 {
                self.debit = self.debit.saturating_add(u128::from(charge));
            } else {
                // Settle the first partial period before charging subsequent
                // full periods. Old unused allowance expires at that first
                // edge. Debt, in contrast, must survive every boundary.
                let period = self.limit.period;
                let first = self.debit.saturating_add(u128::from(until_edge));
                let full = u128::from(periods - 1) * u128::from(period - self.limit.quota);
                let tail = age % period;
                let extra = charge - now.wrapping_sub(r.global);
                self.debit = first.saturating_sub(cap)
                    .saturating_add(full)
                    .saturating_add(u128::from(tail))
                    .saturating_add(u128::from(extra));
                self.phase = now.wrapping_sub(tail);
                self.usage.periods = self.usage.periods.saturating_add(periods);
            }
            self.active = None;
            true
        }
    }
}
