//! M2: deterministic interleavings across the handle-slot / device barrier.
//!
//! ## What this module is, and what it is not
//!
//! `kernel/src/fileio.rs` holds the global `FS` lock across the whole device
//! operation. M1
//! (`docs/WORKBUDDY_STORAGE_LOCK_GRAPH_20260930.md` §4.2) argued *from the
//! code* that releasing that lock before the device work admits a durability
//! regression rather than a latency win. `fileio.rs` needs the mount table, a
//! real filesystem and the kernel's own locks, so it cannot be compiled into
//! this host crate and that argument could not be made executable.
//!
//! What *can* run here is the device half, and it is the **real** half: the
//! production `BlockIoSession` (`storage/block/src/session.rs`, included via
//! the same `#[path]` module tree `adapter_flow_tests.rs` uses) over a
//! scripted transport that logs every request and every barrier it is handed.
//! Only two things are modelled:
//!
//!   * the handle-slot table, which is `FileState.open` (`fileio.rs:391-403`)
//!     reduced to a slot array holding the minted handle; and
//!   * the lock discipline — *where* the lock is released relative to the
//!     device work, which is the entire question M1 settled.
//!
//! The explorer then enumerates **every** schedulable interleaving of a
//! `write` and a concurrent `close` on the same slot and checks the invariant
//! on each. That is the point: not one hand-picked trace, but all of them.
//!
//! ## The invariant
//!
//! > If `close(slot)` returns `Flushed` — "the handle was retired and the
//! > device **confirmed** a completed flush" (`fileio.rs:675-676`) — then no
//! > write that resolved its handle from that slot may be handed to the
//! > device after that barrier, and no write may reach the device through a
//! > slot that was retired or re-pointed underneath it.
//!
//! ## What it establishes
//!
//! Under [`Discipline::HoldAcrossBarrier`] (what the kernel does) the
//! violating interleaving is **not schedulable**, and every schedulable
//! interleaving yields one of exactly two coherent outcomes. Under
//! [`Discipline::ReleaseBeforeBarrier`] (the naive narrowing) a violating
//! interleaving **is** schedulable. The second is the negative control M2
//! asks for.
//!
//! ## What this does not claim
//!
//! * It is a **model of the lock discipline**, not an execution of
//!   `kernel/src/fileio.rs`. The device-side ordering and every flush outcome
//!   come from production code; the slot table and the lock placement are
//!   modelled. A guest test that interleaves the real `fileio` path would need
//!   a scheduling hook inside `kernel/src/fileio.rs`, which is `kernel-core`'s
//!   scope — see the handoff's integration dependencies.
//! * `HoldAcrossBarrier` is not asserted to be *necessary* by this module; M1
//!   argues that from the borrow checker and the lock-order table. What is
//!   shown here is that the alternative is not free of correctness cost, so
//!   the hold cannot be traded away as a pure latency fix.
//! * The device never fails, times out or is reset in the explorer. Those are
//!   the session's own host tests (`storage/block/src/session/tests.rs`) and
//!   the tests at the bottom of this file.
//! * No physical device, no cache configuration, no power loss. See
//!   `docs/WORKBUDDY_DEVICE_INTERRUPTION_CONTRACT_20260926.md`.

#![cfg(test)]
#![allow(dead_code)]

use alloc::collections::VecDeque;
use alloc::format;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::RefCell;

use crate::adapter_flow_tests::aios_block::session::{
    BlockIoSession, BlockTransport, DeviceStatus, DmaToken, Op, RawRequest, SubmitError,
    TransportError,
};
use crate::{SyncBehaviour, SyncError};

/// Geometry used throughout: one 512-byte sector per request.
const SECTOR: u32 = 512;
const SECTORS: u64 = 1024;
const ONE_SECTOR: u64 = 1;
const LEN: usize = SECTOR as usize;

/// The slot the concurrent `write`/`close` pair share.
const SLOT_A: usize = 0;
/// A second slot, used only by the serialization characterization.
const SLOT_B: usize = 1;
const SLOTS: usize = 4;

/// A handle value the slot table hands out. In the kernel this is a
/// `aios_vfs::Handle` in the minting filesystem's id space; here it only has
/// to be distinguishable, so identity is what matters, not the value.
type Handle = u64;

// ─────────────────────────────────────────────────────────────────────────
// 1. The device: the real session over a transport that logs what it is given
// ─────────────────────────────────────────────────────────────────────────

/// One thing the device was actually handed, in the order it was handed.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Ev {
    DeviceWrite {
        lba: u64,
    },
    DeviceRead {
        lba: u64,
    },
    /// A flush reached the transport. Its presence is what proves the barrier
    /// was *attempted*: the session refuses a flush on its own preconditions
    /// without ever calling the transport, and a refused flush must not be
    /// counted as a barrier that happened.
    Barrier,
}

/// A device that completes immediately and writes down what it was given.
///
/// "Completes immediately" is the honest model of the kernel's blocking write
/// path: `fileio::write` submits and reaps the completion before it returns,
/// so a handle's write is never left outstanding across the operation
/// boundary. The session still owns the cookie/queue machinery, and `Reap`
/// goes through `poll` rather than being assumed.
struct LoggedTransport {
    depth: usize,
    log: Rc<RefCell<Vec<Ev>>>,
    ready: VecDeque<(u64, DeviceStatus)>,
    behaviour: SyncBehaviour,
}

impl LoggedTransport {
    fn new(depth: usize, behaviour: SyncBehaviour, log: Rc<RefCell<Vec<Ev>>>) -> Self {
        Self {
            depth,
            log,
            ready: VecDeque::new(),
            behaviour,
        }
    }
}

impl BlockTransport for LoggedTransport {
    fn submit(&mut self, req: &RawRequest) -> Result<(), TransportError> {
        if self.ready.len() >= self.depth {
            return Err(TransportError::RingFull);
        }
        self.log.borrow_mut().push(match req.op {
            Op::Write => Ev::DeviceWrite { lba: req.lba },
            Op::Read => Ev::DeviceRead { lba: req.lba },
        });
        self.ready.push_back((req.cookie, DeviceStatus::Ok));
        Ok(())
    }

    fn poll(&mut self) -> Option<(u64, DeviceStatus)> {
        self.ready.pop_front()
    }

    fn reset(&mut self) -> Result<(), TransportError> {
        self.ready.clear();
        Ok(())
    }

    fn flush(&mut self) -> Result<(), SyncError> {
        self.log.borrow_mut().push(Ev::Barrier);
        match self.behaviour {
            SyncBehaviour::Durable => Ok(()),
            SyncBehaviour::Unsupported => Err(SyncError::Unsupported),
            SyncBehaviour::Fails => Err(SyncError::DeviceError),
            SyncBehaviour::NeverCompletes => Err(SyncError::Timeout),
        }
    }

    fn queue_depth(&self) -> usize {
        self.depth
    }
}

type Session = BlockIoSession<LoggedTransport>;

fn session(behaviour: SyncBehaviour) -> (Session, Rc<RefCell<Vec<Ev>>>) {
    let log: Rc<RefCell<Vec<Ev>>> = Rc::new(RefCell::new(Vec::new()));
    let s = BlockIoSession::new(
        LoggedTransport::new(8, behaviour, Rc::clone(&log)),
        SECTOR,
        SECTORS,
        64,
        1,
        false,
    );
    (s, log)
}

// ─────────────────────────────────────────────────────────────────────────
// 2. The modelled half: the slot table and the lock discipline
// ─────────────────────────────────────────────────────────────────────────

/// Where the collection lock is released relative to the device work. This is
/// the only design variable in the module.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Discipline {
    /// What `fileio.rs` does today: one lock spans the handle lookup, the
    /// device work and the completion, so the operation is atomic with
    /// respect to every other file operation.
    HoldAcrossBarrier,
    /// The narrowing M1 §4.2 argues against: copy the entry, release, *then*
    /// do the device work. Modelled so the cost of that choice is a test
    /// result rather than an assertion.
    ReleaseBeforeBarrier,
}

/// What `close` reports. Mirrors `fileio::CloseOutcome` (`fileio.rs:671-685`)
/// for the variants this model can reach: `NoSlot` cannot occur here because
/// the explorer always opens the slot first.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum CloseResult {
    /// Retired, and the device confirmed a completed flush.
    Flushed,
    /// Retired, but the device has no flush capability — deliberately *not*
    /// a confirmation (`fileio.rs:677-680`).
    Unsupported,
    /// Retired, and the flush reported a failure.
    Failed,
}

/// What the concurrent `write` reports.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum WriteResult {
    /// Submitted and reaped; the device was handed the bytes.
    Ok,
    /// The slot was already retired when the write resolved its handle, so
    /// the write failed cleanly and touched no device.
    NotFound,
    Refused(SubmitError),
}

/// One atomic step of a modelled operation.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Act {
    /// Take the collection lock. Schedulable only when it is free.
    Lock,
    /// Release it. Schedulable only by the current owner.
    Unlock,
    /// Read the slot table for this operation's handle.
    Resolve,
    /// Hand the write to the device.
    Submit,
    /// Reap the completion, so the request is no longer outstanding.
    Reap,
    /// `s.open[slot].take()` — the retirement `close_detailed` performs
    /// *before* the device work (`fileio.rs:703`).
    Retire,
    /// The device barrier.
    Flush,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Step {
    act: Act,
    /// Whether this step requires the operation to hold the lock. Ignored for
    /// `Lock`/`Unlock`, which are the transitions themselves.
    needs_lock: bool,
    /// The slot this step acts on, for the acts that touch the table.
    slot: usize,
}

fn step(act: Act, needs_lock: bool, slot: usize) -> Step {
    Step {
        act,
        needs_lock,
        slot,
    }
}

/// The program a `write` runs. The two disciplines differ in exactly one
/// place: whether the device work is inside the lock.
fn write_program(d: Discipline, slot: usize) -> Vec<Step> {
    match d {
        Discipline::HoldAcrossBarrier => alloc::vec![
            step(Act::Lock, false, slot),
            step(Act::Resolve, true, slot),
            step(Act::Submit, true, slot),
            step(Act::Reap, true, slot),
            step(Act::Unlock, false, slot),
        ],
        Discipline::ReleaseBeforeBarrier => alloc::vec![
            step(Act::Lock, false, slot),
            step(Act::Resolve, true, slot),
            step(Act::Unlock, false, slot),
            // Released: the device work now runs unprotected. This is the
            // mutation, and it is the only difference from the arm above.
            step(Act::Submit, false, slot),
            step(Act::Reap, false, slot),
        ],
    }
}

/// The program a `close` runs. Identical under both disciplines: the close's
/// own body — retire, then the barrier — is not what the narrowing changes.
fn close_program(slot: usize) -> Vec<Step> {
    alloc::vec![
        step(Act::Lock, false, slot),
        step(Act::Retire, true, slot),
        step(Act::Flush, true, slot),
        step(Act::Unlock, false, slot),
    ]
}

/// The world the explorer threads through a replay. `BlockIoSession` is not
/// `Clone`, so each interleaving is replayed on a freshly built world rather
/// than by cloning one.
struct World {
    slots: [Option<Handle>; SLOTS],
    session: Session,
    log: Rc<RefCell<Vec<Ev>>>,
    /// Per operation: `None` = has not resolved yet, `Some(None)` = resolved
    /// to nothing, `Some(Some(h))` = resolved to `h`.
    resolved: Vec<Option<Option<Handle>>>,
    aborted: Vec<bool>,
    write_result: Vec<Option<WriteResult>>,
    close_result: Option<CloseResult>,
    lock_owner: Option<usize>,
    /// The most requests the session ever had outstanding at once, sampled
    /// from the session itself rather than counted here, so the serialization
    /// characterization is a statement about production code.
    max_in_flight: usize,
    /// Set when a write hands bytes to the device through a slot whose entry
    /// is no longer the handle that write resolved.
    wrote_through_changed_slot: bool,
}

impl World {
    fn new(programs: &[Vec<Step>]) -> Self {
        let (session, log) = session(SyncBehaviour::Durable);
        let mut slots = [None; SLOTS];
        // The slot table is populated exactly as `open_common` leaves it:
        // the write's slot holds handle 1, the second slot handle 2.
        slots[SLOT_A] = Some(1);
        slots[SLOT_B] = Some(2);
        let n = programs.len();
        Self {
            slots,
            session,
            log,
            resolved: alloc::vec![None; n],
            aborted: alloc::vec![false; n],
            write_result: alloc::vec![None; n],
            close_result: None,
            lock_owner: None,
            max_in_flight: 0,
            wrote_through_changed_slot: false,
        }
    }

    fn drain(&mut self) {
        while self.session.outstanding() != 0 {
            if self.session.poll(Some(0)).is_none() {
                break;
            }
        }
    }

    /// Run one step on behalf of `op`. Returns `false` if the step was not
    /// schedulable in the current state, which kills this branch of the
    /// exploration — a step that needs a lock another operation holds is
    /// simply not taken at that point, and the order that takes the other
    /// operation first is generated separately.
    fn step(&mut self, op: usize, s: Step) -> bool {
        match s.act {
            Act::Lock => {
                if self.lock_owner.is_some() {
                    return false;
                }
                self.lock_owner = Some(op);
            }
            Act::Unlock => {
                if self.lock_owner != Some(op) {
                    return false;
                }
                self.lock_owner = None;
            }
            _ => {
                if s.needs_lock && self.lock_owner != Some(op) {
                    return false;
                }
                if !s.needs_lock && self.lock_owner.is_some() {
                    return false;
                }
                if self.aborted[op] {
                    // The operation already failed its lookup; its remaining
                    // steps run nowhere.
                    return true;
                }
                match s.act {
                    Act::Resolve => {
                        self.resolved[op] = Some(self.slots[s.slot]);
                        if self.slots[s.slot].is_none() {
                            self.aborted[op] = true;
                            self.write_result[op] = Some(WriteResult::NotFound);
                        }
                    }
                    Act::Submit => {
                        // The aliasing check that makes the naive narrowing
                        // detectable: the handle this operation resolved must
                        // still be the one the slot holds. `None` here means
                        // the slot was retired underneath the operation;
                        // `Some(other)` means it was reused.
                        if self.resolved[op] != Some(self.slots[s.slot]) {
                            self.wrote_through_changed_slot = true;
                        }
                        // One DMA token per operation, because the session
                        // refuses a submit whose token it already owns
                        // (`SubmitError::DmaBusy`, session.rs:451-453). A
                        // shared token here would make the *second* operation
                        // be refused rather than overlap, which would hide
                        // the very interleaving this module is about.
                        let token = DmaToken(1 + op as u64);
                        let r = self.session.submit_write(0, ONE_SECTOR, token, LEN, None);
                        match r {
                            Ok(_) => {
                                // Sampled from the session, not counted here:
                                // "how many requests does the device have in
                                // flight" is the session's own bookkeeping.
                                self.max_in_flight =
                                    self.max_in_flight.max(self.session.outstanding());
                            }
                            Err(e) => {
                                self.write_result[op] = Some(WriteResult::Refused(e));
                            }
                        }
                    }
                    Act::Reap => {
                        self.drain();
                        if self.write_result[op].is_none() {
                            self.write_result[op] = Some(WriteResult::Ok);
                        }
                    }
                    Act::Retire => {
                        self.slots[s.slot] = None;
                    }
                    Act::Flush => {
                        self.close_result = Some(match self.session.flush() {
                            Ok(()) => CloseResult::Flushed,
                            Err(SyncError::Unsupported) => CloseResult::Unsupported,
                            Err(_) => CloseResult::Failed,
                        });
                    }
                    Act::Lock | Act::Unlock => unreachable!(),
                }
            }
        }
        true
    }
}

/// Every reason the invariant is violated on a completed replay. Empty means
/// it holds.
///
/// Deliberately reports *why* and reports **all** reasons rather than the
/// first: "the test failed" is not evidence, and a check that stops at the
/// first reason would let a second, different violation hide behind the
/// first — which is exactly how this module's own first draft reported only
/// one of the two symptoms the mutation produces.
fn violations(w: &World) -> Vec<String> {
    let mut out = Vec::new();
    if w.close_result != Some(CloseResult::Flushed) {
        // Only a confirmed barrier carries the durability claim this
        // invariant is about.
        return out;
    }
    let log = w.log.borrow();
    if let Some(barrier) = log.iter().rposition(|e| *e == Ev::Barrier) {
        for (i, e) in log.iter().enumerate() {
            if i > barrier {
                if let Ev::DeviceWrite { lba } = e {
                    out.push(format!(
                        "close reported Flushed, but a write to lba {lba} was handed to the \
                         device at device-log index {i}, after the barrier at index {barrier}"
                    ));
                }
            }
        }
    }
    drop(log);
    if w.wrote_through_changed_slot {
        out.push(
            "close reported Flushed, but a write reached the device through a slot whose entry \
             was retired or re-pointed after that write resolved it"
                .into(),
        );
    }
    out
}

/// Every order in which `n` operations' next steps can be taken, respecting
/// each operation's own program order. `true` = operation 0's next step.
fn interleavings(n_a: usize, n_b: usize) -> Vec<Vec<bool>> {
    let mut out = Vec::new();
    let mut cur = Vec::new();
    fn go(na: usize, nb: usize, cur: &mut Vec<bool>, out: &mut Vec<Vec<bool>>) {
        if na == 0 && nb == 0 {
            out.push(cur.clone());
            return;
        }
        if na > 0 {
            cur.push(true);
            go(na - 1, nb, cur, out);
            cur.pop();
        }
        if nb > 0 {
            cur.push(false);
            go(na, nb - 1, cur, out);
            cur.pop();
        }
    }
    go(n_a, n_b, &mut cur, &mut out);
    out
}

/// The result of replaying one candidate order.
struct Replay {
    /// `None` when the order was not schedulable at some point.
    world: Option<World>,
}

fn replay(programs: &[Vec<Step>], order: &[usize]) -> Replay {
    let mut w = World::new(programs);
    let mut idx = alloc::vec![0usize; programs.len()];
    for &op in order {
        if idx[op] >= programs[op].len() {
            return Replay { world: None };
        }
        let s = programs[op][idx[op]];
        idx[op] += 1;
        if !w.step(op, s) {
            return Replay { world: None };
        }
    }
    Replay { world: Some(w) }
}

/// Expand a two-operation order (`true`/`false` per position) into the
/// operation-index form [`replay`] takes.
fn expand(order: &[bool]) -> Vec<usize> {
    order.iter().map(|a| if *a { 0 } else { 1 }).collect()
}

/// Replay every schedulable interleaving of the two programs and hand each
/// completed world to `f`.
fn for_each_interleaving(programs: &[Vec<Step>], mut f: impl FnMut(&World)) -> usize {
    let orders = interleavings(programs[0].len(), programs[1].len());
    let mut completed = 0;
    for o in &orders {
        if let Some(w) = replay(programs, &expand(o)).world {
            completed += 1;
            f(&w);
        }
    }
    completed
}

// ─────────────────────────────────────────────────────────────────────────
// 3. The current discipline: no schedulable interleaving loses a write
// ─────────────────────────────────────────────────────────────────────────

#[test]
fn the_current_discipline_admits_no_interleaving_that_loses_a_write() {
    let programs = alloc::vec![
        write_program(Discipline::HoldAcrossBarrier, SLOT_A),
        close_program(SLOT_A),
    ];
    let mut found: Vec<String> = Vec::new();
    let completed = for_each_interleaving(&programs, |w| {
        found.extend(violations(w));
    });
    assert!(
        completed > 0,
        "no interleaving was schedulable at all -- the explorer is broken, not the design"
    );
    assert!(
        found.is_empty(),
        "the discipline the kernel uses produced {} violating interleaving(s): {:#?}",
        found.len(),
        found
    );
}

/// The positive half: under the current discipline the outcomes are not
/// merely "no violation", they are *exactly* the two coherent ones. Stated as
/// a set so that a future change which produces some third outcome — a close
/// that refuses, say — fails this test rather than passing it quietly.
#[test]
fn the_current_discipline_yields_exactly_the_two_coherent_outcomes() {
    let programs = alloc::vec![
        write_program(Discipline::HoldAcrossBarrier, SLOT_A),
        close_program(SLOT_A),
    ];
    let mut seen: Vec<(Option<WriteResult>, Option<CloseResult>)> = Vec::new();
    for_each_interleaving(&programs, |w| {
        let pair = (w.write_result[0], w.close_result);
        if !seen.contains(&pair) {
            seen.push(pair);
        }
    });
    seen.sort_by_key(|p| format!("{p:?}"));
    // Compared as a set, not as an ordered list: the *set* is the claim.
    assert_eq!(
        seen.len(),
        2,
        "the current discipline produced {} distinct outcomes, not two: {seen:#?}",
        seen.len()
    );
    assert!(
        seen.contains(&(Some(WriteResult::Ok), Some(CloseResult::Flushed))),
        "the write-went-first outcome is missing: the close's barrier should cover it. {seen:#?}"
    );
    assert!(
        seen.contains(&(Some(WriteResult::NotFound), Some(CloseResult::Flushed))),
        "the close-went-first outcome is missing: the write should resolve nothing and fail \
         cleanly. {seen:#?}"
    );
}

// ─────────────────────────────────────────────────────────────────────────
// 4. The negative control: the naive narrowing violates the invariant
// ─────────────────────────────────────────────────────────────────────────

#[test]
fn releasing_before_the_barrier_admits_a_flushed_close_that_loses_a_write() {
    let programs = alloc::vec![
        write_program(Discipline::ReleaseBeforeBarrier, SLOT_A),
        close_program(SLOT_A),
    ];
    let mut found: Vec<String> = Vec::new();
    let completed = for_each_interleaving(&programs, |w| {
        found.extend(violations(w));
    });
    assert!(completed > 0, "no interleaving was schedulable at all");
    assert!(
        !found.is_empty(),
        "the negative control did NOT violate the invariant -- either the model no longer \
         reproduces M1 section 4.2, or the invariant is no longer discriminating. Both mean \
         this module has stopped being evidence."
    );
    // The mutation must produce *both* symptoms M1 predicts, not just one:
    // the write lands after the confirmed barrier, and it lands through a
    // slot that close retired underneath it.
    assert!(
        found.iter().any(|v| v.contains("after the barrier")),
        "the write-lands-after-the-barrier symptom M1 section 4.2 predicts is missing: {found:#?}"
    );
    assert!(
        found.iter().any(|v| v.contains("retired or re-pointed")),
        "the write-through-a-changed-slot symptom is missing: {found:#?}"
    );
}

/// The discriminator, stated as one assertion: the two disciplines differ in
/// whether a violating interleaving exists at all.
#[test]
fn the_disciplines_are_distinguished_by_violation_existence() {
    fn any_violation(d: Discipline) -> bool {
        let programs = alloc::vec![write_program(d, SLOT_A), close_program(SLOT_A)];
        let mut found = false;
        for_each_interleaving(&programs, |w| {
            if !violations(w).is_empty() {
                found = true;
            }
        });
        found
    }
    assert!(
        !any_violation(Discipline::HoldAcrossBarrier),
        "the current discipline must admit no violating interleaving"
    );
    assert!(
        any_violation(Discipline::ReleaseBeforeBarrier),
        "the mutation must admit a violating interleaving, or it is not a control"
    );
}

// ─────────────────────────────────────────────────────────────────────────
// 5. The cost the hold buys: the device never holds two handles' work at once
// ─────────────────────────────────────────────────────────────────────────

/// M1 §3 named "unnecessary serialization" as the *cost* of holding the
/// collection lock across the device work. That cost is real and this pins
/// its exact shape, so it cannot be re-described later as a bug or waved away
/// as free: under the current discipline the device never has more than one
/// file operation's request in flight, because a second operation cannot take
/// the lock until the first has reaped its completion.
///
/// This is a **characterization**, not a requirement. It is the price, stated
/// as a measurement.
#[test]
fn the_current_discipline_serializes_two_handles_device_work() {
    let programs = alloc::vec![
        write_program(Discipline::HoldAcrossBarrier, SLOT_A),
        write_program(Discipline::HoldAcrossBarrier, SLOT_B),
    ];
    let mut peak = 0usize;
    let completed = for_each_interleaving(&programs, |w| {
        peak = peak.max(w.max_in_flight);
    });
    assert!(completed > 0, "no interleaving was schedulable at all");
    assert_eq!(
        peak, 1,
        "holding the collection lock across the device work should admit at most one \
         in-flight request; observing {peak} means the model is not modelling the hold"
    );

    // And the contrast: with the device work outside the lock, the two
    // handles' requests *can* be in flight together -- which is the latency
    // win the narrowing is for, and why it is tempting.
    let programs = alloc::vec![
        write_program(Discipline::ReleaseBeforeBarrier, SLOT_A),
        write_program(Discipline::ReleaseBeforeBarrier, SLOT_B),
    ];
    let mut peak_mutated = 0usize;
    for_each_interleaving(&programs, |w| {
        peak_mutated = peak_mutated.max(w.max_in_flight);
    });
    assert!(
        peak_mutated > 1,
        "the narrowing was supposed to allow overlap; observing {peak_mutated} means the two \
         arms of this test are not actually different"
    );
}

// ─────────────────────────────────────────────────────────────────────────
// 6. Real-session tests for the interleavings the model does not cover
// ─────────────────────────────────────────────────────────────────────────

/// A failed flush must not poison the request path. The session's own tests
/// cover "a failed session refuses to flush"; this is the other direction --
/// after a flush the device refused, a subsequent operation still works and
/// still reports its own outcome, rather than inheriting the failure.
#[test]
fn a_failed_flush_does_not_poison_the_next_operation() {
    let (mut s, log) = session(SyncBehaviour::Fails);

    assert_eq!(s.flush(), Err(SyncError::DeviceError));
    assert_eq!(
        log.borrow().iter().filter(|e| **e == Ev::Barrier).count(),
        1,
        "the refused flush should still have reached the transport once"
    );

    // A write after the failure must still be handed to the device and reap.
    let id = s
        .submit_write(0, ONE_SECTOR, DmaToken(7), LEN, None)
        .expect("a write after a failed flush must still be accepted");
    while s.outstanding() != 0 {
        assert!(s.poll(Some(0)).is_some(), "the write never completed");
    }
    let _ = id;
    assert_eq!(
        log.borrow()
            .iter()
            .filter(|e| matches!(e, Ev::DeviceWrite { .. }))
            .count(),
        1,
        "the write after a failed flush did not reach the device"
    );

    // And the failure is reported again, not silently upgraded to success.
    assert_eq!(
        s.flush(),
        Err(SyncError::DeviceError),
        "a second flush must report the device's failure again, not remember a success"
    );
}

/// Two operations on the same handle, run to completion in program order,
/// keep their order on the device and get distinct cookies. This is the
/// sequential case the guest tests already drive; it is here because the
/// explorer's atomicity argument is only meaningful if the *un*-interleaved
/// path is sound.
#[test]
fn two_operations_on_one_handle_keep_program_order() {
    let (mut s, log) = session(SyncBehaviour::Durable);
    let mut ids = Vec::new();
    for lba in 0..2u64 {
        let id = s
            .submit_write(lba, ONE_SECTOR, DmaToken(10 + lba), LEN, None)
            .expect("write refused");
        while s.outstanding() != 0 {
            assert!(s.poll(Some(0)).is_some());
        }
        ids.push(id);
    }
    assert_ne!(ids[0], ids[1], "request ids must not be reused");
    let writes: Vec<u64> = log
        .borrow()
        .iter()
        .filter_map(|e| match e {
            Ev::DeviceWrite { lba } => Some(*lba),
            _ => None,
        })
        .collect();
    assert_eq!(
        writes,
        alloc::vec![0, 1],
        "the device must see the two writes in the order the handle issued them"
    );
}

/// A flush is refused, and nothing reaches the device, while this session
/// still owns an un-reaped request. This is the *second*, independent guard
/// M1 notes: even if the collection lock were released, a flush issued while
/// the closer's own write is outstanding cannot silently cover it. Pinned
/// here so a future change cannot quietly drop it and leave only the lock.
#[test]
fn an_unreaped_write_makes_the_barrier_refuse_rather_than_cover_nothing() {
    let (mut s, log) = session(SyncBehaviour::Durable);
    s.submit_write(0, ONE_SECTOR, DmaToken(3), LEN, None)
        .expect("write refused");
    assert_eq!(
        s.flush(),
        Err(SyncError::Busy),
        "a flush over the session's own outstanding write must be refused"
    );
    assert!(
        !log.borrow().contains(&Ev::Barrier),
        "a refused flush must not have reached the transport -- a barrier that did not \
         happen must not be logged as one"
    );
    // After reaping, the same flush is accepted, and now it really happens.
    while s.outstanding() != 0 {
        assert!(s.poll(Some(0)).is_some());
    }
    assert_eq!(s.flush(), Ok(()));
    assert!(log.borrow().contains(&Ev::Barrier));
}

/// A device without a flush capability must not yield a confirmed close. The
/// distinction is the whole reason `SyncError` is not a `bool`
/// (`storage/block/src/lib.rs:60-70`), and it is what `CloseOutcome::
/// is_confirmed` reads (`fileio.rs:691-693`).
#[test]
fn an_unsupported_flush_is_not_a_confirmed_barrier() {
    let (mut s, log) = session(SyncBehaviour::Unsupported);
    assert_eq!(s.flush(), Err(SyncError::Unsupported));
    assert!(
        log.borrow().contains(&Ev::Barrier),
        "an unsupported flush still reaches the transport, which is how the device \
         reports that it has no capability"
    );
}

/// A timed-out flush leaves the outcome unknown and must not be reported as a
/// confirmation; a later flush on the same session is a separate outcome.
#[test]
fn a_timed_out_barrier_is_not_a_confirmation() {
    let (mut s, _log) = session(SyncBehaviour::NeverCompletes);
    assert_eq!(s.flush(), Err(SyncError::Timeout));
    assert!(
        !matches!(s.flush(), Ok(())),
        "a device that never completes a flush must never yield a confirmed one"
    );
}
