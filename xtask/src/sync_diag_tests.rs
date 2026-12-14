//! Host tests for the lock diagnostics (Gate 5C).
//!
//! `kernel/src/sync_diag.rs` is written with no `crate::` dependencies and no
//! allocator so it compiles into this host crate and is tested here — the
//! same code the kernel binary carries (see the `mod sync_diag` wiring in
//! `kernel/src/main.rs`).
//!
//! What is pinned:
//! - lock-order table (`LOCK_CLASSES`) matches the ranks published in
//!   `docs/lock-ordering.md`, including negative tests for illegal orders;
//! - ownership tracking, recursive-acquisition detection (pure check and the
//!   fatal path), poison, timeouts naming the owner;
//! - hold-time / contention / acquisition counters;
//! - the sleep gate (no sleeping while holding a spinlock);
//! - the lock registry (names, per-CPU held inventory, poison-on-panic);
//! - the fixed one-line `[LOCK:*]` serial markers the harness can parse.
//!
//! The diagnostics share kernel-wide statics (`SLEEP_GATE`, `REGISTRY`) and
//! the fake [`TestSrc`] clock/CPU are process-global, so every test that
//! drives them serializes on [`SERIALISE`].

#![cfg(test)]
#![allow(dead_code)]
// `kernel/src/sync_diag.rs:1035` is a kernel-owned site the kernel leg reports;
// fixing it in the kernel moves the certified image identity, so the finding
// stays there rather than being re-reported by this host harness.
#![allow(clippy::collapsible_match)]

#[path = "../../kernel/src/sync_diag.rs"]
mod sync_diag;

use std::sync::atomic::{AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, Barrier, Mutex, MutexGuard};

use sync_diag::{
    check_lock_order, lock_class, nonreturning_exit_policy, rank_of, write_failure_marker,
    write_held_marker, write_order_violation_marker, write_sleep_held_marker, AbandonedRelease,
    AcquireCheck, AtomicCell, DiagSpinLock, DiagState, FatalFailure, HeldEntry, IrqDiagSpinLock,
    LockSource, Once, OrderCheck, SleepGate, SleepHeld, LOCK_CLASSES, MAX_TRACKED_LOCKS, NO_CPU,
    SPIN_TIMEOUT_ITERATIONS,
};

// The fake environment: a counter clock and a settable CPU id.
static NOW: AtomicU64 = AtomicU64::new(0);
static CPU: AtomicU16 = AtomicU16::new(0);
static IRQ_MASKS: AtomicU64 = AtomicU64::new(0);
static IRQ_RESTORES: AtomicU64 = AtomicU64::new(0);
static LAST_IRQ_RESTORE: AtomicU64 = AtomicU64::new(0);

struct TestSrc;
impl LockSource for TestSrc {
    fn now() -> u64 {
        NOW.load(Ordering::Relaxed)
    }
    fn cpu() -> u16 {
        CPU.load(Ordering::Relaxed)
    }
    fn fatal(failure: FatalFailure<'_>) -> ! {
        panic!("sync_diag fatal: {failure:?}")
    }

    fn irq_mask() -> u64 {
        IRQ_MASKS.fetch_add(1, Ordering::Relaxed);
        0x5a5
    }

    fn irq_restore(flags: u64) {
        LAST_IRQ_RESTORE.store(flags, Ordering::Relaxed);
        IRQ_RESTORES.fetch_add(1, Ordering::Relaxed);
    }
}

/// Serialize every test that touches the globals.
static SERIALISE: Mutex<()> = Mutex::new(());

fn env() -> MutexGuard<'static, ()> {
    // A test that panics while holding the guard (the fatal-path tests do, via
    // catch_unwind) poisons the mutex; the guard itself is still exclusive.
    SERIALISE.lock().unwrap_or_else(|e| e.into_inner())
}

fn set_cpu(cpu: u16) {
    CPU.store(cpu, Ordering::Relaxed);
}

fn set_now(now: u64) {
    NOW.store(now, Ordering::Relaxed);
}

// Locks used by the tests. They must be `static` because the registry stores
// `&'static DiagState` (see `DiagSpinLock::registry_register`).
static REC_LOCK: DiagSpinLock<u32, TestSrc> = DiagSpinLock::new_named("t.rec", 0);
static POISON_LOCK: DiagSpinLock<u32, TestSrc> = DiagSpinLock::new_named("t.poison", 0);
static TIMEOUT_LOCK: DiagSpinLock<u32, TestSrc> = DiagSpinLock::new_named("t.timeout", 0);
static COUNTERS_LOCK: DiagSpinLock<u32, TestSrc> = DiagSpinLock::new_named("t.counters", 0);
static E2E_LOCK: DiagSpinLock<u64, TestSrc> = DiagSpinLock::new_named("t.e2e", 7);
static HELD_A: DiagSpinLock<u32, TestSrc> = DiagSpinLock::new_named("r.a", 0);
static HELD_B: DiagSpinLock<u32, TestSrc> = DiagSpinLock::new_named("r.b", 0);
static IRQ_ABANDON_LOCK: IrqDiagSpinLock<u32, TestSrc> =
    IrqDiagSpinLock::new_named("t.irq_abandon", 7);
static IRQ_INCONSISTENT_LOCK: IrqDiagSpinLock<u32, TestSrc> =
    IrqDiagSpinLock::new_named("t.irq_inconsistent", 0);
static REG_CONCURRENT_A: DiagState = DiagState::new();
static REG_CONCURRENT_B: DiagState = DiagState::new();
static REG_OVERFLOW: [DiagState; MAX_TRACKED_LOCKS + 1] =
    [const { DiagState::new() }; MAX_TRACKED_LOCKS + 1];

// ---------------------------------------------------------------------------
// 1. Lock-order table: the published hierarchy, machine-checked
// ---------------------------------------------------------------------------

#[test]
fn lock_order_table_matches_published_hierarchy() {
    // docs/lock-ordering.md, "The hierarchy": the task-context object tables
    // (ipc, shm, audit, fs, iommu) outermost at rank 0; vmm 1; pmm 2;
    // sched 3; heap 4; console 5 innermost registered.
    let expect: &[(&str, u8)] = &[
        ("ipc", 0),
        ("shm", 0),
        ("audit", 0),
        ("fs", 0),
        ("iommu", 0),
        ("vmm", 1),
        ("waitq", 1),
        ("pmm", 2),
        ("sched", 3),
        ("heap", 4),
        ("console", 5),
    ];
    assert_eq!(LOCK_CLASSES.len(), expect.len());
    for (i, (class, rank)) in expect.iter().enumerate() {
        assert_eq!(LOCK_CLASSES[i].0, *class, "class {i} name changed");
        assert_eq!(LOCK_CLASSES[i].1, *rank, "class {class} rank changed");
    }
}

#[test]
fn lock_class_is_the_name_before_the_first_dot() {
    assert_eq!(lock_class("ipc.ports"), "ipc");
    assert_eq!(lock_class("sched.runq"), "sched");
    assert_eq!(lock_class("console"), "console");
    assert_eq!(rank_of("ipc.ports"), Some(0));
    assert_eq!(rank_of("fs.files"), Some(0));
    assert_eq!(rank_of("fs.mmio_windows"), Some(0));
    assert_eq!(rank_of("pmm.frames"), Some(2));
    assert_eq!(rank_of("heap.alloc"), Some(4));
    assert_eq!(rank_of("console"), Some(5));
    // Unclassified names are not checked, deliberately (see rank_of).
    assert_eq!(rank_of("mystery.lock"), None);
}

#[test]
fn nonreturning_exit_policy_releases_only_a_sole_ranked_heap() {
    use sync_diag::NonreturningExitPolicy::*;

    assert_eq!(nonreturning_exit_policy(&[], false), Clear);
    assert_eq!(
        nonreturning_exit_policy(&["heap.alloc"], false),
        ReleaseHeap
    );
    assert_eq!(nonreturning_exit_policy(&[], true), Refuse);
    assert_eq!(nonreturning_exit_policy(&["heap.alloc"], true), Refuse);
    assert_eq!(nonreturning_exit_policy(&["sched.runq"], false), Refuse);
    assert_eq!(
        nonreturning_exit_policy(&["sched.runq", "heap.alloc"], false),
        Refuse
    );
    assert_eq!(nonreturning_exit_policy(&["heap.other"], false), Refuse);
    assert_eq!(nonreturning_exit_policy(&["mystery.lock"], false), Refuse);
    assert_eq!(
        nonreturning_exit_policy(&["heap.alloc", "heap.alloc"], false),
        Refuse
    );
}

#[test]
fn legal_lock_orders_are_accepted() {
    // The full published chain, outermost to innermost.
    let chain = [
        "ipc.ports",
        "vmm.pt",
        "pmm.frames",
        "sched.runq",
        "heap.alloc",
        "console",
    ];
    for depth in 0..chain.len() {
        let acquiring = chain[depth];
        let held: Vec<&str> = chain[..depth].to_vec();
        assert_eq!(
            check_lock_order(acquiring, &held),
            OrderCheck::Ok,
            "acquiring {acquiring} under {held:?} must be legal"
        );
    }
    // Sibling classes at rank 0 are peers, but the rule is strict increase,
    // so rank-0 over rank-0 is a violation by design (no re-entrancy, no
    // peer nesting): each rank-0 registry is taken at most one at a time in
    // documented paths.
    assert!(matches!(
        check_lock_order("shm.reg", &["ipc.ports"]),
        OrderCheck::Violation(_)
    ));
    assert!(matches!(
        check_lock_order("ipc.ports", &["shm.reg"]),
        OrderCheck::Violation(_)
    ));
}

#[test]
fn illegal_lock_orders_are_rejected() {
    // Inner over outer: console taken while sched is held.
    match check_lock_order("sched.runq", &["console"]) {
        OrderCheck::Violation(v) => {
            assert_eq!(v.acquiring, "sched.runq");
            assert_eq!(v.acquiring_rank, 3);
            assert_eq!(v.held, "console");
            assert_eq!(v.held_rank, 5);
        }
        OrderCheck::Ok => panic!("console → sched must be a violation"),
    }
    // Equal rank: re-acquiring a class is always a violation.
    assert!(matches!(
        check_lock_order("sched.runq", &["sched.other"]),
        OrderCheck::Violation(_)
    ));
    // The audited real hazard: IPC wakes the scheduler, never the reverse.
    assert_eq!(
        check_lock_order("sched.runq", &["ipc.ports"]),
        OrderCheck::Ok
    );
    assert!(matches!(
        check_lock_order("ipc.ports", &["sched.runq"]),
        OrderCheck::Violation(_)
    ));
    // The storage path, which this checker could not see until `fs` got a
    // class. Rank 0 is a peer placement, so the two mistakes it makes
    // reportable are a file syscall nested inside the scheduler, and one
    // registry table taken under another.
    assert!(matches!(
        check_lock_order("fs.files", &["sched.runq"]),
        OrderCheck::Violation(_)
    ));
    assert!(matches!(
        check_lock_order("fs.mmio_windows", &["fs.files"]),
        OrderCheck::Violation(_)
    ));
    // `waitq` (rank 1) -> `sched` (rank 3) is legal; reverse and same-rank
    // bucket nesting are forbidden.
    assert_eq!(check_lock_order("sched.runq", &["waitq.0"]), OrderCheck::Ok);
    assert!(matches!(
        check_lock_order("waitq.0", &["sched.runq"]),
        OrderCheck::Violation(_)
    ));
    assert!(matches!(
        check_lock_order("waitq.1", &["waitq.0"]),
        OrderCheck::Violation(_)
    ));
    // And the freedom rank 0 keeps: a frame allocation from inside a file
    // scope stays legal, which is what the block path would need if the DMA
    // pool ever stopped being pre-allocated at device attach.
    assert_eq!(
        check_lock_order("pmm.frames", &["fs.files"]),
        OrderCheck::Ok
    );
    // Unclassified locks are skipped, not guessed.
    assert_eq!(
        check_lock_order("sched.runq", &["mystery.lock"]),
        OrderCheck::Ok
    );
}

// ---------------------------------------------------------------------------
// 2. Ownership, recursion, poison, timeout
// ---------------------------------------------------------------------------

#[test]
fn diag_state_tracks_owner_and_detects_recursion_purely() {
    let state = DiagState::new();
    assert_eq!(state.owner(), NO_CPU);
    assert_eq!(state.check_acquire(0), AcquireCheck::Ok);

    state.on_acquire(2, 100);
    assert_eq!(state.owner(), 2);
    // Same CPU again: recursive acquisition, a bug for every lock here.
    assert_eq!(state.check_acquire(2), AcquireCheck::Recursive { owner: 2 });
    // A different CPU may spin for it.
    assert_eq!(state.check_acquire(3), AcquireCheck::Ok);

    state.on_release(160);
    assert_eq!(state.owner(), NO_CPU);
    assert_eq!(state.check_acquire(2), AcquireCheck::Ok);
}

#[test]
fn recursive_acquisition_fails_fatally() {
    let _env = env();
    sync_diag::test_reset_globals();
    set_cpu(5);
    let guard = REC_LOCK.lock();
    // Same CPU takes the same lock again: fatal before it spins.
    let err = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _again = REC_LOCK.lock();
    }))
    .unwrap_err();
    let msg = panic_message(&err);
    assert!(msg.contains("Recursive"), "unexpected panic: {msg}");
    assert!(msg.contains("t.rec"), "panic must name the lock: {msg}");
    assert!(msg.contains("owner: 5"), "panic must name the owner: {msg}");
    drop(guard);
}

/// Real, reproduced bug (2026-09-16): `DiagSpinLock::lock`/`try_lock`
/// called `check_acquire(S::cpu())` unconditionally, with no guard for an
/// unresolved CPU id. `DiagState::new()` initializes `owner` to `NO_CPU`
/// (`CpuId::MAX`), which is also exactly what `LockSource::cpu()` returns
/// during early boot before `smp::this_cpu_id()` resolves -- so the very
/// first acquisition of any such lock from that context compared
/// `NO_CPU == NO_CPU` and reported a false `Recursive`. On real hardware
/// this hit `pmm.frames` (a plain `DiagSpinLock`, not the IRQ-safe
/// variant) on its first-ever lock during early boot, halting the kernel
/// on every single boot under `AIOS_LOCK_DIAG=1` -- confirmed 100%
/// reproducible (8/8 identical hangs) before this fix, clean afterward.
/// `IrqDiagSpinLock::lock` already had the correct `cpu != CpuId::MAX`
/// guard (see its own doc comment); `DiagSpinLock` was simply missing the
/// same one. This test pins that a first acquisition from an unresolved
/// (`NO_CPU`) caller must succeed, not fatal.
#[test]
fn first_acquisition_from_unresolved_cpu_is_not_recursive() {
    let _env = env();
    sync_diag::test_reset_globals();
    set_cpu(NO_CPU);
    // Must not panic: a fresh lock's owner is NO_CPU, and the acquiring
    // CPU's own id is also (by construction here) NO_CPU -- this is the
    // exact false-positive shape the bug had, not a real re-entry.
    let guard = REC_LOCK.lock();
    drop(guard);
    // try_lock had the identical bug; pin it too.
    let guard = REC_LOCK
        .try_lock()
        .expect("try_lock must succeed for a free lock");
    drop(guard);
}

#[test]
fn poison_blocks_acquisition_until_cleared() {
    let _env = env();
    sync_diag::test_reset_globals();
    set_cpu(1);
    let state = DiagState::new();
    state.poison();
    assert!(state.is_poisoned());
    assert_eq!(state.check_acquire(1), AcquireCheck::Poisoned);
    // Poison survives release on purpose: stop *using* the data.
    state.on_acquire(1, 0);
    state.on_release(10);
    assert_eq!(state.check_acquire(1), AcquireCheck::Poisoned);
    state.clear_poison();
    assert!(!state.is_poisoned());
    assert_eq!(state.check_acquire(1), AcquireCheck::Ok);

    // End to end: a poisoned lock refuses try_lock and fails fatally on lock.
    POISON_LOCK.diag().poison();
    assert!(POISON_LOCK.try_lock().is_none());
    let err = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _g = POISON_LOCK.lock();
    }))
    .unwrap_err();
    let msg = panic_message(&err);
    assert!(msg.contains("Poisoned"), "unexpected panic: {msg}");
    assert!(msg.contains("t.poison"), "panic must name the lock: {msg}");
    POISON_LOCK.diag().clear_poison();
}

#[test]
fn timeout_names_the_owner() {
    let _env = env();
    sync_diag::test_reset_globals();
    set_cpu(0);
    let guard = TIMEOUT_LOCK.lock(); // owner = 0
    set_cpu(1);
    let err = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // Spins past SPIN_TIMEOUT_ITERATIONS, then reports who holds it.
        let _g = TIMEOUT_LOCK.lock();
    }))
    .unwrap_err();
    let msg = panic_message(&err);
    assert!(msg.contains("Timeout"), "unexpected panic: {msg}");
    assert!(msg.contains("t.timeout"), "panic must name the lock: {msg}");
    assert!(
        msg.contains("owner: 0"),
        "timeout must name the owner: {msg}"
    );
    assert_eq!(SPIN_TIMEOUT_ITERATIONS, 1_000_000);
    drop(guard);
}

// ---------------------------------------------------------------------------
// 3. Counters: acquisitions, contention, hold time
// ---------------------------------------------------------------------------

#[test]
fn diag_state_counts_acquisitions_contention_and_hold_time() {
    let state = DiagState::new();
    assert_eq!(state.stats(), sync_diag::LockStats::default());

    state.on_acquire(1, 10);
    state.on_release(25); // held 15
    state.on_acquire(1, 25);
    state.on_release(30); // held 5
    let s = state.stats();
    assert_eq!(s.acquisitions, 2);
    assert_eq!(s.hold_time_total, 20);
    assert_eq!(s.hold_time_max, 15);

    state.on_contention();
    state.on_contention();
    assert_eq!(state.stats().contended, 2);
}

#[test]
fn diag_lock_records_contention_and_hold_time_end_to_end() {
    let _env = env();
    sync_diag::test_reset_globals();
    set_cpu(3);
    set_now(1000);

    // A failed try_lock is a contention event.
    set_cpu(4);
    // First make the lock busy from another CPU.
    set_cpu(9);
    let holder = COUNTERS_LOCK.lock();
    set_cpu(4);
    assert!(COUNTERS_LOCK.try_lock().is_none());
    drop(holder);

    // A real acquisition records owner and hold time.
    set_now(2000);
    set_cpu(4);
    {
        let mut g = COUNTERS_LOCK.lock();
        assert_eq!(*g, 0);
        *g = 41;
        set_now(2075);
    }
    let s = COUNTERS_LOCK.diag().stats();
    assert_eq!(s.acquisitions, 2);
    assert_eq!(s.contended, 1);
    assert_eq!(s.hold_time_total, 75);
    assert_eq!(s.hold_time_max, 75);
    assert_eq!(COUNTERS_LOCK.diag().owner(), NO_CPU);
}

#[test]
fn diag_lock_exclusive_access_and_owner_transitions() {
    let _env = env();
    sync_diag::test_reset_globals();
    set_cpu(2);
    set_now(0);
    {
        let mut g = E2E_LOCK.lock();
        assert_eq!(E2E_LOCK.diag().owner(), 2);
        *g += 1;
    }
    assert_eq!(E2E_LOCK.diag().owner(), NO_CPU);
    set_cpu(6);
    {
        let g = E2E_LOCK.lock();
        assert_eq!(*g, 8); // value survived across CPUs (7 + the earlier += 1)
        assert_eq!(E2E_LOCK.diag().owner(), 6);
    }
}

// ---------------------------------------------------------------------------
// 4. Sleep gate: no sleeping while holding a spinlock
// ---------------------------------------------------------------------------

#[test]
fn sleep_gate_tracks_depth_per_cpu() {
    let gate = SleepGate::new();
    assert_eq!(gate.check_may_sleep(0), Ok(()));

    gate.enter(0);
    gate.enter(0);
    gate.enter(1);
    assert_eq!(gate.depth(0), 2);
    assert_eq!(gate.depth(1), 1);
    assert_eq!(gate.depth(7), 0);
    assert_eq!(gate.check_may_sleep(0), Err(2));
    assert_eq!(gate.check_may_sleep(1), Err(1));
    assert_eq!(gate.check_may_sleep(2), Ok(()));

    gate.exit(0);
    gate.exit(0);
    // Exiting with nothing held is a no-op, not an underflow.
    gate.exit(0);
    assert_eq!(gate.depth(0), 0);
    assert_eq!(gate.check_may_sleep(0), Ok(()));

    // Out-of-range CPUs are ignored, never panic.
    gate.enter(99);
    assert_eq!(gate.depth(99), 0);
}

#[test]
fn sleep_gate_saturates_instead_of_wrapping() {
    let gate = SleepGate::new();
    for _ in 0..300 {
        gate.enter(2);
    }
    assert_eq!(gate.depth(2), 255, "must saturate at u8::MAX, never wrap");
    for _ in 0..300 {
        gate.exit(2);
    }
    assert_eq!(gate.depth(2), 0);
}

#[test]
fn diag_lock_drives_the_shared_sleep_gate() {
    let _env = env();
    sync_diag::test_reset_globals();
    set_cpu(11);
    let gate = DiagSpinLock::<u32, TestSrc>::sleep_gate();
    assert_eq!(gate.check_may_sleep(11), Ok(()));
    let g = REC_LOCK.lock();
    assert_eq!(gate.depth(11), 1);
    assert_eq!(gate.check_may_sleep(11), Err(1));
    drop(g);
    assert_eq!(gate.check_may_sleep(11), Ok(()));
}

#[test]
fn irq_abandoned_release_is_owner_checked_and_does_not_restore_flags() {
    let _env = env();
    sync_diag::test_reset_globals();
    IRQ_MASKS.store(0, Ordering::Relaxed);
    IRQ_RESTORES.store(0, Ordering::Relaxed);
    LAST_IRQ_RESTORE.store(0, Ordering::Relaxed);
    set_cpu(3);
    set_now(100);

    let guard = IRQ_ABANDON_LOCK.lock();
    assert_eq!(IRQ_MASKS.load(Ordering::Relaxed), 1);
    assert_eq!(IRQ_RESTORES.load(Ordering::Relaxed), 0);
    assert_eq!(IRQ_ABANDON_LOCK.diag().owner(), 3);
    assert_eq!(IrqDiagSpinLock::<u32, TestSrc>::sleep_gate().depth(3), 1);

    assert_eq!(
        unsafe { IRQ_ABANDON_LOCK.release_abandoned(4) },
        AbandonedRelease::NotOwner
    );
    assert_eq!(IRQ_ABANDON_LOCK.diag().owner(), 3);
    assert_eq!(IrqDiagSpinLock::<u32, TestSrc>::sleep_gate().depth(3), 1);

    assert_eq!(
        unsafe { IRQ_ABANDON_LOCK.release_abandoned(3) },
        AbandonedRelease::Released
    );
    assert_eq!(IRQ_ABANDON_LOCK.diag().owner(), NO_CPU);
    assert_eq!(IrqDiagSpinLock::<u32, TestSrc>::sleep_gate().depth(3), 0);
    assert_eq!(
        unsafe { IRQ_ABANDON_LOCK.release_abandoned(3) },
        AbandonedRelease::NotHeld
    );
    assert_eq!(
        IRQ_RESTORES.load(Ordering::Relaxed),
        0,
        "emergency release must not restore the abandoned guard's flags"
    );

    // The real fault path never returns to this guard. Forget it so the test
    // cannot accidentally exercise a double drop after emergency release.
    core::mem::forget(guard);

    set_cpu(4);
    let guard = IRQ_ABANDON_LOCK.lock();
    drop(guard);
    assert_eq!(IRQ_MASKS.load(Ordering::Relaxed), 2);
    assert_eq!(IRQ_RESTORES.load(Ordering::Relaxed), 1);
    assert_eq!(LAST_IRQ_RESTORE.load(Ordering::Relaxed), 0x5a5);
    assert_eq!(IrqDiagSpinLock::<u32, TestSrc>::sleep_gate().depth(4), 0);
}

#[test]
fn irq_abandoned_release_refuses_locked_without_an_owner() {
    let _env = env();
    sync_diag::test_reset_globals();
    set_cpu(NO_CPU);
    let guard = IRQ_INCONSISTENT_LOCK.lock();
    core::mem::forget(guard);
    assert_eq!(
        unsafe { IRQ_INCONSISTENT_LOCK.release_abandoned(0) },
        AbandonedRelease::Inconsistent
    );
    assert_eq!(
        unsafe { IRQ_INCONSISTENT_LOCK.release_abandoned(NO_CPU) },
        AbandonedRelease::Inconsistent
    );
}

// ---------------------------------------------------------------------------
// 5. Lock registry: names, held inventory, poison-on-panic
// ---------------------------------------------------------------------------

#[test]
fn registry_names_locks_and_inventories_held_state() {
    let _env = env();
    sync_diag::test_reset_globals();
    let registry = DiagSpinLock::<u32, TestSrc>::registry();
    assert!(registry.name_of(HELD_A.diag()).is_none());

    set_cpu(0);
    set_now(500);
    let a = HELD_A.lock(); // registers r.a, owner 0
    set_cpu(1);
    set_now(700);
    let _b = HELD_B.lock(); // registers r.b, owner 1

    assert_eq!(registry.name_of(HELD_A.diag()), Some("r.a"));
    assert_eq!(registry.name_of(HELD_B.diag()), Some("r.b"));

    // Per-CPU held inventory.
    let mut held_by_0: Vec<&'static str> = Vec::new();
    registry.for_each_held_by(0, |name, _| held_by_0.push(name));
    assert_eq!(held_by_0, vec!["r.a"]);
    let mut held_by_1: Vec<&'static str> = Vec::new();
    registry.for_each_held_by(1, |name, _| held_by_1.push(name));
    assert_eq!(held_by_1, vec!["r.b"]);

    // Registration is idempotent: re-locking does not duplicate.
    drop(a);
    set_cpu(0);
    let _a2 = HELD_A.lock();
    assert_eq!(registry.name_of(HELD_A.diag()), Some("r.a"));

    // Poison-on-panic: kill everything CPU 0 holds, leave CPU 1 alone.
    registry.poison_all_held_by(0);
    assert!(HELD_A.diag().is_poisoned());
    assert!(!HELD_B.diag().is_poisoned());

    // Held-entry reporting shape (name/owner/held-for).
    set_now(760);
    let mut entries: Vec<HeldEntry<'_>> = Vec::new();
    registry.for_each_held_by(1, |name, state| {
        entries.push(HeldEntry {
            name,
            owner: state.owner(),
            held_for: 760u64.wrapping_sub(700),
        });
    });
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].name, "r.b");
    assert_eq!(entries[0].owner, 1);
    assert_eq!(entries[0].held_for, 60);
}

#[test]
fn registry_concurrent_first_registration_has_one_slot_per_state() {
    let _env = env();
    sync_diag::test_reset_globals();
    let registry = DiagSpinLock::<u32, TestSrc>::registry();
    let barrier = Barrier::new(8);
    std::thread::scope(|scope| {
        for i in 0..8 {
            let barrier = &barrier;
            scope.spawn(move || {
                barrier.wait();
                let state = if i % 2 == 0 {
                    &REG_CONCURRENT_A
                } else {
                    &REG_CONCURRENT_B
                };
                registry.register("r.concurrent", state)
            });
        }
    });
    assert_eq!(registry.len(), 2);
    assert_eq!(registry.name_of(&REG_CONCURRENT_A), Some("r.concurrent"));
    assert_eq!(registry.name_of(&REG_CONCURRENT_B), Some("r.concurrent"));
    assert!(!registry.overflowed());
}

#[test]
fn registry_rejects_an_empty_name_without_claiming_a_slot() {
    let _env = env();
    sync_diag::test_reset_globals();
    let registry = DiagSpinLock::<u32, TestSrc>::registry();
    let refused = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = registry.register("", &REG_CONCURRENT_A);
    }));
    assert!(refused.is_err());
    assert_eq!(registry.len(), 0);
    assert!(registry.register("r.nonempty", &REG_CONCURRENT_A));
    assert_eq!(registry.len(), 1);
}

#[test]
fn registry_capacity_exhaustion_is_sticky() {
    let _env = env();
    sync_diag::test_reset_globals();
    let registry = DiagSpinLock::<u32, TestSrc>::registry();
    for state in &REG_OVERFLOW[..MAX_TRACKED_LOCKS] {
        assert!(registry.register("r.overflow", state));
    }
    assert_eq!(registry.len(), MAX_TRACKED_LOCKS);
    assert!(!registry.register("r.overflow", &REG_OVERFLOW[MAX_TRACKED_LOCKS]));
    assert!(registry.overflowed());
    assert!(!registry.register("r.overflow", &REG_OVERFLOW[0]));
}

// ---------------------------------------------------------------------------
// 6. Parseable serial markers
// ---------------------------------------------------------------------------

#[test]
fn serial_markers_are_fixed_one_line_shapes() {
    let mut s = String::new();
    write_failure_marker(
        &mut s,
        &FatalFailure::Recursive {
            lock: "ipc.ports",
            owner: 3,
        },
    )
    .unwrap();
    assert_eq!(s, "[LOCK:RECURSIVE] lock=ipc.ports owner=3");

    let mut s = String::new();
    write_failure_marker(&mut s, &FatalFailure::Poisoned { lock: "pmm.frames" }).unwrap();
    assert_eq!(s, "[LOCK:POISONED] lock=pmm.frames");

    let mut s = String::new();
    write_failure_marker(
        &mut s,
        &FatalFailure::Timeout {
            lock: "sched.runq",
            owner: 7,
        },
    )
    .unwrap();
    assert_eq!(s, "[LOCK:TIMEOUT] lock=sched.runq owner=7");

    let mut s = String::new();
    write_failure_marker(
        &mut s,
        &FatalFailure::RegistryOverflow {
            capacity: MAX_TRACKED_LOCKS,
        },
    )
    .unwrap();
    assert_eq!(s, "[LOCK:REGISTRY] capacity=32 overflow=true");

    let mut s = String::new();
    write_sleep_held_marker(&mut s, &SleepHeld { cpu: 2, depth: 3 }).unwrap();
    assert_eq!(s, "[LOCK:SLEEP-HELD] cpu=2 depth=3");

    let mut s = String::new();
    write_order_violation_marker(
        &mut s,
        &sync_diag::OrderViolation {
            acquiring: "sched.runq",
            acquiring_rank: 3,
            held: "console",
            held_rank: 4,
        },
    )
    .unwrap();
    assert_eq!(s, "[LOCK:ORDER] acquiring=sched.runq(3) held=console(4)");

    let mut s = String::new();
    write_held_marker(
        &mut s,
        &HeldEntry {
            name: "shm.reg",
            owner: 1,
            held_for: 1234,
        },
    )
    .unwrap();
    assert_eq!(s, "[LOCK:HELD] lock=shm.reg owner=1 held-for=1234");
}

// ---------------------------------------------------------------------------
// 7. The rebuilt primitives: Once and AtomicCell
// ---------------------------------------------------------------------------

#[test]
fn once_runs_exactly_once_across_threads() {
    let once = Arc::new(Once::new());
    let counter = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));

    let mut joins = Vec::new();
    for _ in 0..8 {
        let once = Arc::clone(&once);
        let counter = Arc::clone(&counter);
        let ran = Arc::clone(&ran);
        joins.push(std::thread::spawn(move || {
            once.call_once(|| {
                counter.fetch_add(1, Ordering::SeqCst);
                std::thread::sleep(std::time::Duration::from_millis(20));
                ran.store(true, Ordering::SeqCst);
            });
            // Every caller observes the effect of the one run.
            assert!(ran.load(Ordering::SeqCst));
        }));
    }
    for j in joins {
        j.join().unwrap();
    }
    assert_eq!(counter.load(Ordering::SeqCst), 1, "f must run exactly once");
    assert!(once.is_done());
}

#[test]
fn atomic_cell_roundtrips_word_sized_types() {
    let cell = AtomicCell::new(0x0102_0304_0506_0708u64);
    assert_eq!(cell.load(), 0x0102_0304_0506_0708);
    cell.store(42);
    assert_eq!(cell.load(), 42);

    let small = AtomicCell::new(7u8);
    small.store(9);
    assert_eq!(small.load(), 9);

    // Types larger than one machine word are rejected at compile time by the
    // const assert in `AtomicCell::new` — the tearing bug F3 cannot be
    // reconstructed here because it does not compile.
}

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------

fn panic_message(err: &Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = err.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = err.downcast_ref::<String>() {
        s.clone()
    } else {
        "<non-string panic>".to_string()
    }
}
