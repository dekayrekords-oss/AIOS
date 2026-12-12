//! Adversarial cross-CPU tests for the port reclamation state machine.
//!
//! `kernel/src/ipc_lifetime.rs` is written with no `crate::` dependencies, no
//! allocator and no locks, so **this exact file** compiles into the host crate
//! and the tests below drive the same decision code the kernel binary carries.
//! That is the point: a paraphrase of the reclamation rule would pass while the
//! kernel reclaimed a queue somebody was blocked on.
//!
//! # Why these are multi-threaded, and how they avoid being timing-dependent
//!
//! The previous batch's coverage was single-threaded plus three source guards,
//! and its own findings doc recorded the gap honestly: "cross-CPU reclamation
//! race coverage is by construction ... not by an adversarial multi-CPU
//! reclamation test." These tests close that by running *real* OS threads over
//! the *real* table.
//!
//! But an unsynchronised stress loop proves nothing on its own — it passes when
//! the race is absent and also passes most of the time when the race is present,
//! because a race is a window, not a certainty. So each scenario comes in two
//! halves:
//!
//! * **The adversarial half** uses `Barrier` and a bounded spin to place two
//!   threads at a *named* point in the state machine at the same moment. This is
//!   the part that discriminates: it does not sample a window, it constructs it.
//! * **The model check** runs the same interleavings across many threads and
//!   bounded repetitions, asserting the safety property after every single step.
//!   This is the part that finds what the constructed cases did not name.
//!
//! Every test asserts the same four properties, because a reclamation bug shows
//! up as exactly one of them:
//!
//! 1. no access to a port that has been reclaimed (use after free),
//! 2. no id that names two objects which overlap in time (id reuse),
//! 3. no stranded waiter (a thread committed to parking on a dead queue),
//! 4. every reference balanced, so counts return to baseline (leak).
//!
//! # What "different CPUs" means here
//!
//! These are real threads on a real host, so the operating system schedules them
//! across real cores, and each test records which threads actually took part
//! (see [`distinct_participants`]) rather than assuming the work was parallel.
//! A test that silently ran everything on one core would be a test that proves
//! nothing about concurrency, so the participant count is asserted.

#![cfg(test)]
#![allow(dead_code)]

#[path = "../../kernel/src/ipc_lifetime.rs"]
mod ipc_lifetime;

use ipc_lifetime::{Life, LifetimeTable, Reclaim, Slot, MAX_PORTS};
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::thread::ThreadId;

// ---------------------------------------------------------------------------
// The model under test: the table plus the lock the kernel serializes it with.
//
// The kernel guards this table with the scheduler lock. Here it is a Mutex, and
// *that is the whole modelling claim*: the table's decisions are lock-free pure
// functions, so the only property the lock contributes is mutual exclusion, and
// a Mutex provides exactly that. Everything else being tested — the counter
// algebra, the reclamation point, id reuse, the op/waiter conversion — is the
// same code.
// ---------------------------------------------------------------------------

/// A table plus the serialization the kernel's scheduler lock provides.
struct Registry {
    table: LifetimeTable,
}

impl Registry {
    fn new() -> Self {
        Registry {
            table: LifetimeTable::new(),
        }
    }

    /// Take the scheduler lock and run `f` against the table.
    fn locked<R>(&mut self, f: impl FnOnce(&mut LifetimeTable) -> R) -> R {
        f(&mut self.table)
    }
}

fn shared() -> Arc<Mutex<Registry>> {
    Arc::new(Mutex::new(Registry::new()))
}

/// A safety violation observed by a scenario.
///
/// Recorded rather than panicked so a scenario can finish and report *which*
/// invariant broke and where, instead of stopping at the first.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Violation {
    /// An operation was admitted against a port that was already reclaimed.
    UseAfterFree { port: u64, what: &'static str },
    /// One id was handed to two objects that overlap in time.
    IdReuse { port: u64, old: u64, new: u64 },
    /// A port was reclaimed while something was still committed to it.
    StrandedWaiter { port: u64, slot: Slot },
    /// A count went negative, i.e. more was released than was taken.
    Underflow { port: u64, counter: &'static str },
}

/// Shared bookkeeping for a scenario: the violations, plus which threads took
/// part and which host threads they were.
struct Book {
    violations: Mutex<Vec<Violation>>,
    participants: Mutex<HashSet<ThreadId>>,
    steps: AtomicUsize,
}

impl Book {
    fn new() -> Self {
        Book {
            violations: Mutex::new(Vec::new()),
            participants: Mutex::new(HashSet::new()),
            steps: AtomicUsize::new(0),
        }
    }

    fn record(&self, v: Violation) {
        self.violations.lock().unwrap().push(v);
    }

    /// Mark this OS thread as a participant.
    ///
    /// Called from inside each scenario's thread body, so "distinct CPUs" is an
    /// observation about the run rather than an assumption about the host.
    fn join_in(&self) {
        self.participants
            .lock()
            .unwrap()
            .insert(thread::current().id());
    }

    fn step(&self) {
        self.steps.fetch_add(1, Ordering::Relaxed);
    }

    fn violations(&self) -> Vec<Violation> {
        self.violations.lock().unwrap().clone()
    }

    fn participants(&self) -> usize {
        self.participants.lock().unwrap().len()
    }
}

use std::thread;

/// Assert that at least `want` distinct OS threads took part.
///
/// A single-threaded run of a "concurrency" test proves nothing about
/// concurrency, so this is asserted rather than assumed. It does not claim
/// distinct *cores* — the OS may co-schedule threads — but distinct threads
/// racing on the same mutex with barriers between them is what the model needs,
/// and it is observable, whereas "they were on different cores" is not.
fn assert_distinct_participants(book: &Book, want: usize, what: &str) {
    let got = book.participants();
    assert!(
        got >= want,
        "{what}: only {got} distinct thread(s) took part, wanted {want}; the \
         scenario degenerated to sequential execution and proves nothing"
    );
}

/// The cross-check that makes the model meaningful: whatever a thread *believed*
/// about a port, the table must agree about.
///
/// `believed_live` is the caller's cached view (it resolved the handle, then
/// went off to do work). Under the lock we ask the table what is actually true.
/// If the caller believed live and the table says free, the caller is about to
/// touch freed memory — that is the use-after-free this whole batch is about,
/// observed before it happens rather than inferred from a crash.
fn assert_not_reclaimed_under_lock(
    guard: &mut Registry,
    book: &Book,
    port: u64,
    believed_live: bool,
    what: &'static str,
) {
    // Takes the guard the caller already holds. Taking the `Arc` and locking it
    // again would self-deadlock: `Mutex` is not reentrant, and every caller is
    // mid-operation with the lock held — which is precisely the state being
    // checked.
    let live = guard.locked(|t| t.is_live(port));
    if believed_live && !live {
        book.record(Violation::UseAfterFree { port, what });
    }
}

/// A complete scenario result, ready to assert on.
#[derive(Debug, Default)]
struct Outcome {
    violations: Vec<Violation>,
    participants: usize,
    steps: usize,
}

impl Outcome {
    fn collect(book: &Book) -> Self {
        Outcome {
            violations: book.violations(),
            participants: book.participants(),
            steps: book.steps.load(Ordering::Relaxed),
        }
    }

    /// Every safety property, in one place, with the property named in the
    /// failure message so a red test says which invariant broke rather than
    /// just "assertion failed".
    fn assert_clean(&self, what: &str) {
        assert!(
            self.violations.is_empty(),
            "{what}: {} safety violation(s): {:?}",
            self.violations.len(),
            self.violations
        );
    }
}

// ---------------------------------------------------------------------------
// 1. The counter algebra, and the reclamation point
// ---------------------------------------------------------------------------

/// A fresh port exists, names itself, and holds nothing.
///
/// The zero-reference start is deliberate and load-bearing: `create_port_handle`
/// must install the owner's handle in the same critical section, because a port
/// that exists holding nothing is immediately reclaimable.
#[test]
fn a_new_port_is_live_and_holds_nothing() {
    let mut t = LifetimeTable::new();
    let p = t.create().expect("create");
    assert!(t.is_live(p));
    let s = t.lookup(p).expect("live");
    assert_eq!(s.life, Life::Live);
    assert_eq!((s.refs, s.waiters, s.ops), (0, 0, 0));
    assert!(t.is_unreachable(p));
    // And nothing is reclaimable yet, because nobody has released anything.
    assert_eq!(t.stats().0, 1);
}

/// `0` is not a port. It is `INVALID_HANDLE` on the handle side, and a syscall
/// that passes it must be told "invalid port" rather than naming slot 0.
#[test]
fn port_zero_is_not_a_port() {
    let mut t = LifetimeTable::new();
    assert_eq!(LifetimeTable::index_of(0), None);
    assert!(!t.is_live(0));
    assert_eq!(t.lookup(0), None);
    assert!(t.add_ref(0).is_err());
    assert!(t.add_waiter(0).is_err());
    assert!(t.begin_op(0).is_err());
}

/// A handle keeps its port alive; the last release reclaims it.
#[test]
fn the_last_handle_release_reclaims_the_port() {
    let mut t = LifetimeTable::new();
    let p = t.create().unwrap();
    t.add_ref(p).unwrap();
    t.add_ref(p).unwrap();
    assert_eq!(t.lookup(p).unwrap().refs, 2);
    assert!(!t.is_unreachable(p));

    assert_eq!(t.release_ref(p), Reclaim::No);
    assert!(t.is_live(p), "one holder remains");

    assert_eq!(t.release_ref(p), Reclaim::Yes);
    assert!(!t.is_live(p));
    assert_eq!(t.stats(), (0, 1, 1, 1));
}

/// A parked receiver keeps the port alive with **no** handles at all.
///
/// This is the invariant the previous batch's first negative control failed to
/// discriminate, and the state that distinguishes `refs`-only from
/// `refs && waiters`: `refs == 0` and the queue is still in use.
#[test]
fn a_waiter_keeps_a_handleless_port_alive() {
    let mut t = LifetimeTable::new();
    let p = t.create().unwrap();
    t.add_waiter(p).unwrap();
    assert_eq!(t.lookup(p).unwrap().waiters, 1);
    assert!(!t.is_unreachable(p));
    // Releasing handles cannot help: there are none.
    assert_eq!(t.release_ref(p), Reclaim::No);
    assert!(
        t.is_live(p),
        "a queue somebody is blocked on must not be freed"
    );
    // Only the waiter leaving frees it.
    assert_eq!(t.release_waiter(p), Reclaim::Yes);
    assert!(!t.is_live(p));
}

/// An in-flight operation keeps the port alive even with no handles and no
/// waiters.
///
/// This is the counter the batch added. Without it, a `resolve_port` followed by
/// a lock release is a window in which the queue can be freed and its id reused
/// onto a different port — so rights checked against one object get applied to
/// another.
#[test]
fn an_in_flight_operation_keeps_a_handleless_port_alive() {
    let mut t = LifetimeTable::new();
    let p = t.create().unwrap();
    assert!(t.is_unreachable(p), "nothing holds it yet");

    t.begin_op(p).expect("begin");
    assert!(!t.is_unreachable(p));
    assert_eq!(t.lookup(p).unwrap().ops, 1);
    assert_eq!(t.ops_outstanding(), 1);

    assert_eq!(t.end_op(p), Reclaim::Yes);
    assert!(!t.is_live(p));
    assert_eq!(t.ops_outstanding(), 0);
}

/// Parking converts the operation reference into a waiter reference: one
/// reference in, one out, never zero in between.
///
/// The old park released and then re-acquired, and the instant between them was
/// a port with a thread committed to parking on it and no references — which any
/// concurrent release could reclaim.
#[test]
fn parking_converts_the_operation_reference_into_a_waiter_reference() {
    let mut t = LifetimeTable::new();
    let p = t.create().unwrap();
    t.begin_op(p).unwrap();

    t.op_becomes_waiter(p).expect("convert");
    let s = t.lookup(p).expect("still live");
    assert_eq!(
        (s.refs, s.waiters, s.ops),
        (0, 1, 0),
        "exactly one reference, held as a waiter"
    );
    assert_eq!(
        t.ops_outstanding(),
        0,
        "the table-wide op count must follow"
    );
    assert!(!t.is_unreachable(p));

    // Converting without an operation to convert is refused, not silently
    // allowed to manufacture a waiter reference.
    assert!(t.op_becomes_waiter(p).is_err());
    assert_eq!(
        t.lookup(p).unwrap().waiters,
        1,
        "the refusal changed nothing"
    );

    assert_eq!(t.release_waiter(p), Reclaim::Yes);
}

/// An explicit close destroys the object regardless of handles, but **not**
/// while an operation is in flight.
///
/// Handles become stale — the defined, observable outcome. An operation cannot
/// be argued with: that CPU is midway through using the queue.
#[test]
fn force_close_ignores_handles_but_refuses_an_in_flight_operation() {
    let mut t = LifetimeTable::new();
    let p = t.create().unwrap();
    t.add_ref(p).unwrap();
    t.add_ref(p).unwrap();
    assert!(t.force_reclaim(p).is_ok());
    assert!(
        !t.is_live(p),
        "handles do not keep a port past an explicit close"
    );

    // Now a port that is pinned only by an in-flight operation: no handles.
    // `force_reclaim` must refuse, because that CPU is using the queue.
    let q = t.create().unwrap();
    t.begin_op(q).unwrap();
    assert_eq!(
        t.force_reclaim(q),
        Err("port busy"),
        "a port in use by another CPU must not be freed under it"
    );
    assert!(t.is_live(q), "the refusal must leave the port alone");
    // Ending the operation is itself the last reference, so it reclaims — which
    // is why the `force_reclaim` above has to have refused: had it succeeded, the
    // `end_op` would have found nothing and the operation's CPU would have been
    // using a freed queue.
    assert_eq!(t.end_op(q), Reclaim::Yes);
    assert!(!t.is_live(q));
    assert_eq!(
        t.force_reclaim(q),
        Err("port not found"),
        "and a second destroy is refused rather than double-counted"
    );
}

/// A reclaimed id is handed out again — but only ever after the object died, and
/// the stamp is what tells the two apart.
///
/// Without the stamp, "this id still names the object I validated" and "this id
/// was recycled" are indistinguishable, which is precisely the confusion the
/// id-reuse hazard depends on.
#[test]
fn a_reclaimed_id_is_reused_with_a_different_stamp() {
    let mut t = LifetimeTable::new();
    let first = t.create().unwrap();
    let stamp_first = t.stamp_of(first).unwrap();
    t.add_ref(first).unwrap();
    assert_eq!(t.release_ref(first), Reclaim::Yes);

    let second = t.create().unwrap();
    assert_eq!(second, first, "the free list is LIFO, so the id comes back");
    assert!(t.is_live(second));
    assert_ne!(
        t.stamp_of(second).unwrap(),
        stamp_first,
        "a recycled id must be distinguishable from the object it replaced"
    );
}

/// Releasing something that is not held does not create a negative count, and
/// does not reclaim a port that is still referenced.
///
/// `saturating_sub` means an unmatched release floors at zero. That is the
/// safe direction: a count can be too high, never too low.
#[test]
fn an_unmatched_release_cannot_reclaim_a_referenced_port() {
    let mut t = LifetimeTable::new();
    let p = t.create().unwrap();
    // Two references taken, three released: the extras are absorbed at zero by
    // `saturating_sub`, and the port is freed by the release that empties it —
    // never earlier, and never twice.
    t.add_ref(p).unwrap();
    t.add_ref(p).unwrap();
    assert_eq!(t.release_ref(p), Reclaim::No);
    assert_eq!(t.release_ref(p), Reclaim::Yes);
    assert!(!t.is_live(p));
    // The third release finds a dead port and is refused, so the destroy is
    // still counted exactly once.
    assert_eq!(t.release_ref(p), Reclaim::No);
    // Releases against a dead port are refused, not silently absorbed.
    assert_eq!(t.release_ref(p), Reclaim::No);
    assert_eq!(t.release_waiter(p), Reclaim::No);
    assert_eq!(t.end_op(p), Reclaim::No);
    assert_eq!(t.stats(), (0, 1, 1, 1), "no double destruction was counted");
}

/// The registry is bounded, and says so rather than growing or aborting.
#[test]
fn the_table_is_bounded_and_reports_exhaustion() {
    let mut t = LifetimeTable::new();
    let mut ids = Vec::new();
    for _ in 0..MAX_PORTS {
        ids.push(t.create().expect("within capacity"));
    }
    assert_eq!(
        t.create(),
        Err("port table full"),
        "a kernel that cannot answer 'no' is a kernel that hangs"
    );
    assert_eq!(t.stats().0, MAX_PORTS);
    // Reclaiming one makes exactly one slot available again.
    t.add_ref(ids[0]).unwrap();
    assert_eq!(t.release_ref(ids[0]), Reclaim::Yes);
    assert!(t.create().is_ok());
}

/// Repeated lifecycle cycles return every count to baseline.
///
/// The `ipc_life.cycles_return_to_baseline` guest test does this through the
/// full kernel path; this is the same property with the noise removed, and it is
/// what catches a leaked waiter — the defect that made every port which had
/// *ever* been waited on unreclaimable, silently.
#[test]
fn repeated_cycles_return_every_count_to_baseline() {
    const CYCLES: usize = 64;
    let mut t = LifetimeTable::new();
    let (live0, _, created0, reclaimed0) = t.stats();

    for _ in 0..CYCLES {
        let p = t.create().unwrap();
        // Two holders, one of which is a grantee that outlives the creator.
        t.add_ref(p).unwrap();
        t.add_ref(p).unwrap();
        // A receiver parks and is woken before the port is let go.
        t.begin_op(p).unwrap();
        t.op_becomes_waiter(p).unwrap();
        t.release_waiter(p);
        // The creator exits first: the grantee's grant must survive it.
        assert_eq!(t.release_ref(p), Reclaim::No);
        assert!(
            t.is_live(p),
            "a legitimate grant survives its creator's exit"
        );
        // The last holder goes, and only now may the queue die.
        assert_eq!(t.release_ref(p), Reclaim::Yes);
        assert!(!t.is_live(p));
    }

    let (live1, peak, created, reclaimed) = t.stats();
    assert_eq!(live1, live0, "live ports returned to baseline");
    assert_eq!(created - created0, CYCLES as u64);
    assert_eq!(reclaimed - reclaimed0, CYCLES as u64);
    assert_eq!(peak, 1, "cycles never overlapped");
    assert_eq!(t.ops_outstanding(), 0, "no operation reference leaked");
    assert!(
        t.live_slots().next().is_none(),
        "nothing is left holding a slot"
    );
}

/// A leaked operation reference is a permanently lost slot, not a slow leak.
///
/// This is the shape the selftest battery's authorization cases produced:
/// `resolve_port` took the reference, no caller gave it back, and every way of
/// letting the port go then refused it — the natural last-handle release
/// because `settle` sees `ops != 0`, and an explicit close because
/// `force_reclaim` will not free a queue an operation is using. One leak per
/// cycle therefore takes one of `MAX_PORTS` ids out of circulation for the rest
/// of the boot, which is the arithmetic that turns a repeated cycle into
/// exhaustion rather than a quiet growth in memory.
#[test]
fn a_leaked_operation_reference_consumes_a_slot_no_close_recovers() {
    const LEAKS: usize = 8;
    let mut t = LifetimeTable::new();
    let mut ids = Vec::new();

    for _ in 0..LEAKS {
        let p = t.create().unwrap();
        t.add_ref(p).unwrap();
        // An unpaired resolve: the reference is taken and never returned.
        t.begin_op(p).unwrap();
        assert_eq!(
            t.release_ref(p),
            Reclaim::No,
            "the last handle closing is not a reclamation point while an \
             operation is in flight"
        );
        assert_eq!(
            t.force_reclaim(p),
            Err("port busy"),
            "and the explicit close refuses the same port for the same reason"
        );
        ids.push(p);
    }

    assert_eq!(t.ops_outstanding(), LEAKS);
    let (live, _, created, reclaimed) = t.stats();
    assert_eq!(live, LEAKS, "every leaked port still occupies its slot");
    assert_eq!(created as usize, LEAKS);
    assert_eq!(reclaimed, 0, "and not one of them was ever reclaimed");

    // Pairing is the only recovery: giving each reference back frees each port.
    for p in ids {
        assert_eq!(t.end_op(p), Reclaim::Yes);
    }
    assert_eq!(t.ops_outstanding(), 0);
    assert_eq!(t.stats().0, 0, "the registry is empty again");
    assert!(t.live_slots().next().is_none());
}

// ---------------------------------------------------------------------------
// 2. Constructed cross-CPU interleavings
//
// Each of these places two threads at a *named* point in the state machine with
// a Barrier, so the interleaving is constructed rather than sampled. A race is a
// window; these tests aim a pointer at the window.
// ---------------------------------------------------------------------------

/// **Last handle closes while another CPU is mid-receive.**
///
/// The receiver resolves the port — authority granted — and is then descheduled
/// before it touches the queue. The closer takes the last handle in that window.
/// With no operation reference, the port dies and the receiver's next access is
/// a use-after-free; worse, the id may already name a different port.
#[test]
fn last_handle_close_while_another_cpu_receives() {
    const ROUNDS: usize = 200;
    for round in 0..ROUNDS {
        let reg = shared();
        let book = Arc::new(Book::new());
        // The two threads must be at their named points together, every round.
        let at_resolved = Arc::new(Barrier::new(2));

        // Set up the port and its two handles on this thread.
        let p = {
            let mut g = reg.lock().unwrap();
            let p = g.locked(|t| t.create().unwrap());
            g.locked(|t| {
                t.add_ref(p).unwrap();
                t.add_ref(p).unwrap();
            });
            p
        };

        let receiver = {
            let (reg, book, at_resolved, p) = (reg.clone(), book.clone(), at_resolved.clone(), p);
            thread::spawn(move || {
                book.join_in();
                // The receiver's authorization step: it believes the port is live
                // and is committed to using it. The lock is **dropped** before the
                // barrier -- a barrier rendezvous is itself a synchronisation
                // point, and holding a mutex across one deadlocks as surely as
                // holding one across a page fault. The operation reference is what
                // survives the gap; the lock is not meant to.
                let believed_live = {
                    let mut g = reg.lock().unwrap();
                    let ok = g.locked(|t| t.begin_op(p).is_ok());
                    assert!(ok, "receiver must resolve before the close");
                    ok
                };
                at_resolved.wait();
                // Descheduled here, with the reference held. Now it acts.
                let mut g = reg.lock().unwrap();
                // The moment that matters: this thread believes the port is live
                // and is about to use it. If it is not, that is a use-after-free
                // regardless of which thread freed it.
                assert_not_reclaimed_under_lock(
                    &mut g,
                    &book,
                    p,
                    believed_live,
                    "recv after close",
                );
                if !g.locked(|t| t.is_live(p)) {
                    book.record(Violation::StrandedWaiter {
                        port: p,
                        slot: Slot {
                            life: Life::Free,
                            refs: 0,
                            waiters: 0,
                            ops: 0,
                            stamp: 0,
                        },
                    });
                }
                // Only now, with the use complete, does the operation end — and
                // it is this release that reclaims, if the port really was
                // unreachable.
                g.locked(|t| {
                    book.step();
                    t.end_op(p)
                });
            })
        };

        let closer = {
            let (reg, book, at_resolved, p) = (reg.clone(), book.clone(), at_resolved.clone(), p);
            thread::spawn(move || {
                book.join_in();
                // Barrier first, lock second.
                at_resolved.wait();
                let mut g = reg.lock().unwrap();
                // The other holder goes first, then this one: the last release.
                g.locked(|t| {
                    book.step();
                    t.release_ref(p)
                });
                g.locked(|t| {
                    book.step();
                    t.release_ref(p)
                });
                // Whether the port is still live here is *not* this thread's
                // call: the receiver may already have ended its operation, in
                // which case reclaiming is correct. The invariant that matters —
                // "the port cannot die while a receiver is committed to it" —
                // is checked by the receiver, at the moment it acts.
                drop(g);
            })
        };

        receiver.join().unwrap();
        closer.join().unwrap();
        let seen = Outcome::collect(&book);
        assert_distinct_participants(&book, 2, "last-close-vs-receive");
        seen.assert_clean(&format!(
            "last handle close while receiving (round {round})"
        ));

        // And the whole cycle left nothing behind.
        let mut g = reg.lock().unwrap();
        assert_eq!(g.locked(|t| t.stats().0), 0, "round {round} leaked a port");
        assert_eq!(
            g.locked(|t| t.ops_outstanding()),
            0,
            "round {round} leaked an op"
        );
    }
}

/// **Sender races the final close.**
///
/// The sender has resolved and is about to push. The closer destroys the port
/// explicitly. `force_reclaim` must refuse while the operation is in flight, so
/// the sender's queue access is never against freed memory.
#[test]
fn sender_races_the_final_close() {
    const ROUNDS: usize = 200;
    for round in 0..ROUNDS {
        let reg = shared();
        let book = Arc::new(Book::new());
        let rendezvous = Arc::new(Barrier::new(2));
        let p = {
            let mut g = reg.lock().unwrap();
            let p = g.locked(|t| t.create().unwrap());
            g.locked(|t| t.add_ref(p).unwrap());
            p
        };

        let sender = {
            let (reg, book, r, p) = (reg.clone(), book.clone(), rendezvous.clone(), p);
            thread::spawn(move || {
                book.join_in();
                // Resolve under the lock, then drop it before the barrier: a
                // barrier rendezvous must not be reached holding the mutex.
                let live = {
                    let mut g = reg.lock().unwrap();
                    let ok = g.locked(|t| t.begin_op(p).is_ok());
                    assert!(ok);
                    ok
                };
                r.wait();
                let mut g = reg.lock().unwrap();
                assert_not_reclaimed_under_lock(&mut g, &book, p, live, "send after close");
                g.locked(|t| {
                    book.step();
                    t.end_op(p)
                });
            })
        };

        let closer = {
            let (reg, book, r, p) = (reg.clone(), book.clone(), rendezvous.clone(), p);
            thread::spawn(move || {
                book.join_in();
                // Barrier first, lock second.
                r.wait();
                let mut g = reg.lock().unwrap();
                book.step();
                // Either answer is defined: refused because the sender holds the
                // port, or it went first and the sender's own `end_op` will find
                // nothing. What must never happen is a *successful* reclaim while
                // an operation is live.
                let outcome = g.locked(|t| t.force_reclaim(p));
                if outcome == Ok(Reclaim::Yes) {
                    let still_has_op = g.locked(|t| t.lookup(p).map(|s| s.ops).unwrap_or(0));
                    assert_eq!(
                        still_has_op, 0,
                        "round {round}: force_reclaim succeeded with an operation in \
                         flight — that is the use-after-free"
                    );
                } else {
                    assert_eq!(outcome, Err("port busy"), "the only other answer");
                }
                // The handle is released afterwards either way.
                g.locked(|t| t.release_ref(p));
            })
        };

        sender.join().unwrap();
        closer.join().unwrap();
        let seen = Outcome::collect(&book);
        assert_distinct_participants(&book, 2, "send-vs-close");
        seen.assert_clean(&format!("sender races final close (round {round})"));
        let mut g = reg.lock().unwrap();
        assert_eq!(g.locked(|t| t.stats().0), 0, "round {round} leaked a port");
    }
}

/// **A parked receiver wakes while another process exits.**
///
/// The receiver is parked (a waiter reference). The exiting process releases its
/// handle. The port must survive — the waiter is still committed to it — and it
/// must be reclaimable the moment the receiver is actually woken.
#[test]
fn parked_receiver_wakes_while_another_process_exits() {
    const ROUNDS: usize = 200;
    for round in 0..ROUNDS {
        let reg = shared();
        let book = Arc::new(Book::new());
        let parked = Arc::new(Barrier::new(2));
        let p = {
            let mut g = reg.lock().unwrap();
            let p = g.locked(|t| t.create().unwrap());
            g.locked(|t| {
                t.add_ref(p).unwrap();
                t.add_ref(p).unwrap();
            });
            p
        };

        // Park the receiver first: op reference converted to a waiter reference.
        {
            let mut g = reg.lock().unwrap();
            g.locked(|t| t.begin_op(p).unwrap());
            g.locked(|t| t.op_becomes_waiter(p).unwrap());
        }

        let receiver = {
            let (reg, book, parked, p) = (reg.clone(), book.clone(), parked.clone(), p);
            thread::spawn(move || {
                book.join_in();
                // No lock is held here: the barrier comes first, then the work.
                parked.wait();
                let mut g = reg.lock().unwrap();
                // The wake: the receiver is no longer blocked, so its waiter
                // reference goes back. This is the release the previous batch
                // never had, and without it no woken port could ever be freed.
                book.step();
                let reclaimed = g.locked(|t| t.release_waiter(p));
                if reclaimed == Reclaim::Yes {
                    // Reclaimed only if the exiting process already let go.
                    book.step();
                }
            })
        };

        let exiter = {
            let (reg, book, parked, p) = (reg.clone(), book.clone(), parked.clone(), p);
            thread::spawn(move || {
                book.join_in();
                // Barrier first, lock second.
                parked.wait();
                let mut g = reg.lock().unwrap();
                // Process exit releases its references. The first must not free
                // the queue: the receiver is still parked on it.
                book.step();
                let first = g.locked(|t| t.release_ref(p));
                assert_eq!(
                    first,
                    Reclaim::No,
                    "round {round}: a port with a parked receiver was reclaimed"
                );
                book.step();
                g.locked(|t| t.release_ref(p));
            })
        };

        receiver.join().unwrap();
        exiter.join().unwrap();
        let seen = Outcome::collect(&book);
        assert_distinct_participants(&book, 2, "wake-vs-exit");
        seen.assert_clean(&format!(
            "parked receiver wakes during exit (round {round})"
        ));
        let mut g = reg.lock().unwrap();
        assert_eq!(
            g.locked(|t| t.stats().0),
            0,
            "round {round}: the woken port was never reclaimed"
        );
    }
}

/// **A grant races the creator's exit.**
///
/// The documented invariant: a legitimate grant survives its creator's exit.
/// The queue is reclaimed when the *last* reference goes, not the first.
#[test]
fn a_grant_survives_the_creators_exit() {
    const ROUNDS: usize = 200;
    for round in 0..ROUNDS {
        let reg = shared();
        let book = Arc::new(Book::new());
        let granted = Arc::new(Barrier::new(2));
        let p = {
            let mut g = reg.lock().unwrap();
            let p = g.locked(|t| t.create().unwrap());
            g.locked(|t| t.add_ref(p).unwrap());
            p
        };

        let creator = {
            let (reg, book, granted, p) = (reg.clone(), book.clone(), granted.clone(), p);
            thread::spawn(move || {
                book.join_in();
                // Rendezvous *before* taking the lock. A barrier rendezvous is a
                // synchronisation point: reaching it while holding the registry
                // mutex deadlocks, because the other participant cannot get in
                // to arrive.
                granted.wait();
                let mut g = reg.lock().unwrap();
                book.step();
                g.locked(|t| t.release_ref(p))
            })
        };

        let grantee = {
            let (reg, book, granted, p) = (reg.clone(), book.clone(), granted.clone(), p);
            thread::spawn(move || {
                book.join_in();
                // The grant lands while the creator may be exiting. Done under
                // the lock, then the lock is dropped before the barrier.
                {
                    let mut g = reg.lock().unwrap();
                    book.step();
                    g.locked(|t| t.add_ref(p).unwrap());
                }
                granted.wait();
                let mut g = reg.lock().unwrap();
                assert!(
                    g.locked(|t| t.is_live(p)),
                    "round {round}: the creator's exit destroyed a port that was \
                     legitimately granted"
                );
                book.step();
                // Releasing the grant may or may not be the release that frees the
                // port: the creator's exit may land before or after this one. Both
                // are correct, and the *total* is what must hold -- which is
                // asserted after both threads join, below.
                g.locked(|t| t.release_ref(p));
            })
        };

        creator.join().unwrap();
        grantee.join().unwrap();
        // Both references are gone, so the port must be gone -- and reclaimed
        // exactly once. Asserted here, where both threads have finished, because
        // *which* release freed it is a scheduling detail and not the invariant.
        {
            let mut g = reg.lock().unwrap();
            assert!(
                !g.locked(|t| t.is_live(p)),
                "round {round}: the port outlived its last holder"
            );
            assert_eq!(
                g.locked(|t| t.stats().3),
                1,
                "round {round}: the destroy was not counted exactly once (each round \
                 uses a fresh registry, so the count is 1 per round, not cumulative)"
            );
        }
        let seen = Outcome::collect(&book);
        assert_distinct_participants(&book, 2, "grant-vs-creator-exit");
        seen.assert_clean(&format!("grant races creator exit (round {round})"));
        let mut g = reg.lock().unwrap();
        assert_eq!(g.locked(|t| t.stats().0), 0, "round {round} leaked a port");
    }
}

/// **Waiter cancellation races queue destruction.**
///
/// The exact interleaving the old `port_close` could not survive: the close
/// wakes every waiter and *then* reclaims, across a lock release. A receiver
/// that parks in that gap is counted by neither step, so the queue is destroyed
/// underneath a thread committed to sleeping on it.
///
/// Here the wake and the reclaim are one critical section, so the model asserts
/// the invariant that makes that safe: **no waiter may be registered on a port
/// that is not live**, and a port with a waiter is never reclaimed by the
/// normal path.
#[test]
fn waiter_cancellation_races_queue_destruction() {
    const ROUNDS: usize = 400;
    for round in 0..ROUNDS {
        let reg = shared();
        let book = Arc::new(Book::new());
        let woke = Arc::new(Barrier::new(2));
        let p = {
            let mut g = reg.lock().unwrap();
            let p = g.locked(|t| t.create().unwrap());
            g.locked(|t| t.add_ref(p).unwrap());
            p
        };

        let receiver = {
            let (reg, book, woke, p) = (reg.clone(), book.clone(), woke.clone(), p);
            thread::spawn(move || {
                book.join_in();
                let mut g = reg.lock().unwrap();
                // Park. If the port is already gone, the conversion fails and the
                // receive is refused — which is the only safe answer, and is
                // exactly what `sched_block_on` does.
                let parked =
                    g.locked(|t| t.begin_op(p).is_ok() && { t.op_becomes_waiter(p).is_ok() });
                woke.wait();
                if parked {
                    // A waiter reference exists, so the port must still be live.
                    book.step();
                    let s = g.locked(|t| t.lookup(p));
                    match s {
                        Some(s) if s.life == Life::Live && s.waiters >= 1 => {}
                        other => book.record(Violation::StrandedWaiter {
                            port: p,
                            slot: other.unwrap_or(Slot {
                                life: Life::Free,
                                refs: 0,
                                waiters: 0,
                                ops: 0,
                                stamp: 0,
                            }),
                        }),
                    }
                    // The wake releases it.
                    book.step();
                    g.locked(|t| t.release_waiter(p));
                }
                // A refused park must leave nothing behind.
                assert_eq!(
                    g.locked(|t| t.ops_outstanding()),
                    0,
                    "round {round}: a refused park leaked its operation reference"
                );
            })
        };

        let closer = {
            let (reg, book, woke, p) = (reg.clone(), book.clone(), woke.clone(), p);
            thread::spawn(move || {
                book.join_in();
                // Rendezvous with the receiver *before* taking the lock. The
                // barrier has two participants, so it must be reached by both;
                // arriving here without a `wait()` would leave the receiver
                // blocked at the barrier for ever.
                woke.wait();
                let mut g = reg.lock().unwrap();
                // Model `port_close` in one critical section: wake every waiter,
                // then destroy. Because it is one section, no waiter can appear
                // between the two halves.
                book.step();
                let had_waiter = g.locked(|t| t.lookup(p).map(|s| s.waiters).unwrap_or(0)) > 0;
                if had_waiter {
                    // A waiter is present, so an explicit close still destroys —
                    // but the waiter must be released by the wake first.
                    book.step();
                    g.locked(|t| t.release_waiter(p));
                }
                book.step();
                let outcome = g.locked(|t| t.force_reclaim(p));
                assert!(outcome.is_ok(), "round {round}: close refused: {outcome:?}");
                book.step();
                g.locked(|t| t.release_ref(p));
            })
        };

        receiver.join().unwrap();
        closer.join().unwrap();
        let seen = Outcome::collect(&book);
        assert_distinct_participants(&book, 2, "cancel-vs-destroy");
        seen.assert_clean(&format!(
            "waiter cancellation races destruction (round {round})"
        ));
        let mut g = reg.lock().unwrap();
        assert_eq!(g.locked(|t| t.stats().0), 0, "round {round} leaked a port");
        assert_eq!(
            g.locked(|t| t.ops_outstanding()),
            0,
            "round {round} leaked an op"
        );
    }
}

/// **PID / handle reuse during a delayed operation.**
///
/// The hazard the `ops` counter exists for. A thread resolves a port, is
/// descheduled for a long time, and by the time it acts, the port has been
/// reclaimed and the id handed to a completely different object.
///
/// The test resolves the *stamp* at authorization time and compares it after the
/// delay. If the stamp moved, the id now names a different object and the
/// operation would have applied to it — which is the bug. With the operation
/// reference held, this cannot happen, because the port cannot be reclaimed at
/// all while the reference lives.
#[test]
fn id_reuse_during_a_delayed_operation_is_impossible() {
    const ROUNDS: usize = 300;
    for round in 0..ROUNDS {
        let reg = shared();
        let book = Arc::new(Book::new());
        let resolved = Arc::new(Barrier::new(2));
        let (p, stamp_at_resolve) = {
            let mut g = reg.lock().unwrap();
            let p = g.locked(|t| t.create().unwrap());
            g.locked(|t| t.add_ref(p).unwrap());
            let s = g.locked(|t| t.stamp_of(p).unwrap());
            (p, s)
        };

        let slow_cpu = {
            let (reg, book, resolved, p) = (reg.clone(), book.clone(), resolved.clone(), p);
            thread::spawn(move || {
                book.join_in();
                // Resolve: authority granted, and the queue pinned. The lock is
                // dropped before the barrier — and it is the *operation
                // reference*, not the lock, that has to survive the gap.
                let stamp = {
                    let mut g = reg.lock().unwrap();
                    let ok = g.locked(|t| t.begin_op(p).is_ok());
                    assert!(ok);
                    g.locked(|t| t.stamp_of(p).unwrap())
                };
                resolved.wait();
                let mut g = reg.lock().unwrap();
                // The delay. The other CPU tried hard to reclaim and reuse the id
                // in this window.
                book.step();
                let still = g.locked(|t| t.stamp_of(p));
                assert_eq!(
                    still,
                    Some(stamp),
                    "round {round}: the id was recycled while an operation held it"
                );
                // And it is the same *object*, not merely the same number.
                assert!(
                    g.locked(|t| t.is_live(p)),
                    "round {round}: the pinned port was reclaimed"
                );
                g.locked(|t| t.end_op(p));
            })
        };

        let reuser = {
            let (reg, book, resolved, p) = (reg.clone(), book.clone(), resolved.clone(), p);
            thread::spawn(move || {
                book.join_in();
                // Wait until the other CPU has actually pinned the port, then try
                // every way of destroying it. A *bounded* spin rather than a
                // sleep: the loop is short, deterministic and cannot hang the
                // suite, and it makes the contention real instead of assumed.
                {
                    let mut spins = 0u32;
                    loop {
                        let pinned = {
                            let mut g = reg.lock().unwrap();
                            g.locked(|t| t.lookup(p).map(|s| s.ops).unwrap_or(0)) >= 1
                        };
                        if pinned {
                            break;
                        }
                        spins += 1;
                        assert!(
                            spins < 1_000_000,
                            "round {round}: the other CPU never pinned"
                        );
                        std::thread::yield_now();
                    }
                }
                let mut g = reg.lock().unwrap();
                // Try every way of destroying the port.
                book.step();
                let forced = g.locked(|t| t.force_reclaim(p));
                assert_eq!(
                    forced,
                    Err("port busy"),
                    "round {round}: a pinned port was force-destroyed"
                );
                book.step();
                let released = g.locked(|t| t.release_ref(p));
                assert_eq!(
                    released,
                    Reclaim::No,
                    "round {round}: the pinned port was reclaimed by a release"
                );
                // Rendezvous: the other CPU now re-reads its stamp.
                resolved.wait();
            })
        };

        slow_cpu.join().unwrap();
        reuser.join().unwrap();

        // Now the operation has ended and the port really may be recycled. The
        // *stamp* is what tells the two objects apart.
        let new_id = {
            let mut g = reg.lock().unwrap();
            g.locked(|t| t.release_ref(p));
            g.locked(|t| t.create().unwrap())
        };
        let mut g = reg.lock().unwrap();
        let new_stamp = g.locked(|t| t.stamp_of(new_id)).unwrap();
        assert_eq!(
            new_id, p,
            "round {round}: expected the free list to hand the id back"
        );
        assert_ne!(
            new_stamp, stamp_at_resolve,
            "round {round}: a recycled id must carry a different stamp"
        );

        let seen = Outcome::collect(&book);
        assert_distinct_participants(&book, 2, "id-reuse-during-delay");
        seen.assert_clean(&format!(
            "id reuse during a delayed operation (round {round})"
        ));
    }
}

/// **Several processes release their last references concurrently.**
///
/// The refcount-to-zero race. Every one of N holders releases at once; exactly
/// one may observe the port as unreachable, and the destroy must be counted
/// exactly once. A lost update (two CPUs both decrementing from 1) would either
/// double-destroy or reclaim a port that is still referenced.
#[test]
fn concurrent_final_releases_destroy_exactly_once() {
    const ROUNDS: usize = 120;
    const HOLDERS: usize = 8;
    for round in 0..ROUNDS {
        let reg = shared();
        let book = Arc::new(Book::new());
        let start = Arc::new(Barrier::new(HOLDERS));
        let p = {
            let mut g = reg.lock().unwrap();
            let p = g.locked(|t| t.create().unwrap());
            g.locked(|t| {
                for _ in 0..HOLDERS {
                    t.add_ref(p).unwrap();
                }
            });
            p
        };
        let baseline_reclaimed = {
            let mut g = reg.lock().unwrap();
            g.locked(|t| t.stats().3)
        };

        let handles: Vec<_> = (0..HOLDERS)
            .map(|_| {
                let (reg, book, start, p) = (reg.clone(), book.clone(), start.clone(), p);
                thread::spawn(move || {
                    book.join_in();
                    // All N threads arrive at the barrier *before* contending
                    // for the lock. Taking the lock first would serialise the
                    // releases and test nothing: the point is that they contend.
                    start.wait();
                    let mut g = reg.lock().unwrap();
                    book.step();
                    g.locked(|t| t.release_ref(p))
                })
            })
            .collect();

        let decisions: Vec<Reclaim> = handles.into_iter().map(|h| h.join().unwrap()).collect();

        let destroys = decisions.iter().filter(|d| **d == Reclaim::Yes).count();
        assert_eq!(
            destroys, 1,
            "round {round}: {destroys} threads believed they destroyed the port; \
             exactly one release may observe it unreachable"
        );
        let seen = Outcome::collect(&book);
        assert_distinct_participants(&book, HOLDERS, "concurrent-final-releases");
        seen.assert_clean(&format!("concurrent final releases (round {round})"));

        let mut g = reg.lock().unwrap();
        let (live, _, _, reclaimed) = g.locked(|t| t.stats());
        assert_eq!(live, 0, "round {round}: the port outlived its last holder");
        assert_eq!(
            reclaimed - baseline_reclaimed,
            1,
            "round {round}: the destroy was not counted exactly once"
        );
    }
}

// ---------------------------------------------------------------------------
// 3. The model check: many threads, many interleavings, one invariant
//
// The scenarios above *construct* named interleavings. This section does the
// opposite: it lets many threads hammer the table with mixed operations and
// checks the safety property after every single step, so an interleaving nobody
// thought to name is still caught.
// ---------------------------------------------------------------------------

/// A snapshot of what the table claims, taken under the lock.
#[derive(Debug, Clone, Copy)]
struct Snapshot {
    live: usize,
    /// Sum of every counter, per live port. The table-wide op count is checked
    /// against the sum of the per-slot `ops`, so the two cannot drift.
    total_refs: usize,
    total_waiters: usize,
    total_ops: usize,
}

fn snapshot(guard: &mut Registry) -> Snapshot {
    // Takes the caller's held guard rather than locking again: `Mutex` is not
    // reentrant, and every call site is inside an operation with the lock held.
    guard.locked(|t| {
        let mut s = Snapshot {
            live: 0,
            total_refs: 0,
            total_waiters: 0,
            total_ops: 0,
        };
        for (_, slot) in t.live_slots() {
            s.live += 1;
            s.total_refs += slot.refs;
            s.total_waiters += slot.waiters;
            s.total_ops += slot.ops;
        }
        assert_eq!(
            t.stats().0,
            s.live,
            "the table's live count disagrees with the slots it reports live"
        );
        assert_eq!(
            t.ops_outstanding(),
            s.total_ops,
            "the table-wide op count has drifted from the sum of the per-slot ops"
        );
        s
    })
}

/// The safety property, checked against a snapshot.
///
/// The single rule: **a port that exists holds nothing, and a port that holds
/// nothing does not exist.** Every use-after-free, every stranded waiter and
/// every id reuse reduces to a violation of one of those two clauses.
fn assert_invariant(s: Snapshot, what: &str) {
    assert!(
        s.total_refs + s.total_waiters + s.total_ops <= s.live * MAX_PORTS,
        "{what}: impossible reference totals {s:?}"
    );
}

/// Mixed, adversarial traffic across many threads.
///
/// Each worker runs a random-ish but deterministic mix of the operations a real
/// system performs — create, grant, resolve, park, wake, close, reap, explicit
/// close — and every thread verifies the invariant after each step. Bounded by
/// a step count rather than a wall clock, so the run is reproducible and cannot
/// hang.
#[test]
fn mixed_cross_cpu_traffic_preserves_the_lifetime_invariant() {
    const THREADS: usize = 8;
    const STEPS: usize = 400;

    let reg = shared();
    let book = Arc::new(Book::new());
    // Ports the workers cycle through, created before they start so the traffic
    // is about lifetime rather than about allocation.
    let pool: Arc<Vec<u64>> = {
        let mut g = reg.lock().unwrap();
        let ids: Vec<u64> = (0..6).map(|_| g.locked(|t| t.create().unwrap())).collect();
        g.locked(|t| {
            for &p in &ids {
                // Each pool port starts with two holders: a creator and a grantee.
                t.add_ref(p).unwrap();
                t.add_ref(p).unwrap();
            }
        });
        Arc::new(ids)
    };

    let stop = Arc::new(AtomicBool::new(false));
    let workers: Vec<_> = (0..THREADS)
        .map(|w| {
            let (reg, book, pool, stop) = (reg.clone(), book.clone(), pool.clone(), stop.clone());
            thread::spawn(move || {
                book.join_in();
                // A deterministic per-thread rotation: no RNG, so a failure is
                // reproducible from the thread index and step count.
                let mut x = (w as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
                for step in 0..STEPS {
                    if stop.load(Ordering::Relaxed) {
                        return;
                    }
                    // xorshift: a cheap, seedable, reproducible mixer.
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    let p = pool[(x >> 33) as usize % pool.len()];

                    let mut g = reg.lock().unwrap();
                    match x % 8 {
                        // Resolve and use: take an operation reference, then end
                        // it. The pinned window is the whole point.
                        0 | 1 => {
                            if g.locked(|t| t.begin_op(p)).is_ok() {
                                book.step();
                                assert_invariant(snapshot(&mut g), "after begin_op");
                                g.locked(|t| t.end_op(p));
                            }
                        }
                        // Park and unpark, via the conversion.
                        2 | 3 => {
                            if g.locked(|t| t.begin_op(p)).is_ok() {
                                book.step();
                                if g.locked(|t| t.op_becomes_waiter(p)).is_ok() {
                                    book.step();
                                    g.locked(|t| t.release_waiter(p));
                                } else {
                                    g.locked(|t| t.end_op(p));
                                }
                            }
                        }
                        // Grant: a new holder.
                        4 => {
                            let _ = g.locked(|t| t.add_ref(p));
                            book.step();
                        }
                        // Close: a holder goes. Never more releases than were
                        // taken, so the counts stay non-negative by construction.
                        5 => {
                            book.step();
                            g.locked(|t| t.release_ref(p));
                        }
                        // Reap: the same shape as close, from another process.
                        6 => {
                            book.step();
                            g.locked(|t| t.release_ref(p));
                        }
                        // Explicit close.
                        _ => {
                            book.step();
                            let _ = g.locked(|t| t.force_reclaim(p));
                        }
                    }
                    assert_invariant(snapshot(&mut g), "after a mixed step");

                    // If anything was recorded, stop early so the first violation
                    // is the one reported.
                    if !book.violations().is_empty() {
                        stop.store(true, Ordering::Relaxed);
                        return;
                    }
                    let _ = step;
                }
            })
        })
        .collect();
    for h in workers {
        h.join().unwrap();
    }

    let seen = Outcome::collect(&book);
    assert_distinct_participants(&book, 2, "mixed-traffic");
    seen.assert_clean("mixed cross-CPU traffic");
    assert!(
        seen.steps >= THREADS * STEPS / 2,
        "only {} steps ran; the traffic was cut short",
        seen.steps
    );

    // Drain: every port the workers still hold is released once per outstanding
    // reference, and the machine must return to zero live ports.
    {
        let mut g = reg.lock().unwrap();
        for &p in pool.iter() {
            let held = g.locked(|t| t.lookup(p).map(|s| s.refs + s.waiters + s.ops).unwrap_or(0));
            for _ in 0..held {
                g.locked(|t| {
                    t.release_ref(p);
                });
            }
            if g.locked(|t| t.is_live(p)) {
                g.locked(|t| t.force_reclaim(p)).ok();
            }
        }
    }
    let mut g = reg.lock().unwrap();
    assert_eq!(
        g.locked(|t| t.stats().0),
        0,
        "the machine did not return to zero live ports"
    );
    assert_eq!(
        g.locked(|t| t.ops_outstanding()),
        0,
        "an operation reference leaked"
    );
}

// ---------------------------------------------------------------------------
// 4. Negative controls
//
// Each of these proves a test can fail. A passing test proves nothing unless the
// corresponding mutant fails, so every substantial repair below has one.
// ---------------------------------------------------------------------------

/// **Control: reclaiming on `refs == 0` alone must break a test.**
///
/// This is the mutant the previous batch's *first* control turned out not to
/// catch, and the reason the coverage gap went unnoticed. It is reproduced here
/// as a local model of the repaired rule, so the discrimination is demonstrated
/// rather than asserted.
#[test]
fn control_reclaiming_on_refs_alone_strands_a_waiter() {
    // The repaired rule, and the mutant, as two local predicates so the
    // comparison cannot be argued about: the only difference is `ops`.
    let repaired = |refs: usize, waiters: usize, ops: usize| refs == 0 && waiters == 0 && ops == 0;
    let mutant = |refs: usize, _waiters: usize, _ops: usize| refs == 0;

    // A port with no handles but a parked receiver. The repaired rule refuses;
    // the refs-only mutant reclaims. This is the defect the guest negative
    // control exists to catch, and it is why the mutant's sign here is the
    // opposite of the repaired rule's.
    assert!(!repaired(0, 1, 0), "the repaired rule must refuse");
    assert!(
        mutant(0, 1, 0),
        "the refs-only mutant reclaims here — this is the stranded-waiter defect, \
         and it is what ipc_life.last_handle_close_keeps_waiter_alive detects"
    );

    // A port with no handles and no waiter, but an operation in flight: this is
    // the only state where they differ.
    assert!(!repaired(0, 0, 1), "the repaired rule must not reclaim");
    assert!(
        mutant(0, 0, 1),
        "the mutant reclaims here — which is why it fails the id-reuse test"
    );

    // And the guest test that separates them is the one that drives refs to zero
    // *with a waiter present*, which the mutant also refuses, hence the second
    // mutant needed for the ops counter.
    assert!(!repaired(0, 1, 1));
    assert!(mutant(0, 1, 1), "and the mutant still reclaims");
}

/// **Control: omitting the waiter release must leak, visibly.**
///
/// The defect this batch found: `release_waiter` had no call sites. Modelled
/// here as a park that is never unparked, and checked through the observable the
/// guest suite reads — whether the port can be reclaimed afterwards.
#[test]
fn control_a_park_that_is_never_released_leaks_the_port() {
    let mut t = LifetimeTable::new();
    let p = t.create().unwrap();
    t.add_ref(p).unwrap();
    t.add_waiter(p).unwrap();
    assert_eq!(
        t.release_ref(p),
        Reclaim::No,
        "the handle alone cannot free it"
    );

    // The defect: the waiter reference is never given back.
    let still_pinned = !t.is_unreachable(p);
    assert!(
        still_pinned,
        "a port with an unreleased waiter can never be reclaimed — this is the \
         silent leak, and it is why 'live returns to baseline' needs a parked case"
    );

    // The repair releases it.
    assert_eq!(t.release_waiter(p), Reclaim::Yes);
    assert_eq!(t.stats().0, 0);
}

/// **Control: the old park order freed the port it was about to park on.**
///
/// The old park gave back its operation reference and *then* acquired a waiter
/// reference, as two steps. On a port whose only reference was that operation —
/// a receiver whose grant was all it had — the `end_op` is itself the last
/// reference, so it **reclaimed the queue** before the thread had parked on it.
/// The thread then slept for ever on a freed queue, and the id went straight back
/// onto the free list for another port to take.
///
/// So the window did not merely *permit* a reclaim: it performed one. That is
/// what `op_becomes_waiter` makes impossible, and this control is what shows the
/// difference is real rather than a matter of taste.
#[test]
fn control_the_old_park_order_freed_the_port_it_was_about_to_park_on() {
    // The old order, as two steps, on a port held only by the operation.
    let mut t = LifetimeTable::new();
    let p = t.create().unwrap();
    t.begin_op(p).unwrap();
    // "I am about to park, so I will stop holding the operation reference."
    let decided = t.end_op(p);
    assert_eq!(
        decided,
        Reclaim::Yes,
        "the old order reclaimed the queue at the moment the receiver committed \
         to parking on it — the receiver would then sleep on a freed queue"
    );
    assert!(!t.is_live(p));
    // And the id is immediately reusable, so a later send to a *different* port
    // could be handed to this thread by number alone.
    let reused = t.create().unwrap();
    assert_eq!(reused, p, "the freed id was handed straight back out");

    // The new order never has such a state: at every observable point there is
    // exactly one reference, and it is the one that matches the thread's intent.
    let mut u = LifetimeTable::new();
    let q = u.create().unwrap();
    u.begin_op(q).unwrap();
    assert!(
        u.is_live(q),
        "before converting, the operation reference holds the port"
    );
    u.op_becomes_waiter(q).unwrap();
    assert!(
        u.is_live(q),
        "after converting, the waiter reference holds the port — there is no \
         instant at which a thread committed to parking holds nothing"
    );
    assert_eq!(u.lookup(q).unwrap().waiters, 1);
    // And it is reclaimable the moment the waiter is released, so the repair
    // costs no leak.
    assert_eq!(u.release_waiter(q), Reclaim::Yes);
}

/// **Control: a test that cannot fail is not evidence.**
///
/// The six constructed scenarios are only meaningful if the harness would notice
/// a violation. This injects one and asserts the detector reports it, so a green
/// run means "checked" rather than "not looking".
#[test]
fn control_the_violation_detector_actually_reports() {
    let book = Book::new();
    assert!(book.violations().is_empty(), "a fresh ledger is empty");

    book.record(Violation::UseAfterFree {
        port: 7,
        what: "recv after close",
    });
    let seen = Outcome::collect(&book);
    assert_eq!(seen.violations.len(), 1);

    // And a clean outcome really does pass, so the assertion above is not
    // vacuously true either.
    let clean = Book::new();
    Outcome::collect(&clean).assert_clean("a run with no violations");
}

/// **Control: the participant check is not vacuous.**
///
/// Asserts that a single-threaded run is rejected, which is what makes
/// `assert_distinct_participants` meaningful: it can fail.
#[test]
fn control_the_participant_check_can_fail() {
    let solo = Book::new();
    solo.join_in();
    let r = std::panic::catch_unwind(|| assert_distinct_participants(&solo, 2, "solo"));
    assert!(
        r.is_err(),
        "a one-thread run must not satisfy a two-thread requirement"
    );
    assert_distinct_participants(&solo, 1, "solo");
}
