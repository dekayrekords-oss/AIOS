//! Lock diagnostics core (Gate 5C part 2).
//!
//! The kernel's synchronization primitives were audited in
//! `docs/smp-lock-audit.md` and found correct-but-blind: they enforce mutual
//! exclusion but cannot say *who* holds a lock, *how long* it was held, or
//! *why* an acquisition is stuck. This module adds that instrumentation, plus
//! the two primitives the audit found unsound ([`Once`], [`AtomicCell`]),
//! rebuilt here so they can be host-tested.
//!
//! This module is written with **no `crate::` dependencies and no allocator**
//! — only `core` — for the same reason `sched_model` and `mm::audit` are: so
//! `xtask/src/sync_diag_tests.rs` can pull it in with
//! `#[path = "../../kernel/src/sync_diag.rs"] mod sync_diag;` and test the
//! same code the kernel runs on hardware.
//!
//! # Zero overhead in release
//!
//! [`DIAG`] is the master switch. It is true in debug builds (and when the
//! `AIOS_LOCK_DIAG` environment variable is set at build time), false
//! otherwise. Every hold-time counter, contention counter, recursion check,
//! sleep assertion, ownership stat and timeout in this module sits behind
//! `if DIAG` on a `const` bool, so in a plain release build the compiler folds
//! the timing/stat diagnostic path away and a [`DiagSpinLock`] is a bare
//! test-and-test-and-set spinlock. The diagnostic *fields* still exist in the
//! static (a few inert bytes); no instructions are spent on them.
//!
//! One part is deliberately **not** behind `DIAG`: lock-order enforcement
//! ([`ORDER_CHECK`]). The registry that names locks, the owner store on each
//! acquire/release, and the held-set walk that order-checking needs all run in
//! every build — the scheduler and shootdown locks are IRQ-safe spinlocks and
//! their ordering is a correctness invariant, not a timing diagnostic — and
//! keeping it live lets a guest test prove `[LOCK:ORDER]` on the acceptance
//! device itself. The per-acquisition order check adds a bounded walk of at
//! most [`MAX_TRACKED_LOCKS`] atomic loads and the one ownership store the walk
//! depends on (an atomic store/clear per protection section), which is the
//! same cost the order guarantee has always carried in the DIAG builds it is
//! now enforcing in every build.

#![allow(clippy::declare_interior_mutable_const)]
#![allow(dead_code)]

use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, AtomicU8, Ordering};

/// Master diagnostics switch.
///
/// True when `debug_assertions` is on, when the build was started with
/// `AIOS_LOCK_DIAG=1` in the environment (checked at *compile* time — this is
/// a `const`, not a runtime read), or when compiled into a test harness
/// (`cfg!(test)` — so the host suite always exercises the diagnostics even
/// under `cargo test --release`). False in a plain release build.
pub const DIAG: bool = cfg!(debug_assertions) || diag_env() || cfg!(test);

// Const fns cannot compare `&str` (str patterns and const `PartialEq` are
// unstable), so acceptance is spelled as an explicit byte comparison.
const fn bytes_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0;
    while i < a.len() {
        if a[i] != b[i] {
            return false;
        }
        i += 1;
    }
    true
}

const fn diag_env() -> bool {
    match option_env!("AIOS_LOCK_DIAG") {
        Some(v) => {
            let b = v.as_bytes();
            bytes_eq(b, b"1") || bytes_eq(b, b"true") || bytes_eq(b, b"on")
        }
        None => false,
    }
}

/// Identity of a CPU for ownership tracking. `percpu::MAX_CPUS` (16) bounds it.
pub type CpuId = u16;

/// "No CPU holds this lock".
pub const NO_CPU: CpuId = u16::MAX;

/// How many distinct locks the registry can name. The registry exists so a
/// timeout or a panic can say which locks the CPU held, not just that it held
/// one; 16 covers every lock class in `docs/lock-ordering.md` with slack.
pub const MAX_TRACKED_LOCKS: usize = 32;

/// Spin iterations a DIAG build tolerates before declaring a timeout.
///
/// A TCG-emulated CPU does ~10^7 simple loop iterations per second, so this
/// is roughly a tenth of a second of true spinning — far beyond any legitimate
/// critical section in the kernel (all of which are bounded and short).
pub const SPIN_TIMEOUT_ITERATIONS: u32 = 1_000_000;

/// Lock-order enforcement is a correctness invariant, not a timing diagnostic:
/// it runs in **every** build, `DIAG` or not. Cost is one bounded walk of the
/// registry (at most [`MAX_TRACKED_LOCKS`] atomic loads) per acquisition, plus
/// the always-on registry and the owner store the walk reads (one atomic
/// store/clear per critical section); the heavyweight accounting (hold-time,
/// contention, recursion, poison, sleep gate, timeouts) stays gated behind
/// [`DIAG`].
pub const ORDER_CHECK: bool = true;

// ── Per-lock diagnostics state ─────────────────────────────────────────────

/// What [`DiagState::check_acquire`] found.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AcquireCheck {
    /// The lock is free (or held by nobody): acquisition may proceed.
    Ok,
    /// The executing CPU already holds this lock: a recursive acquisition,
    /// which is a bug for every lock in this kernel.
    Recursive { owner: CpuId },
    /// The lock was poisoned by a previous fatal failure and must not be
    /// acquired again.
    Poisoned,
}

/// Snapshot of one lock's counters (reporting only).
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct LockStats {
    /// Successful acquisitions since boot.
    pub acquisitions: u64,
    /// Acquisitions that had to spin at least once (contention events).
    pub contended: u64,
    /// Total time the lock was held, in [`LockSource::now`] units.
    pub hold_time_total: u64,
    /// Longest single hold, in the same units.
    pub hold_time_max: u64,
}

/// Ownership, poison and statistics for one lock.
///
/// Every field is inert unless [`DIAG`] is true; [`DiagSpinLock`] drives this
/// structure through the `on_*`/`check_*` methods and skips them entirely in
/// release builds.
pub struct DiagState {
    /// CPU currently holding the lock, for ownership tracking and recursive
    /// acquisition detection.
    owner: AtomicU16,
    /// Tick (of [`LockSource::now`]) the current holder acquired at, for
    /// hold-time accounting.
    acquired_at: AtomicU64,
    /// Set by [`DiagState::poison`] after a fatal failure; further
    /// acquisitions refuse the lock.
    poisoned: AtomicBool,
    acquisitions: AtomicU64,
    contended: AtomicU64,
    hold_time_total: AtomicU64,
    hold_time_max: AtomicU64,
    /// Lock-order violations detected at this lock's acquisitions. Kept even
    /// in non-`DIAG` builds: order checking runs in every build (see
    /// [`ORDER_CHECK`]).
    order_violations: AtomicU64,
}

impl DiagState {
    /// A fresh, unlocked, unpoisoned state.
    pub const fn new() -> Self {
        DiagState {
            owner: AtomicU16::new(NO_CPU),
            acquired_at: AtomicU64::new(0),
            poisoned: AtomicBool::new(false),
            acquisitions: AtomicU64::new(0),
            contended: AtomicU64::new(0),
            hold_time_total: AtomicU64::new(0),
            hold_time_max: AtomicU64::new(0),
            order_violations: AtomicU64::new(0),
        }
    }

    /// Pre-acquisition check: may `cpu` take this lock?
    ///
    /// Pure — records nothing — so the caller decides what a violation means
    /// (fatal on target, assert in tests).
    pub fn check_acquire(&self, cpu: CpuId) -> AcquireCheck {
        if DIAG {
            if self.poisoned.load(Ordering::Acquire) {
                return AcquireCheck::Poisoned;
            }
            let owner = self.owner.load(Ordering::Acquire);
            if owner == cpu {
                return AcquireCheck::Recursive { owner };
            }
        }
        AcquireCheck::Ok
    }

    /// Record a successful, uncontended acquisition by `cpu` at `now`.
    ///
    /// The owner is recorded in every build: the always-on lock-order check
    /// reads the registry's held inventory through it, so the release build
    /// must actually see who holds what. The timing/stat counters stay behind
    /// [`DIAG`].
    pub fn on_acquire(&self, cpu: CpuId, now: u64) {
        self.owner.store(cpu, Ordering::Release);
        if DIAG {
            self.acquired_at.store(now, Ordering::Release);
            self.acquisitions.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Record that an acquisition attempt had to spin (contention).
    pub fn on_contention(&self) {
        if DIAG {
            self.contended.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Record release at `now`; returns the hold time of the release.
    ///
    /// The owner is cleared in every build (mirroring
    /// [`Self::on_acquire`]); the hold-time accounting stays behind [`DIAG`].
    pub fn on_release(&self, now: u64) -> u64 {
        self.owner.store(NO_CPU, Ordering::Release);
        if DIAG {
            let held = now.wrapping_sub(self.acquired_at.load(Ordering::Acquire));
            self.hold_time_total.fetch_add(held, Ordering::Relaxed);
            let mut prev = self.hold_time_max.load(Ordering::Relaxed);
            while held > prev {
                match self.hold_time_max.compare_exchange_weak(
                    prev,
                    held,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => break,
                    Err(seen) => prev = seen,
                }
            }
            held
        } else {
            0
        }
    }

    /// Who holds the lock right now (diagnostics/timeout reporting).
    pub fn owner(&self) -> CpuId {
        self.owner.load(Ordering::Acquire)
    }

    /// Mark the lock poisoned: a fatal failure occurred that leaves the
    /// protected data untrustworthy.
    ///
    /// After this, [`check_acquire`] returns [`AcquireCheck::Poisoned`] and a
    /// [`DiagSpinLock`] refuses acquisition. Poison survives release: the
    /// point is to stop *using* the data, not to stop *holding* the lock.
    /// [`DiagState::clear_poison`] is the only way out, for a caller that has
    /// re-established the invariant.
    pub fn poison(&self) {
        if DIAG {
            self.poisoned.store(true, Ordering::Release);
        }
    }

    /// Clear the poison flag. Only meaningful once the protected invariant
    /// has been re-established by the subsystem that owns the lock.
    pub fn clear_poison(&self) {
        if DIAG {
            self.poisoned.store(false, Ordering::Release);
        }
    }

    /// Whether the lock is poisoned.
    pub fn is_poisoned(&self) -> bool {
        self.poisoned.load(Ordering::Acquire)
    }

    /// Snapshot of the counters.
    pub fn stats(&self) -> LockStats {
        LockStats {
            acquisitions: self.acquisitions.load(Ordering::Relaxed),
            contended: self.contended.load(Ordering::Relaxed),
            hold_time_total: self.hold_time_total.load(Ordering::Relaxed),
            hold_time_max: self.hold_time_max.load(Ordering::Relaxed),
        }
    }

    /// Record that an acquisition of this lock violated the published lock
    /// order. Not gated by [`DIAG`]: order enforcement runs in every build, so
    /// the counter is live evidence a guest test can assert against.
    pub fn on_order_violation(&self) {
        self.order_violations.fetch_add(1, Ordering::Relaxed);
    }

    /// How many lock-order violations this lock's acquisitions produced.
    pub fn order_violations(&self) -> u64 {
        self.order_violations.load(Ordering::Relaxed)
    }
}

// ── Sleep gate: no sleeping while spinlocked ───────────────────────────────

/// Per-CPU count of spinlocks currently held by that CPU.
///
/// A "sleep" in this kernel is any path that gives the CPU up through the
/// scheduler (`sched_yield`, `sched_sleep`, `sched_block_on`): those paths
/// switch away while a caller further down the stack may still hold a
/// spinlock, which is a deadlock the moment another CPU tries to take it.
/// The gate makes that visible instead of silent.
///
/// Only DIAG builds track depth (release builds pay nothing).
pub struct SleepGate {
    depth: [AtomicU8; MAX_CPUS_LIMIT],
}

/// Upper bound on CPUs the sleep gate tracks (mirrors `percpu::MAX_CPUS`).
pub const MAX_CPUS_LIMIT: usize = 16;

impl SleepGate {
    /// A gate with every CPU at depth 0.
    pub const fn new() -> Self {
        SleepGate {
            depth: [const { AtomicU8::new(0) }; MAX_CPUS_LIMIT],
        }
    }

    /// Record that `cpu` took a spinlock.
    pub fn enter(&self, cpu: CpuId) {
        if DIAG {
            if let Some(d) = self.depth.get(cpu as usize) {
                // Saturate at 255 rather than wrap: a wrap would make an
                // over-nested CPU look like it may sleep.
                d.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |v| {
                    if v == u8::MAX {
                        None
                    } else {
                        Some(v + 1)
                    }
                })
                .ok();
            }
        }
    }

    /// Record that `cpu` released a spinlock.
    pub fn exit(&self, cpu: CpuId) {
        if DIAG {
            if let Some(d) = self.depth.get(cpu as usize) {
                d.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |v| {
                    if v == 0 {
                        None
                    } else {
                        Some(v - 1)
                    }
                })
                .ok();
            }
        }
    }

    /// May `cpu` give its CPU up? `Err(depth)` says how many spinlocks it
    /// still holds.
    pub fn check_may_sleep(&self, cpu: CpuId) -> Result<(), u8> {
        if DIAG {
            if let Some(d) = self.depth.get(cpu as usize) {
                let depth = d.load(Ordering::Relaxed);
                if depth != 0 {
                    return Err(depth);
                }
            }
        }
        Ok(())
    }

    /// One CPU's held-spinlock count (reporting).
    pub fn depth(&self, cpu: CpuId) -> u8 {
        self.depth
            .get(cpu as usize)
            .map(|d| d.load(Ordering::Relaxed))
            .unwrap_or(0)
    }
}

// ── Lock registry ──────────────────────────────────────────────────────────

/// A fixed-size registry of the kernel's named locks.
///
/// Registered lazily (first acquisition registers), because the locks are
/// statics and there is no init ordering guarantee among them. The registry
/// answers two questions the acceptance criteria ask: *which locks does this
/// CPU hold* (panic report) and *who holds this lock* (timeout report).
pub struct LockRegistry {
    slots: [RegisteredSlot; MAX_TRACKED_LOCKS],
    /// Sticky once registration cannot record another lock. Recovery treats
    /// the registry as a safety authority, so silent degradation is forbidden.
    overflow: AtomicBool,
}

/// One registry slot. The `state` pointer is the atomic claim; the non-null
/// `name_ptr` is published last, so a matching claimant waits for the name
/// before acquisition and readers never mistake a half-published slot for a
/// complete registry entry.
struct RegisteredSlot {
    name_ptr: AtomicWord,
    name_len: AtomicWord,
    state: AtomicWord,
}

/// A `usize`-sized word with atomic load/store, for the registry slots.
struct AtomicWord(AtomicU64);

impl AtomicWord {
    const fn zero() -> Self {
        AtomicWord(AtomicU64::new(0))
    }
    fn store(&self, v: usize) {
        self.0.store(v as u64, Ordering::Release);
    }
    fn load(&self) -> usize {
        self.0.load(Ordering::Acquire) as usize
    }
    fn compare_exchange(
        &self,
        current: usize,
        new: usize,
        success: Ordering,
        failure: Ordering,
    ) -> Result<usize, usize> {
        self.0
            .compare_exchange(current as u64, new as u64, success, failure)
            .map(|v| v as usize)
            .map_err(|v| v as usize)
    }
}

impl LockRegistry {
    /// An empty registry.
    pub const fn new() -> Self {
        LockRegistry {
            slots: [const {
                RegisteredSlot {
                    name_ptr: AtomicWord::zero(),
                    name_len: AtomicWord::zero(),
                    state: AtomicWord::zero(),
                }
            }; MAX_TRACKED_LOCKS],
            overflow: AtomicBool::new(false),
        }
    }

    /// Register `name`/`state` if not already present. Idempotent: the same
    /// lock registered twice is the same entry.
    ///
    /// Runs in every build, not just [`DIAG`] ones: the registry feeds the
    /// always-on order check ([`ORDER_CHECK`]) and the non-returning-exit held
    /// inventory. A CAS on each slot's `state` pointer gives concurrent first
    /// registrations one winner; the non-null name pointer is published last.
    /// Returns `false` after sticky capacity exhaustion so acquisition can fail
    /// loudly.
    pub fn register(&self, name: &'static str, state: &'static DiagState) -> bool {
        assert!(name.len() != 0, "diagnostic lock name must not be empty");
        if self.overflow.load(Ordering::Acquire) {
            return false;
        }
        let ptr = state as *const DiagState as usize;
        for (i, slot) in self.slots.iter().enumerate() {
            match slot
                .state
                .compare_exchange(0, ptr, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => {
                    slot.name_len.store(name.len());
                    slot.name_ptr.store(name.as_ptr() as usize);
                    return true;
                }
                Err(existing) if existing == ptr => {
                    // Another CPU won this state's slot and is publishing it.
                    // Acquisition must not proceed until the name is visible.
                    while self.name_in_slot(i).is_none() {
                        core::hint::spin_loop();
                    }
                    return true;
                }
                Err(_) => {}
            }
        }
        self.overflow.store(true, Ordering::Release);
        false
    }

    fn find(&self, state: &DiagState) -> Option<&'static str> {
        let ptr = state as *const DiagState as usize;
        for (i, slot) in self.slots.iter().enumerate() {
            if slot.state.load() == ptr {
                while self.name_in_slot(i).is_none() {
                    core::hint::spin_loop();
                }
                return self.name_in_slot(i);
            }
        }
        None
    }

    /// Rebuild slot `i`'s name. `None` while the slot is mid-publication.
    fn name_in_slot(&self, i: usize) -> Option<&'static str> {
        let ptr = self.slots[i].name_ptr.load();
        let len = self.slots[i].name_len.load();
        if ptr == 0 || len == 0 {
            return None;
        }
        // SAFETY: the pointer/length pair was stored from a `&'static str`
        // and is never overwritten (registration is idempotent, and a slot is
        // only ever filled once).
        Some(unsafe {
            core::str::from_utf8_unchecked(core::slice::from_raw_parts(ptr as *const u8, len))
        })
    }

    /// The name this lock was registered under, or `None`.
    pub fn name_of(&self, state: &DiagState) -> Option<&'static str> {
        if DIAG {
            self.find(state)
        } else {
            None
        }
    }

    /// Call `f(name, state)` for every registered lock held by `cpu`.
    ///
    /// Not gated by [`DIAG`]: the acquisition-path order check needs the
    /// held inventory in every build.
    pub fn for_each_held_by(&self, cpu: CpuId, mut f: impl FnMut(&'static str, &DiagState)) {
        for (i, slot) in self.slots.iter().enumerate() {
            let state = slot.state.load();
            let Some(name) = self.name_in_slot(i) else {
                continue;
            };
            if state == 0 {
                continue;
            }
            // SAFETY: stored from a `&'static DiagState` and never cleared.
            let state: &DiagState = unsafe { &*(state as *const DiagState) };
            // An unheld (or never-yet-acquired) lock stores NO_CPU, which is
            // the same value as CpuId::MAX. A CPU id can never legitimately be
            // the sentinel, so seeing that value means "nobody holds this",
            // not "the sentinel holds it" — walking the registry from a CPU
            // whose own id is unresolved (CpuId::MAX, e.g. early boot before
            // per-CPU state is live, or a misrouted this_cpu_id) must not
            // mistake every stale owner for a held lock.
            if state.owner() == cpu && state.owner() != NO_CPU {
                f(name, state);
            }
        }
    }

    /// Number of fully published registry entries (reporting/tests).
    pub fn len(&self) -> usize {
        self.slots
            .iter()
            .filter(|slot| slot.state.load() != 0 && slot.name_ptr.load() != 0)
            .count()
    }

    /// Whether registration ever exhausted the fixed capacity.
    pub fn overflowed(&self) -> bool {
        self.overflow.load(Ordering::Acquire)
    }

    /// Poison every registered lock held by `cpu`.
    ///
    /// Called from the panic path: the panicking CPU may die holding locks,
    /// and everything it protected is now untrustworthy.
    pub fn poison_all_held_by(&self, cpu: CpuId) {
        self.for_each_held_by(cpu, |_, state| state.poison());
    }
}

// ── The clock/cpu/fatal source ─────────────────────────────────────────────

/// The environment a [`DiagSpinLock`] runs in: where time, CPU identity and
/// fatal-failure handling come from. Implemented by the kernel (TSC, percpu,
/// panic) and by the host tests (fake clock, fake cpu, panic).
pub trait LockSource {
    /// Monotonic tick for hold-time accounting. Any unit; must not go
    /// backwards (TSC on target, a counter in tests).
    fn now() -> u64;
    /// Identity of the executing CPU.
    fn cpu() -> CpuId;
    /// Report a fatal lock failure. Must not return.
    fn fatal(failure: FatalFailure<'_>) -> !;

    /// Mask interrupts on the executing CPU for the duration of an
    /// IRQ-safe guard ([`IrqDiagSpinLock`]), returning an opaque token for
    /// [`LockSource::irq_restore`].
    ///
    /// Called *before* any diagnostic touch or spin, so an interrupt that
    /// wants this lock (the timer wants the scheduler lock) cannot land
    /// between the ownership check and the acquisition. The default is a
    /// no-op, which keeps a host `LockSource` — it runs no interrupts —
    /// unaware of the kernel's `cli`/restore.
    fn irq_mask() -> u64 {
        0
    }

    /// Undo [`LockSource::irq_mask`], restoring the caller's saved interrupt
    /// flag. Never a blanket `sti`.
    fn irq_restore(_flags: u64) {}

    /// A lock-order violation was detected at the moment of acquisition.
    ///
    /// Non-fatal by design: the offending critical sections are allowed to
    /// run so the machine keeps working, and the printed marker plus the
    /// acquiring lock's [`DiagState::order_violations`] counter are the
    /// record. The kernel prints the parseable `[LOCK:ORDER]` line; a test
    /// source traces or counts it. Default no-op.
    fn report_order_violation(_violation: OrderViolation<'_>) {}
}

/// What went wrong with a lock acquisition. Structured rather than
/// pre-formatted so each `LockSource` can report with whatever output
/// machinery it has (the kernel has `kprintln!`, the host tests `panic!`).
#[derive(Clone, Copy, Debug)]
pub enum FatalFailure<'a> {
    /// The executing CPU tried to take a lock it already holds.
    Recursive { lock: &'a str, owner: CpuId },
    /// Somebody tried to use a lock whose data was poisoned by an earlier
    /// fatal failure.
    Poisoned { lock: &'a str },
    /// An acquisition spun past [`SPIN_TIMEOUT_ITERATIONS`]. The acceptance
    /// criterion behind this one: *lock diagnostics identify the owner on
    /// timeout*.
    Timeout { lock: &'a str, owner: CpuId },
    /// The fixed registry cannot record another lock, so its held inventory
    /// would be incomplete and cannot safely authorize exception recovery.
    RegistryOverflow { capacity: usize },
}

// ── Lock-order enforcement ─────────────────────────────────────────────────

/// Detect a lock-order violation at the acquisition of `name`-ed lock by the
/// executing CPU, *before* the lock is recorded as held.
///
/// Runs on every acquisition in every build ([`ORDER_CHECK`]) by
/// [`DiagSpinLock`] and [`IrqDiagSpinLock`]. The held set is read from the
/// registry (the always-on name + owner inventory), checked against the
/// published [`LOCK_CLASSES`] table by [`check_lock_order`]; a violation is
/// counted against the acquiring lock and reported through
/// [`LockSource::report_order_violation`] (the kernel prints the
/// `[LOCK:ORDER]` marker).
fn check_order_for<S: LockSource>(name: &'static str, diag: &DiagState) {
    if !ORDER_CHECK {
        return;
    }
    let cpu = S::cpu();
    // CpuId::MAX is the NO_CPU sentinel (that is also what a misrouted
    // `this_cpu_id` maps to); no registered lock is ever owned by it, so the
    // walk naturally degrades to "nothing held" and cannot misfire.
    let mut names: [&'static str; MAX_TRACKED_LOCKS] = [""; MAX_TRACKED_LOCKS];
    let mut n = 0usize;
    REGISTRY.for_each_held_by(cpu, |held, _| {
        if n < names.len() {
            names[n] = held;
            n += 1;
        }
    });
    if let OrderCheck::Violation(v) = check_lock_order(name, &names[..n]) {
        diag.on_order_violation();
        S::report_order_violation(v);
    }
}

// ── The lock ───────────────────────────────────────────────────────────────

/// A test-and-test-and-set spinlock with the full diagnostics suite.
///
/// In a release build without `AIOS_LOCK_DIAG` this compiles to the same
/// TTAS loop as `sync::SpinLock` — every diagnostic is behind `if DIAG`.
///
/// Not IRQ-safe by itself: a lock shared with an interrupt handler must be
/// the interrupt-masking [`IrqDiagSpinLock`]. This type is for
/// task-context-only data (registries, audit rings), which is most of what
/// the audit found unprotected.
pub struct DiagSpinLock<T, S: LockSource> {
    locked: AtomicBool,
    data: UnsafeCell<T>,
    diag: DiagState,
    name: &'static str,
    _source: core::marker::PhantomData<fn() -> S>,
}

// SAFETY: the lock provides exclusive access to `data` across CPUs, exactly
// like `sync::SpinLock`. `S` contributes no data.
unsafe impl<T: Send, S: LockSource> Sync for DiagSpinLock<T, S> {}
unsafe impl<T: Send, S: LockSource> Send for DiagSpinLock<T, S> {}

impl<T, S: LockSource> DiagSpinLock<T, S> {
    /// A new lock named for diagnostics, protecting `val`.
    pub const fn new_named(name: &'static str, val: T) -> Self {
        assert!(name.len() != 0, "diagnostic lock name must not be empty");
        DiagSpinLock {
            locked: AtomicBool::new(false),
            data: UnsafeCell::new(val),
            diag: DiagState::new(),
            name,
            _source: core::marker::PhantomData,
        }
    }

    /// This lock's diagnostics state (reporting, tests).
    pub fn diag(&self) -> &DiagState {
        &self.diag
    }

    /// This lock's name.
    pub fn name(&self) -> &'static str {
        self.name
    }

    /// Acquire, spinning until available.
    ///
    /// Under DIAG: refuses a poisoned lock, detects recursive acquisition,
    /// counts contention, records ownership and acquisition time, and after
    /// [`SPIN_TIMEOUT_ITERATIONS`] spins reports the owner and fails.
    pub fn lock(&self) -> DiagSpinLockGuard<'_, T, S> {
        // Unconditional: the registry feeds the always-on order check.
        self.registry_register();
        if DIAG {
            // Skipped for an unresolvable CPU id, whose `CpuId::MAX` doubles
            // as the `NO_CPU` sentinel and would otherwise look like a
            // re-acquire (a fresh lock's owner also starts at `NO_CPU`) --
            // the same guard `IrqDiagSpinLock::lock` already has, and for
            // the identical reason. Confirmed missing here by a real,
            // 100%-reproducible boot hang: the first-ever acquisition of
            // `pmm.frames` during early boot, before `smp::this_cpu_id()`
            // resolves, made `check_acquire` compare `NO_CPU == NO_CPU` and
            // report a false `[LOCK:FATAL] recursive lock=pmm.frames
            // owner=65535` (65535 = `CpuId::MAX`/`NO_CPU`), halting the
            // kernel on every boot under `AIOS_LOCK_DIAG=1`. Invisible
            // before because plain release builds compile recursion
            // checking out entirely and no host test constructs this exact
            // kernel static in this exact early-boot code path.
            let cpu = S::cpu();
            if cpu != CpuId::MAX {
                match self.diag.check_acquire(cpu) {
                    AcquireCheck::Ok => {}
                    AcquireCheck::Recursive { owner } => S::fatal(FatalFailure::Recursive {
                        lock: self.name,
                        owner,
                    }),
                    AcquireCheck::Poisoned => S::fatal(FatalFailure::Poisoned { lock: self.name }),
                }
            }
        }
        let mut spins: u32 = 0;
        loop {
            while self.locked.load(Ordering::Relaxed) {
                core::hint::spin_loop();
                if DIAG {
                    spins = spins.wrapping_add(1);
                    if spins == SPIN_TIMEOUT_ITERATIONS {
                        let owner = self.diag.owner();
                        S::fatal(FatalFailure::Timeout {
                            lock: self.name,
                            owner,
                        });
                    }
                }
            }
            if self
                .locked
                .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
            {
                // Before the diagnostics record this lock as held: the held
                // set the check looks at must not include the lock being taken.
                check_order_for::<S>(self.name, &self.diag);
                if DIAG {
                    if spins != 0 {
                        self.diag.on_contention();
                    }
                    SLEEP_GATE.enter(S::cpu());
                }
                // Ownership is recorded in every build (the order check reads
                // the held inventory through it); the stats stay behind DIAG.
                self.diag.on_acquire(S::cpu(), S::now());
                return DiagSpinLockGuard { lock: self };
            }
        }
    }

    /// Try to acquire without spinning. `None` when held (or, under DIAG,
    /// when poisoned — a poisoned lock refuses even a try).
    pub fn try_lock(&self) -> Option<DiagSpinLockGuard<'_, T, S>> {
        // Unconditional: the registry feeds the always-on order check.
        self.registry_register();
        if DIAG {
            // Same NO_CPU/CpuId::MAX guard as `lock()` above -- see its
            // comment for the real, reproduced boot hang this closes.
            let cpu = S::cpu();
            if cpu != CpuId::MAX {
                match self.diag.check_acquire(cpu) {
                    AcquireCheck::Ok => {}
                    AcquireCheck::Recursive { owner } => S::fatal(FatalFailure::Recursive {
                        lock: self.name,
                        owner,
                    }),
                    AcquireCheck::Poisoned => return None,
                }
            }
        }
        if self
            .locked
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
        {
            // Before the diagnostics record this lock as held (see `lock()`).
            check_order_for::<S>(self.name, &self.diag);
            if DIAG {
                SLEEP_GATE.enter(S::cpu());
            }
            self.diag.on_acquire(S::cpu(), S::now());
            Some(DiagSpinLockGuard { lock: self })
        } else {
            if DIAG {
                self.diag.on_contention();
            }
            None
        }
    }

    /// The global sleep gate (one per kernel, not per lock).
    pub fn sleep_gate() -> &'static SleepGate {
        &SLEEP_GATE
    }

    /// The global lock registry.
    pub fn registry() -> &'static LockRegistry {
        &REGISTRY
    }

    fn registry_register(&self) {
        // SAFETY: `self.diag` lives in a `static` (all lock instances are
        // statics); the registry stores the reference for the kernel lifetime.
        // The cast through raw pointers keeps the reference `&'static`.
        let state: &'static DiagState = unsafe { &*(&self.diag as *const DiagState) };
        if !REGISTRY.register(self.name, state) {
            S::fatal(FatalFailure::RegistryOverflow {
                capacity: MAX_TRACKED_LOCKS,
            });
        }
    }
}

/// Guard for [`DiagSpinLock`].
pub struct DiagSpinLockGuard<'a, T, S: LockSource> {
    lock: &'a DiagSpinLock<T, S>,
}

impl<T, S: LockSource> Drop for DiagSpinLockGuard<'_, T, S> {
    fn drop(&mut self) {
        self.lock.diag.on_release(S::now());
        if DIAG {
            SLEEP_GATE.exit(S::cpu());
        }
        self.lock.locked.store(false, Ordering::Release);
    }
}

impl<T, S: LockSource> core::ops::Deref for DiagSpinLockGuard<'_, T, S> {
    type Target = T;
    fn deref(&self) -> &T {
        // SAFETY: the lock guarantees exclusive access.
        unsafe { &*self.lock.data.get() }
    }
}

impl<T, S: LockSource> core::ops::DerefMut for DiagSpinLockGuard<'_, T, S> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: the lock guarantees exclusive access.
        unsafe { &mut *self.lock.data.get() }
    }
}

/// The kernel-wide sleep gate.
static SLEEP_GATE: SleepGate = SleepGate::new();

/// The kernel-wide lock registry.
static REGISTRY: LockRegistry = LockRegistry::new();

// ── IRQ-safe diagnostics lock ──────────────────────────────────────────────

/// A test-and-test-and-set spinlock with the full diagnostics suite *and*
/// interrupt masking.
///
/// Same core as [`DiagSpinLock`] — ownership, recursion, poison, contention,
/// timeout, hold-time, sleep gate, registry and the always-on order check —
/// plus `cli`/`restore` for the guard's lifetime via
/// [`LockSource::irq_mask`]/[`LockSource::irq_restore`]. This is the "bring
/// the two blind IRQ-safe locks under the same diagnostics" step: production
/// instances are `sched.runq` (the scheduler lock, `proc::SCHED_LOCK`) and
/// `sched.shootdown` (the TLB-shootdown model lock). Like
/// [`DiagSpinLock`], in a DIAG-less release build every accounting/ownership
/// path folds away and what remains is a bare TTAS spinlock with interrupts
/// masked (plus the per-acquisition order check).
pub struct IrqDiagSpinLock<T, S: LockSource> {
    locked: AtomicBool,
    data: UnsafeCell<T>,
    diag: DiagState,
    name: &'static str,
    _source: core::marker::PhantomData<fn() -> S>,
}

/// Result of releasing a lock whose Rust guard was abandoned by a
/// non-returning exception path.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AbandonedRelease {
    /// The owner-confirmed lock was released without restoring interrupt flags.
    Released,
    /// The lock is already unlocked and has no stale owner.
    NotHeld,
    /// Another CPU owns the locked lock.
    NotOwner,
    /// The locked/owner pair is inconsistent (including unresolved CPU id).
    Inconsistent,
    /// The protected state was poisoned and must not be reused.
    Poisoned,
    /// The owner reports an active mutation, so unlocking is unsafe.
    Busy,
}

// SAFETY: the lock provides exclusive access to `data` across CPUs, exactly
// like the removed `scheduler::IrqSpinLock` did. `S` contributes no data.
unsafe impl<T: Send, S: LockSource> Sync for IrqDiagSpinLock<T, S> {}
unsafe impl<T: Send, S: LockSource> Send for IrqDiagSpinLock<T, S> {}

impl<T, S: LockSource> IrqDiagSpinLock<T, S> {
    /// A new IRQ-masking lock named for diagnostics, protecting `val`.
    pub const fn new_named(name: &'static str, val: T) -> Self {
        assert!(name.len() != 0, "diagnostic lock name must not be empty");
        IrqDiagSpinLock {
            locked: AtomicBool::new(false),
            data: UnsafeCell::new(val),
            diag: DiagState::new(),
            name,
            _source: core::marker::PhantomData,
        }
    }

    /// This lock's diagnostics state (reporting, tests).
    pub fn diag(&self) -> &DiagState {
        &self.diag
    }

    /// This lock's name.
    pub fn name(&self) -> &'static str {
        self.name
    }

    /// The global sleep gate (one per kernel, shared with [`DiagSpinLock`]).
    pub fn sleep_gate() -> &'static SleepGate {
        &SLEEP_GATE
    }

    /// Release an owner-confirmed lock after its guard was abandoned by a
    /// non-returning exception path.
    ///
    /// This is intentionally not a general unlock API. It performs the
    /// diagnostic half of a normal drop and publishes `locked = false`, but
    /// **does not restore interrupt flags**: the abandoned guard's saved flags
    /// are unavailable, and exception recovery deliberately continues with IF
    /// clear.
    ///
    /// # Safety
    /// The caller must prove that the protected state is quiescent, the
    /// original guard will never resume or drop, `expected_cpu` is the current
    /// owner, and publishing `locked = false` cannot expose half-mutated state.
    pub(crate) unsafe fn release_abandoned(&self, expected_cpu: CpuId) -> AbandonedRelease {
        if expected_cpu == NO_CPU {
            return AbandonedRelease::Inconsistent;
        }
        if !self.locked.load(Ordering::Acquire) {
            return if self.diag.owner() == NO_CPU {
                AbandonedRelease::NotHeld
            } else {
                AbandonedRelease::Inconsistent
            };
        }
        let owner = self.diag.owner();
        if owner == NO_CPU {
            return AbandonedRelease::Inconsistent;
        }
        if owner != expected_cpu {
            return AbandonedRelease::NotOwner;
        }
        if self.diag.is_poisoned() {
            return AbandonedRelease::Poisoned;
        }

        self.diag.on_release(S::now());
        if DIAG {
            SLEEP_GATE.exit(expected_cpu);
        }
        self.locked.store(false, Ordering::Release);
        AbandonedRelease::Released
    }

    /// Acquire, spinning until available, with this CPU's interrupts masked
    /// for the guard's lifetime.
    ///
    /// IRQs are masked *first*, before the registry and the recursion check:
    /// an interrupt that wants this lock back (the timer wants `sched.runq`)
    /// cannot land between the ownership check and the acquisition. Under
    /// DIAG, additionally refuses a poisoned lock, detects recursive
    /// acquisition (skipped for an unresolvable CPU id, whose `CpuId::MAX`
    /// doubles as the `NO_CPU` sentinel and would otherwise look like a
    /// re-acquire), counts contention, records ownership, and after
    /// [`SPIN_TIMEOUT_ITERATIONS`] spins reports the owner and fails.
    pub fn lock(&self) -> IrqDiagSpinLockGuard<'_, T, S> {
        let flags = S::irq_mask();
        // Unconditional: the registry feeds the always-on order check.
        self.registry_register();
        if DIAG {
            let cpu = S::cpu();
            if cpu != CpuId::MAX {
                match self.diag.check_acquire(cpu) {
                    AcquireCheck::Ok => {}
                    AcquireCheck::Recursive { owner } => S::fatal(FatalFailure::Recursive {
                        lock: self.name,
                        owner,
                    }),
                    AcquireCheck::Poisoned => S::fatal(FatalFailure::Poisoned { lock: self.name }),
                }
            }
        }
        let mut spins: u32 = 0;
        loop {
            while self.locked.load(Ordering::Relaxed) {
                core::hint::spin_loop();
                if DIAG {
                    spins = spins.wrapping_add(1);
                    if spins == SPIN_TIMEOUT_ITERATIONS {
                        let owner = self.diag.owner();
                        S::fatal(FatalFailure::Timeout {
                            lock: self.name,
                            owner,
                        });
                    }
                }
            }
            if self
                .locked
                .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
            {
                // Before the diagnostics record this lock as held (see
                // `DiagSpinLock::lock`).
                check_order_for::<S>(self.name, &self.diag);
                if DIAG {
                    if spins != 0 {
                        self.diag.on_contention();
                    }
                    SLEEP_GATE.enter(S::cpu());
                }
                // Ownership is recorded in every build (the order check reads
                // the held inventory through it); the stats stay behind DIAG.
                self.diag.on_acquire(S::cpu(), S::now());
                return IrqDiagSpinLockGuard { lock: self, flags };
            }
        }
    }

    fn registry_register(&self) {
        // SAFETY: `self.diag` lives in a `static` (all lock instances are
        // statics); the registry stores the reference for the kernel lifetime.
        // The cast through raw pointers keeps the reference `&'static`.
        let state: &'static DiagState = unsafe { &*(&self.diag as *const DiagState) };
        if !REGISTRY.register(self.name, state) {
            S::fatal(FatalFailure::RegistryOverflow {
                capacity: MAX_TRACKED_LOCKS,
            });
        }
    }
}

/// Guard for [`IrqDiagSpinLock`]. Restores the saved interrupt flags on drop.
pub struct IrqDiagSpinLockGuard<'a, T, S: LockSource> {
    lock: &'a IrqDiagSpinLock<T, S>,
    flags: u64,
}

impl<T, S: LockSource> Drop for IrqDiagSpinLockGuard<'_, T, S> {
    fn drop(&mut self) {
        self.lock.diag.on_release(S::now());
        if DIAG {
            SLEEP_GATE.exit(S::cpu());
        }
        self.lock.locked.store(false, Ordering::Release);
        S::irq_restore(self.flags);
    }
}

impl<T, S: LockSource> core::ops::Deref for IrqDiagSpinLockGuard<'_, T, S> {
    type Target = T;
    fn deref(&self) -> &T {
        // SAFETY: the lock guarantees exclusive access.
        unsafe { &*self.lock.data.get() }
    }
}

impl<T, S: LockSource> core::ops::DerefMut for IrqDiagSpinLockGuard<'_, T, S> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: the lock guarantees exclusive access.
        unsafe { &mut *self.lock.data.get() }
    }
}

// ── `Once`, fixed ──────────────────────────────────────────────────────────
//
// The audit (docs/smp-lock-audit.md, finding F2) found `sync::Once` was not
// once: two CPUs could both observe `done == false` and both run the
// initializer. The version below is the standard UNINIT/RUNNING/DONE state
// machine, spun on RUNNING, and lives here so it can be host-tested.

/// Call `f` exactly once across all CPUs.
pub struct Once {
    state: AtomicU8,
}

const ONCE_UNINIT: u8 = 0;
const ONCE_RUNNING: u8 = 1;
const ONCE_DONE: u8 = 2;

impl Once {
    /// A `Once` that has not run.
    pub const fn new() -> Self {
        Once {
            state: AtomicU8::new(ONCE_UNINIT),
        }
    }

    /// Whether [`Once::call_once`] has completed.
    pub fn is_done(&self) -> bool {
        self.state.load(Ordering::Acquire) == ONCE_DONE
    }

    /// Run `f` exactly once across all CPUs.
    ///
    /// The first caller runs `f`; concurrent callers spin until it completes.
    /// A panic inside `f` would leave the state RUNNING forever (the kernel
    /// does not unwind), which is the honest outcome: a half-initialized
    /// singleton must not be re-initialized by the next passer-by.
    pub fn call_once<F: FnOnce()>(&self, f: F) {
        match self.state.load(Ordering::Acquire) {
            ONCE_DONE => return,
            ONCE_UNINIT
                if self
                    .state
                    .compare_exchange(
                        ONCE_UNINIT,
                        ONCE_RUNNING,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    )
                    .is_ok() =>
            {
                f();
                self.state.store(ONCE_DONE, Ordering::Release);
                return;
            }
            _ => {}
        }
        // Somebody else is running the initializer; wait for completion.
        while self.state.load(Ordering::Acquire) != ONCE_DONE {
            core::hint::spin_loop();
        }
    }
}

// SAFETY: `Once` has no data; `call_once` synchronizes via its state machine.
unsafe impl Sync for Once {}

// ── `AtomicCell`, fixed ────────────────────────────────────────────────────
//
// The audit (finding F3) found `sync::AtomicCell` unsound for types larger
// than a word: `read_volatile`/`write_volatile` do not prevent tearing on
// multi-word types. The version below restricts itself to types whose size
// is 1, 2, 4 or 8 bytes, where a volatile access *is* atomic on x86, and
// const-asserts the restriction so a too-large type fails to compile rather
// than tearing.

/// A lock-free cell for `Copy` types of at most one machine word.
///
/// Types larger than 8 bytes (or misaligned ones) are rejected at compile
/// time: they would need a lock, and pretending volatility is atomicity is
/// the bug this type used to have.
pub struct AtomicCell<T: Copy> {
    storage: UnsafeCell<T>,
    _assert_word_sized: [u8; 0],
}

// SAFETY: `T` is `Copy` and restricted (see `AtomicCell::new`'s const assert)
// to sizes where the volatile accesses below are single atomic-width
// accesses on x86, so there is no tearing.
unsafe impl<T: Copy> Sync for AtomicCell<T> {}

impl<T: Copy> AtomicCell<T> {
    /// A cell holding `val`.
    ///
    /// # Panics (at compile time)
    ///
    /// Rejects `T` bigger than 8 bytes or with alignment above 8.
    pub const fn new(val: T) -> Self {
        let ok = core::mem::size_of::<T>() <= 8 && core::mem::align_of::<T>() <= 8;
        assert!(ok, "AtomicCell: T must be at most one machine word");
        AtomicCell {
            storage: UnsafeCell::new(val),
            _assert_word_sized: [],
        }
    }

    /// Load the value (single atomic-width volatile read).
    pub fn load(&self) -> T {
        // SAFETY: word-sized volatile read; no concurrent writer can tear it.
        unsafe { core::ptr::read_volatile(self.storage.get()) }
    }

    /// Store the value (single atomic-width volatile write).
    pub fn store(&self, val: T) {
        // SAFETY: word-sized volatile write; no concurrent reader can tear it.
        unsafe { core::ptr::write_volatile(self.storage.get(), val) }
    }
}

// ── Lock-order table ───────────────────────────────────────────────────────
//
// The published hierarchy is docs/lock-ordering.md; this table is its
// machine-checkable mirror so the host tests can pin rank numbers the doc
// states in prose. Rank 0 is the *outermost* class (acquired first), higher
// ranks nest inside it. A legal acquisition path touches strictly increasing
// ranks; re-acquiring the same class is always a violation because no lock in
// the kernel is re-entrant.
//
// Locks register under dotted instance names (`ipc.ports`, `sched.runq`),
// where the part before the first `.` is the class used for ordering.

/// The kernel's lock classes, outermost first. Mirrors `docs/lock-ordering.md`.
pub const LOCK_CLASSES: [(&str, u8); 11] = [
    ("ipc", 0),     // IPC port tables
    ("shm", 0),     // shared-memory registry
    ("audit", 0),   // syscall audit ring
    ("fs", 0),      // open-file table, recorded storage MMIO windows
    ("iommu", 0),   // IOMMU unit tables (intel/amd) behind one IRQ-safe lock
    ("vmm", 1),     // page-table / address-space mutation
    ("waitq", 1),   // wait/wake buckets (task context only, outer to sched)
    ("pmm", 2),     // frame allocator
    ("sched", 3),   // Gate 5A SCHED_LOCK (IRQ-masking)
    ("heap", 4),    // global allocator (IRQ-masking; inside sched, outside console)
    ("console", 5), // Gate 5A console lock (IRQ-masking, innermost registered)
];

/// The lock-order class of a lock name: the part before the first `.`.
pub fn lock_class(name: &str) -> &str {
    name.split('.').next().unwrap_or(name)
}

/// The rank of a lock name's class, or `None` if the class is not yet
/// classified (unknown classes are not order-checked; the table is the
/// authority and grows only by review).
pub fn rank_of(name: &str) -> Option<u8> {
    let class = lock_class(name);
    LOCK_CLASSES
        .iter()
        .find(|(c, _)| *c == class)
        .map(|(_, r)| *r)
}

/// What a non-returning task exit may do with the locks its CPU still holds.
///
/// Rust guards do not run when exception recovery jumps through
/// `resume_kernel`. Releasing arbitrary locks is not safe: their protected
/// state may be half-mutated. The heap is the sole narrow exception because its
/// owner can additionally prove that no allocator mutation is active.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum NonreturningExitPolicy {
    /// No registered lock and no console guard is held.
    Clear,
    /// `heap.alloc` (rank 4) is the sole held lock and the console is free.
    ReleaseHeap,
    /// The inventory is unsafe to unwind automatically; report and panic.
    Refuse,
}

/// Classify one CPU's held-lock inventory before a non-returning exit.
///
/// `held` is the registry inventory for that CPU, not a machine-wide snapshot.
/// Unknown ranks, additional locks, and console ownership all fail closed.
pub fn nonreturning_exit_policy(held: &[&str], console_held: bool) -> NonreturningExitPolicy {
    if console_held {
        return NonreturningExitPolicy::Refuse;
    }
    if held.is_empty() {
        return NonreturningExitPolicy::Clear;
    }
    if held.len() == 1 && held[0] == "heap.alloc" && rank_of(held[0]) == Some(4) {
        NonreturningExitPolicy::ReleaseHeap
    } else {
        NonreturningExitPolicy::Refuse
    }
}

/// What [`check_lock_order`] decided.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum OrderCheck<'a> {
    /// The acquisition respects the published hierarchy (or involves only
    /// unclassified locks, which are not checked).
    Ok,
    /// `acquiring` would be taken while `held` of an equal or outer rank is
    /// still held: a lock-order violation.
    Violation(OrderViolation<'a>),
}

/// A lock-order violation, with both sides named and ranked for the report.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct OrderViolation<'a> {
    /// The lock being acquired.
    pub acquiring: &'a str,
    /// Its class rank.
    pub acquiring_rank: u8,
    /// The already-held lock it conflicts with.
    pub held: &'a str,
    /// The held lock's class rank.
    pub held_rank: u8,
}

/// Would acquiring `acquiring` while the locks in `held` are still held
/// violate the published lock order?
///
/// Pure and core-only so both the kernel (debug path) and the host tests run
/// the same rule. Unclassified names are skipped: the table only grows by
/// review, and guessing a rank would be worse than not checking.
pub fn check_lock_order<'a>(acquiring: &'a str, held: &[&'a str]) -> OrderCheck<'a> {
    let Some(rank) = rank_of(acquiring) else {
        return OrderCheck::Ok;
    };
    for h in held {
        if let Some(held_rank) = rank_of(h) {
            if held_rank >= rank {
                return OrderCheck::Violation(OrderViolation {
                    acquiring,
                    acquiring_rank: rank,
                    held: h,
                    held_rank,
                });
            }
        }
    }
    OrderCheck::Ok
}

// ── Parseable serial markers ───────────────────────────────────────────────
//
// Every diagnostic failure prints exactly one line, in a fixed
// `[LOCK:<KIND>] key=value ...` shape, so the harness (and a human reading a
// serial log under contention) can grep for `\[LOCK:` and parse the rest.
// Markers are structured, never free-form prose, and are emitted under the
// console lock like any other serial line.

/// Write the one-line serial marker for a fatal lock failure.
pub fn write_failure_marker(
    w: &mut impl core::fmt::Write,
    failure: &FatalFailure<'_>,
) -> core::fmt::Result {
    match failure {
        FatalFailure::Recursive { lock, owner } => {
            write!(w, "[LOCK:RECURSIVE] lock={lock} owner={owner}")
        }
        FatalFailure::Poisoned { lock } => write!(w, "[LOCK:POISONED] lock={lock}"),
        FatalFailure::Timeout { lock, owner } => {
            write!(w, "[LOCK:TIMEOUT] lock={lock} owner={owner}")
        }
        FatalFailure::RegistryOverflow { capacity } => {
            write!(w, "[LOCK:REGISTRY] capacity={capacity} overflow=true")
        }
    }
}

/// A CPU tried to give itself up while holding spinlocks (from
/// [`SleepGate::check_may_sleep`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct SleepHeld {
    /// The CPU that may not sleep.
    pub cpu: CpuId,
    /// How many spinlocks it still holds.
    pub depth: u8,
}

/// Write the one-line serial marker for a sleep-while-spinlocked violation.
pub fn write_sleep_held_marker(w: &mut impl core::fmt::Write, v: &SleepHeld) -> core::fmt::Result {
    write!(w, "[LOCK:SLEEP-HELD] cpu={} depth={}", v.cpu, v.depth)
}

/// Write the one-line serial marker for a lock-order violation.
pub fn write_order_violation_marker(
    w: &mut impl core::fmt::Write,
    v: &OrderViolation<'_>,
) -> core::fmt::Result {
    write!(
        w,
        "[LOCK:ORDER] acquiring={}({}) held={}({})",
        v.acquiring, v.acquiring_rank, v.held, v.held_rank
    )
}

/// The locks a CPU holds at the moment of a report, in registry order.
///
/// Used by panic/timeout paths to print `held=` entries after a failure
/// marker; each entry is its own parseable line so interleaving (already
/// prevented by the console lock) could never merge two reports.
pub struct HeldEntry<'a> {
    /// The lock's registered name.
    pub name: &'a str,
    /// The CPU that holds it (should equal the reporting CPU).
    pub owner: CpuId,
    /// Ticks the lock has been held so far.
    pub held_for: u64,
}

/// Write the one-line serial marker for one held lock.
pub fn write_held_marker(w: &mut impl core::fmt::Write, e: &HeldEntry<'_>) -> core::fmt::Result {
    write!(
        w,
        "[LOCK:HELD] lock={} owner={} held-for={}",
        e.name, e.owner, e.held_for
    )
}

// Test-only: the diagnostics share kernel-wide statics (SLEEP_GATE, REGISTRY),
// so the host suite must be able to start each test from a clean slate.
#[cfg(test)]
pub fn test_reset_globals() {
    for slot in &REGISTRY.slots {
        slot.name_ptr.store(0);
        slot.name_len.store(0);
        slot.state.store(0);
    }
    REGISTRY.overflow.store(false, Ordering::Release);
    for d in &SLEEP_GATE.depth {
        d.store(0, Ordering::Relaxed);
    }
}
