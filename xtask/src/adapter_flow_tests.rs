//! A2: mixed-I/O exercise of the composed production flow.
//!
//! The kernel's `BlockPort` (adapter.rs) needs MMIO and the physical
//! allocator, so it cannot run on the host. This module instead wires the
//! two **real** production pieces the adapter composes — `BlockIoSession`
//! (compiled in via `#[path]`, exactly as the kernel uses it) and the
//! `DmaPoolState` lifecycle machine — and drives them through the **same
//! sequence adapter.rs implements**: alloc -> stage -> mark_submitted ->
//! submit -> poll (with stash) -> mark_completed -> payload copy -> release.
//! A `ScriptedTransport` controls the device: completion order, ring depth,
//! read-only media, reset success.
//!
//! Payload bytes live in a shadow map keyed by frame address, since the
//! pool's frames are simulated addresses here. That validates flow-level
//! payload preservation (each request's bytes survive out-of-order
//! completion and land with the right owner); real byte movement is proven
//! separately by the QEMU storage smoke. This limitation is deliberate and
//! labeled.
//!
//! Cookie mirroring: the session assigns `next_cookie` sequentially on every
//! accepted submit (session.rs `submit()`), so the flow mirrors the same
//! counter to know which cookie belongs to which request. The session's own
//! host tests prove cookie uniqueness and staleness rules.

// The `#[path]` include below compiles the kernel's `storage/block` crate into
// this harness, where only the items the flow drives are reached: the rest of
// the crate's public surface is live in its own crate (the `libs` clippy leg
// reports nothing for it) and only looks dead here. Same framing as the
// sibling `*_tests.rs` harnesses.
#![allow(dead_code)]

#[path = "../../storage/block/src/lib.rs"]
pub(crate) mod aios_block;

use crate::dma_state_tests::dma_state::{self, BufferHandle, DmaPoolState, FRAME_BYTES};

use aios_block::recovery::{RecoveryDecision, RecoveryPolicy};
use aios_block::session::{
    BlockIoSession, BlockTransport, Completion, DeviceStatus, DmaToken, Op, RawRequest, ReqStatus,
    RequestId, SubmitError, TransportError,
};
use alloc::collections::{BTreeMap, VecDeque};
use alloc::rc::Rc;
use alloc::vec::Vec;
use core::cell::RefCell;

// session.rs does `use crate::BlockError;`; compiled into xtask the crate
// root is here, so main.rs re-exports this name as crate::BlockError.
pub use aios_block::BlockError;
// Same trick for the sync contract: `session.rs` names `crate::SyncError`,
// and the block crate's own `session/tests.rs` names `crate::SyncBehaviour`.
pub use aios_block::{SyncBehaviour, SyncError};

/// Byte written into a payload frame before every read (adapter.rs's
/// READ_POISON).
const READ_POISON: u8 = 0xA5;

/// State the test manipulates and the transport double obeys.
struct ScriptedShared {
    /// Requests the device currently holds (DMA may target these).
    held: Vec<RawRequest>,
    /// Every request the device ever accepted, oldest first.
    submitted: Vec<RawRequest>,
    /// Completions ready to reap, in the exact order the test queued them.
    done: VecDeque<(u64, DeviceStatus)>,
    /// What the next reset() reports (the device may wedge).
    reset_succeeds: bool,
    reset_calls: usize,
    /// Flushes the device was asked for (so a test can tell a real barrier
    /// from a short-circuited one).
    flush_calls: usize,
    /// What the device answers a flush with.
    flush_result: Result<(), SyncError>,
    /// When set, the flush ring has no capacity: chains the device never
    /// proved it released are still consuming it. Models the real condition
    /// rather than a scripted error code -- and, like the real condition, it
    /// is cleared **only** by an acknowledged reset, never by waiting or by
    /// the caller reaping its own work.
    flush_exhausted: bool,
}

/// Programmable device double: completion order, reset success and media
/// mode are chosen by the test. State lives in a shared cell so the test
/// can script the device while the session owns the transport.
struct ScriptedTransport {
    shared: Rc<RefCell<ScriptedShared>>,
    depth: usize,
    read_only: bool,
}

impl ScriptedTransport {
    fn new(depth: usize, read_only: bool) -> (Self, Rc<RefCell<ScriptedShared>>) {
        let shared = Rc::new(RefCell::new(ScriptedShared {
            held: Vec::new(),
            submitted: Vec::new(),
            done: VecDeque::new(),
            reset_succeeds: true,
            reset_calls: 0,
            flush_calls: 0,
            flush_result: Ok(()),
            flush_exhausted: false,
        }));
        (
            Self {
                shared: Rc::clone(&shared),
                depth,
                read_only,
            },
            shared,
        )
    }
}

impl BlockTransport for ScriptedTransport {
    fn submit(&mut self, req: &RawRequest) -> Result<(), TransportError> {
        let mut s = self.shared.borrow_mut();
        if s.held.len() + s.done.len() >= self.depth {
            return Err(TransportError::RingFull);
        }
        if req.op == Op::Write && self.read_only {
            return Err(TransportError::DeviceError);
        }
        s.held.push(*req);
        s.submitted.push(*req);
        Ok(())
    }

    fn poll(&mut self) -> Option<(u64, DeviceStatus)> {
        self.shared.borrow_mut().done.pop_front()
    }

    fn reset(&mut self) -> Result<(), TransportError> {
        let mut s = self.shared.borrow_mut();
        s.reset_calls += 1;
        if s.reset_succeeds {
            // A reset discards every device-side reference: nothing held,
            // nothing pending may ever surface afterwards.
            s.held.clear();
            s.done.clear();
            // ...and the chains it was still holding are released, so the
            // capacity they consumed comes back. A *refused* reset does not
            // reach here, and must not: that is the whole point.
            s.flush_exhausted = false;
            Ok(())
        } else {
            Err(TransportError::NotReady)
        }
    }

    fn flush(&mut self) -> Result<(), SyncError> {
        let mut s = self.shared.borrow_mut();
        s.flush_calls += 1;
        if s.flush_exhausted {
            // No capacity: chains are still device-owned. Nothing was
            // submitted, and no amount of caller-side reaping changes it.
            return Err(SyncError::Exhausted);
        }
        s.flush_result
    }

    fn queue_depth(&self) -> usize {
        self.depth
    }
}

/// The address of frame `i`.
///
/// One definition, used by both the constructor that builds the pool and the
/// accounting that reads it back, so the two cannot drift apart.
fn frame_addr(i: usize) -> u64 {
    0x1000u64.wrapping_add(0x1000 * i as u64)
}

/// The adapter flow: session + pool + shadow payload memory, wired exactly
/// as `kernel/src/storage/adapter.rs` wires them (see that file's
/// submit_read / try_write / spin_for / poll / finish_read).
struct PortFlow {
    session: BlockIoSession<ScriptedTransport>,
    shared: Rc<RefCell<ScriptedShared>>,
    pool: DmaPoolState,
    /// Simulated frame contents, keyed by frame address.
    shadow: BTreeMap<u64, Vec<u8>>,
    /// Completions set aside while waiting for someone else (the stash).
    stash: VecDeque<Completion>,
    /// Mirrored cookie assignment: sequential per accepted submit.
    cookies: BTreeMap<u64, u64>,
    next_cookie: u64,
    /// req id -> frame address the device holds for it.
    submitted_addr: BTreeMap<u64, u64>,
    /// adapter.rs `BlockPort.recovery` — the **real** policy, not a copy, so
    /// the ladder it decides here is the ladder the kernel runs.
    recovery: RecoveryPolicy,
}

impl PortFlow {
    fn new(frame_count: usize, read_only: bool) -> Self {
        let addrs: Vec<u64> = (0..frame_count).map(frame_addr).collect();
        let (transport, shared) = ScriptedTransport::new(frame_count.max(1), read_only);
        Self {
            session: BlockIoSession::new(transport, 512, 65536, 128, 1, read_only),
            shared,
            pool: DmaPoolState::with_port(3, addrs).unwrap(),
            shadow: BTreeMap::new(),
            stash: VecDeque::new(),
            cookies: BTreeMap::new(),
            next_cookie: 1,
            submitted_addr: BTreeMap::new(),
            recovery: RecoveryPolicy::new(RecoveryPolicy::DEFAULT_MAX_ATTEMPTS),
        }
    }

    fn shadow_fill(&mut self, addr: u64, len: usize, byte: impl Fn(usize) -> u8) {
        self.shadow.insert(addr, (0..len).map(byte).collect());
    }

    fn shadow(&self, addr: u64) -> &[u8] {
        self.shadow.get(&addr).map(|v| v.as_slice()).unwrap_or(&[])
    }

    /// adapter.rs::submit_read — validate, reserve, poison, submit,
    /// mark_submitted. On any refusal the reservation aborts exactly as the
    /// adapter aborts it.
    fn submit_read_async(
        &mut self,
        lba: u64,
        sectors: u64,
        len: usize,
        deadline: Option<u64>,
    ) -> Result<(RequestId, BufferHandle), SubmitError> {
        if len as u64 > FRAME_BYTES as u64 || len as u64 != sectors * 512 {
            return Err(SubmitError::InvalidArg);
        }
        let handle = self.pool.alloc().ok_or(SubmitError::NotReady)?;
        // Poison: a read that transfers nothing must not hand back the
        // previous tenant's bytes.
        self.shadow_fill(handle.addr(), len, |_| READ_POISON);
        let token = DmaToken(handle.addr());
        match self.session.submit_read(lba, sectors, token, len, deadline) {
            Ok(id) => {
                let _ = self.pool.mark_submitted(handle, id.0);
                self.cookies.insert(id.0, self.next_cookie);
                self.next_cookie += 1;
                self.submitted_addr.insert(id.0, handle.addr());
                Ok((id, handle))
            }
            Err(e) => {
                let _ = self.pool.abort(handle);
                Err(e)
            }
        }
    }

    /// adapter.rs::try_write — stage real bytes (never publish recycled
    /// contents), submit, mark_submitted; a ReadOnly refusal aborts the
    /// reservation and the frame is recovered.
    fn try_write(
        &mut self,
        lba: u64,
        sectors: u64,
        payload: &[u8],
    ) -> Result<(RequestId, BufferHandle), SubmitError> {
        let handle = self.pool.alloc().ok_or(SubmitError::NotReady)?;
        self.shadow_fill(handle.addr(), payload.len(), |i| payload[i]);
        let token = DmaToken(handle.addr());
        match self
            .session
            .submit_write(lba, sectors, token, payload.len(), None)
        {
            Ok(id) => {
                let _ = self.pool.mark_submitted(handle, id.0);
                self.cookies.insert(id.0, self.next_cookie);
                self.next_cookie += 1;
                self.submitted_addr.insert(id.0, handle.addr());
                Ok((id, handle))
            }
            Err(e) => {
                let _ = self.pool.abort(handle);
                Err(e)
            }
        }
    }

    /// The device finishes the request `id`: DMA writes `pattern` into the
    /// frame it holds, the request leaves the device's held ring, and the
    /// completion is queued (in any order the test chooses).
    fn device_completes(&mut self, id: RequestId, len: usize, pattern: impl Fn(usize) -> u8) {
        let cookie = self.cookies[&id.0];
        let addr = self.submitted_addr[&id.0];
        self.shadow_fill(addr, len, pattern);
        let mut s = self.shared.borrow_mut();
        let pos = s
            .held
            .iter()
            .position(|r| r.cookie == cookie)
            .expect("device completes a request it does not hold");
        s.held.remove(pos);
        s.done.push_back((cookie, DeviceStatus::Ok));
    }

    /// Queue a raw completion without touching payload (for foreign /
    /// error-completion scenarios). The request leaves the held ring.
    fn device_completes_cookie(&mut self, cookie: u64, status: DeviceStatus) {
        let mut s = self.shared.borrow_mut();
        if let Some(pos) = s.held.iter().position(|r| r.cookie == cookie) {
            s.held.remove(pos);
        }
        s.done.push_back((cookie, status));
    }

    /// Flip what the next device reset() reports.
    fn set_reset_succeeds(&self, ok: bool) {
        self.shared.borrow_mut().reset_succeeds = ok;
    }

    /// The flush ring has no capacity left: chains the device never proved it
    /// released are still consuming it.
    fn exhaust_flush_ring(&self) {
        self.shared.borrow_mut().flush_exhausted = true;
    }

    /// What the device answers a flush with, when the ring has capacity.
    fn set_flush_result(&self, r: Result<(), SyncError>) {
        self.shared.borrow_mut().flush_result = r;
    }

    fn flush_calls(&self) -> usize {
        self.shared.borrow().flush_calls
    }

    fn reset_calls(&self) -> usize {
        self.shared.borrow().reset_calls
    }

    /// adapter.rs::spin_for — bounded polling with a stash for foreign
    /// completions.
    fn spin_for(&mut self, id: RequestId) -> Option<Completion> {
        for _ in 0..10_000 {
            if let Some(pos) = self.stash.iter().position(|c| c.id == id) {
                return self.stash.remove(pos);
            }
            if let Some(c) = self.session.poll(None) {
                if c.id == id {
                    return Some(c);
                }
                // Foreign completion: set aside, never recycle its buffer.
                self.stash.push_back(c);
                continue;
            }
        }
        None
    }

    /// adapter.rs::poll — settle the completion against the lifecycle
    /// before delivering it.
    fn poll(&mut self, now: Option<u64>) -> Option<Completion> {
        let c = match self.stash.pop_front() {
            Some(c) => c,
            None => self.session.poll(now)?,
        };
        match c.status {
            ReqStatus::Ok => {
                let _ = self.pool.mark_completed(c.id.0);
                Some(c)
            }
            ReqStatus::DeviceError | ReqStatus::Reset => {
                if let Ok(bound) = self.pool.mark_completed(c.id.0) {
                    let _ = self.pool.release(bound, c.id.0);
                }
                Some(c)
            }
            ReqStatus::TimedOut | ReqStatus::Canceled => {
                let _ = self.pool.quarantine(c.id.0);
                Some(c)
            }
        }
    }

    /// Payload reaping — guarded by the same ownership rules the adapter's
    /// `pool.bytes` enforces (Completed frames only, generation-bound).
    fn reap(&self, handle: BufferHandle, len: usize) -> Result<&[u8], dma_state::PoolError> {
        self.pool.validate_access(handle, len)?;
        Ok(self.shadow(handle.addr()))
    }

    fn release(&mut self, handle: BufferHandle, req: u64) -> Result<(), dma_state::PoolError> {
        self.pool.release(handle, req)
    }

    /// adapter.rs::note_reset_result — acknowledged-reset reclaim.
    fn note_reset_result(&mut self, ok: bool) -> usize {
        self.pool.reclaim_after_reset(ok)
    }

    /// adapter.rs::recover — **one** bounded attempt to re-establish
    /// quiescence, plus the accounting the adapter reports.
    ///
    /// Mirrored faithfully, including the detail that is easy to get wrong:
    /// the drain below uses `session.poll` **directly**, not `self.poll`, so
    /// the pool is not settled here. On an acknowledged reset the frames were
    /// already returned by `reclaim_after_reset`, and settling them again
    /// through `mark_completed` would be a double reclaim; on a refused reset
    /// the parked requests' frames are still Submitted and are settled later,
    /// when the caller drains the stash through `poll`.
    ///
    /// Returns `(decision, frames_reclaimed, requests_failed)`.
    fn recover(&mut self) -> (RecoveryDecision, usize, usize) {
        if !self.recovery.allows_new_work() {
            // Terminal. Touching the queue here is the unsafe reuse this
            // state exists to prevent, so the attempt is declined.
            return (RecoveryDecision::Unavailable, 0, 0);
        }
        let acknowledged = self.session.reset().is_ok();
        let frames_reclaimed = self.note_reset_result(acknowledged);
        let mut requests_failed = 0usize;
        while let Some(c) = self.session.poll(None) {
            self.stash.push_back(c);
            requests_failed += 1;
        }
        let decision = if acknowledged {
            self.recovery.note_acknowledged()
        } else {
            self.recovery.note_refused()
        };
        (decision, frames_reclaimed, requests_failed)
    }

    /// adapter.rs::flush_blocking — the one place the port triggers recovery,
    /// and the retry-once-on-acknowledgement that follows it.
    fn flush_blocking(&mut self) -> Result<(), SyncError> {
        if !self.recovery.allows_new_work() {
            return Err(SyncError::Reset);
        }
        let mut result = self.session.flush();
        if matches!(result, Err(SyncError::Exhausted)) {
            match self.recover().0 {
                // A flush is idempotent, so submitting it once more is safe.
                RecoveryDecision::Recovered => result = self.session.flush(),
                // The device would not prove it released the chains: the
                // capacity is still gone and the session is no longer in a
                // state where a flush can be ordered at all.
                RecoveryDecision::Retry { .. } | RecoveryDecision::Unavailable => {
                    result = Err(SyncError::Reset)
                }
            }
        }
        result
    }

    fn recovery_failures(&self) -> u32 {
        self.recovery.consecutive_failures()
    }

    fn is_unavailable(&self) -> bool {
        self.recovery.is_unavailable()
    }

    /// Everything a completed cycle must leave exactly as it found it.
    fn accounting(&self) -> Accounting {
        let quarantined = (0..self.pool.capacity())
            .filter(|i| {
                self.pool.state_of(frame_addr(*i)) == Some(dma_state::FrameState::Quarantined)
            })
            .count();
        Accounting {
            capacity: self.pool.capacity(),
            available: self.pool.available(),
            quarantined,
            outstanding: self.session.outstanding(),
            owned_tokens: self.session.owned_tokens().len(),
        }
    }
}

/// The resource accounting one cycle must restore, as one comparable value.
///
/// Grouped rather than checked field by field so a test cannot quietly verify
/// three of the five and call the port stable. The four variable numbers answer
/// four different questions, and none of them implies another:
///
/// * `available` — DMA frames the caller may take. The pool's capacity, in
///   frames, is what bounds concurrent I/O;
/// * `quarantined` — frames the device may still be writing, which no amount of
///   caller-side reaping can recover. This is the number that must not grow
///   with the number of operations;
/// * `outstanding` — requests the session has not finished. A frame can be back
///   while a request is still finishing (a device error), so this is not
///   `capacity - available`;
/// * `owned_tokens` — DMA tokens the session still holds. A token that outlives
///   its request is the leak the pool's generation rules exist to prevent.
///
/// `capacity` is included because a stable port is stable *relative to
/// something*: a pool that shrank to nothing would satisfy "nothing is
/// outstanding" and be useless.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Accounting {
    capacity: usize,
    available: usize,
    quarantined: usize,
    outstanding: usize,
    owned_tokens: usize,
}

impl Accounting {
    /// The state a port that has finished everything it accepted is in.
    fn idle(capacity: usize) -> Accounting {
        Accounting {
            capacity,
            available: capacity,
            quarantined: 0,
            outstanding: 0,
            owned_tokens: 0,
        }
    }
}

fn pattern(seed: u8) -> impl Fn(usize) -> u8 {
    move |i: usize| seed.wrapping_mul(31).wrapping_add(i as u8)
}

// ---------------------------------------------------------------------------
// A2.1 — mixed async reads, out-of-order completion, payload preservation
// ---------------------------------------------------------------------------

#[test]
fn a2_mixed_async_reads_out_of_order_preserve_payloads_and_reclaim() {
    let mut f = PortFlow::new(3, false);

    // Three valid async reads with distinct patterns.
    let (id1, h1) = f.submit_read_async(10, 2, 1024, None).unwrap();
    let (id2, h2) = f.submit_read_async(20, 2, 1024, None).unwrap();
    let (id3, h3) = f.submit_read_async(30, 2, 1024, None).unwrap();
    assert_ne!(h1.addr(), h2.addr());
    assert_ne!(h2.addr(), h3.addr());

    // Bounded backpressure: the pool is exhausted — a fourth submission
    // must wait for a reclaim, not overcommit.
    assert!(f.pool.alloc().is_none());

    // Device completes out of order: R2 first.
    f.device_completes(id2, 1024, pattern(0xB2));
    let c2 = f.spin_for(id2).unwrap();
    assert_eq!(c2.status, ReqStatus::Ok);
    let done2 = f.pool.mark_completed(id2.0).unwrap();
    assert_eq!(done2.addr(), h2.addr());
    // R2's payload is R2's pattern — not R1's or R3's, and not poison.
    let bytes2 = f.reap(done2, 1024).unwrap();
    assert_eq!(bytes2[0], pattern(0xB2)(0));
    assert_eq!(bytes2[1023], pattern(0xB2)(1023));
    assert_ne!(bytes2[0], READ_POISON);
    f.release(done2, id2.0).unwrap();

    // Exactly one slot freed by exactly one legitimate completion.
    assert_eq!(f.pool.available(), 1);

    // R3 completes next, then R1.
    f.device_completes(id3, 1024, pattern(0xC3));
    let _c3 = f.spin_for(id3).unwrap();
    let done3 = f.pool.mark_completed(id3.0).unwrap();
    assert_eq!(f.reap(done3, 1024).unwrap()[0], pattern(0xC3)(0));
    f.release(done3, id3.0).unwrap();

    f.device_completes(id1, 1024, pattern(0xA1));
    let _c1 = f.spin_for(id1).unwrap();
    let done1 = f.pool.mark_completed(id1.0).unwrap();
    assert_eq!(f.reap(done1, 1024).unwrap()[0], pattern(0xA1)(0));
    f.release(done1, id1.0).unwrap();

    // Full recovery.
    assert_eq!(f.pool.available(), 3);

    // A recycled frame serves a new request cleanly (reuse cycle).
    let (id4, h4) = f.submit_read_async(40, 2, 1024, None).unwrap();
    assert_eq!(h4.addr(), h1.addr()); // same-generation reuse is fine
    f.device_completes(id4, 1024, pattern(0xD4));
    let _c4 = f.spin_for(id4).unwrap();
    let done4 = f.pool.mark_completed(id4.0).unwrap();
    assert_eq!(f.reap(done4, 1024).unwrap()[0], pattern(0xD4)(0));
    f.release(done4, id4.0).unwrap();
    assert_eq!(f.pool.available(), 3);
}

// ---------------------------------------------------------------------------
// A2.2 — blocking interleave with a foreign completion delivered exactly once
// ---------------------------------------------------------------------------

#[test]
fn a2_blocking_interleave_stash_delivers_foreign_completion_once() {
    let mut f = PortFlow::new(4, false);

    // Async owner submits A and walks away.
    let (id_a, h_a) = f.submit_read_async(50, 2, 1024, None).unwrap();

    // A "blocking" caller submits B and spins for it.
    let (id_b, _h_b) = f.submit_read_async(60, 2, 1024, None).unwrap();

    // Device finishes A first, then B.
    f.device_completes(id_a, 1024, pattern(0xAA));
    f.device_completes(id_b, 1024, pattern(0xBB));

    // The blocking flow must NOT recycle A's buffer: it stashes A's
    // completion and waits for its own.
    let c_b = f.spin_for(id_b).unwrap();
    assert_eq!(c_b.status, ReqStatus::Ok);
    let done_b = f.pool.mark_completed(id_b.0).unwrap();
    assert_eq!(f.reap(done_b, 1024).unwrap()[0], pattern(0xBB)(0));
    f.release(done_b, id_b.0).unwrap();
    // A is still held: its completion is in the stash, its frame untouched.
    // (Pool of 4: A in flight, B released, two never used.)
    assert_eq!(f.pool.available(), 3);

    // The async owner polls: A's completion is delivered — exactly once,
    // already bound to its frame by poll's settle step.
    let c_a = f.poll(None).unwrap();
    assert_eq!(c_a.id, id_a);
    assert_eq!(c_a.status, ReqStatus::Ok);
    assert_eq!(f.pool.available(), 3); // marked Completed, not yet released
                                       // The owner holds the handle from submit; reaping is authorized because
                                       // poll marked the frame Completed. A second bind is correctly refused.
    assert_eq!(
        f.pool.mark_completed(id_a.0),
        Err(dma_state::PoolError::UnknownRequest)
    );
    assert_eq!(f.reap(h_a, 1024).unwrap()[0], pattern(0xAA)(0));
    f.release(h_a, id_a.0).unwrap();
    assert_eq!(f.pool.available(), 4);

    // And nothing further is pending: no duplicate delivery.
    assert!(f.poll(None).is_none());
    assert!(f.poll(None).is_none());
}

// ---------------------------------------------------------------------------
// A2.3 — timeout quarantines; failed reset keeps; acknowledged reset reclaims
// ---------------------------------------------------------------------------

#[test]
fn a2_timeout_quarantine_and_reset_recovery() {
    let mut f = PortFlow::new(2, false);

    let (id, h) = f.submit_read_async(70, 2, 1024, Some(500)).unwrap();
    // The device never completes in time. The deadline passes: the session
    // marks the request abandoned; the buffer stays device-owned.
    let expired = f.session.expire_deadlines(1_000);
    assert_eq!(expired.len(), 1);
    assert!(f.poll(None).is_none(), "buffer must stay device-owned");
    // The device eventually answers the abandoned request (late completion):
    // the session reports the abandonment, not the device's status.
    let cookie = f.cookies[&id.0];
    f.device_completes_cookie(cookie, DeviceStatus::Ok);
    let c = f.poll(None).unwrap();
    assert_eq!(c.id, id);
    assert_eq!(c.status, ReqStatus::TimedOut);
    // Only the untouched frame is allocatable; the quarantined one is not.
    assert_eq!(f.pool.available(), 1, "quarantined frame must not recycle");
    assert_eq!(
        f.pool.validate_access(h, 1024),
        Err(dma_state::PoolError::Quarantined)
    );

    // A FAILED reset recycles nothing.
    f.set_reset_succeeds(false);
    assert!(f.session.reset().is_err());
    assert_eq!(f.note_reset_result(false), 0);
    assert_eq!(f.pool.available(), 1);

    // The acknowledged reset reclaims it, stale handles die.
    f.set_reset_succeeds(true);
    assert_eq!(f.session.reset(), Ok(()));
    assert_eq!(f.note_reset_result(true), 1);
    assert_eq!(f.pool.available(), 2);
    assert_eq!(
        f.pool.validate_access(h, 1024),
        Err(dma_state::PoolError::StaleGeneration)
    );
}

// ---------------------------------------------------------------------------
// A2.4 — read-only refusal aborts the reservation; frame recovered
// ---------------------------------------------------------------------------

#[test]
fn a2_ro_refusal_aborts_reservation_frame_recovered() {
    let mut f = PortFlow::new(1, true);
    let payload = [0x5Au8; 512];
    // The session refuses before any descriptor is published.
    assert_eq!(f.try_write(0, 1, &payload), Err(SubmitError::ReadOnly));
    // The reservation was aborted: the single frame is back.
    assert_eq!(f.pool.available(), 1);
    // And it is reusable with a clean generation.
    let h = f.pool.alloc().unwrap();
    assert_eq!(f.pool.validate_access(h, 512), Ok(0));
}

// ---------------------------------------------------------------------------
// A2.5 — canceled request: quarantined until acknowledged reset
// ---------------------------------------------------------------------------

#[test]
fn a2_cancel_quarantines_until_acknowledged_reset() {
    let mut f = PortFlow::new(1, false);
    let (id, _h) = f.submit_read_async(80, 2, 1024, None).unwrap();
    // Cancel while in flight: the device still holds the buffer, and no
    // completion surfaces until the device answers the abandoned request.
    assert!(f.session.cancel(id).is_ok());
    assert!(f.poll(None).is_none());
    let cookie = f.cookies[&id.0];
    f.device_completes_cookie(cookie, DeviceStatus::Ok);
    let c = f.poll(None).unwrap();
    assert_eq!(c.status, ReqStatus::Canceled);
    assert!(f.pool.alloc().is_none());
    f.set_reset_succeeds(true);
    assert_eq!(f.session.reset(), Ok(()));
    assert_eq!(f.note_reset_result(true), 1);
    assert_eq!(f.pool.available(), 1);
}

// ---------------------------------------------------------------------------
// A2.6 — device error completion: frame provably released, no leak
// ---------------------------------------------------------------------------

#[test]
fn a2_device_error_completes_and_releases() {
    let mut f = PortFlow::new(1, false);
    let (id, _h) = f.submit_read_async(90, 2, 1024, None).unwrap();
    // Device reports an I/O error: the request is over, the buffer is back.
    let cookie = f.cookies[&id.0];
    f.device_completes_cookie(cookie, DeviceStatus::IoError);
    let c = f.poll(None).unwrap();
    assert_eq!(c.status, ReqStatus::DeviceError);
    assert_eq!(f.pool.available(), 1);
    assert!(f.poll(None).is_none());
}

// ---------------------------------------------------------------------------
// A2.7 — exhaustion -> recovery -> a successful new operation
// ---------------------------------------------------------------------------

/// **The whole recovery story, end to end, on the real composition.**
///
/// The condition recovery exists for: a request the device never finished
/// (its frame is quarantined, because the device may still write it) *and* a
/// flush ring with no capacity left, because chains the device never proved
/// it released are still consuming it. The flush is then refused with
/// `Exhausted` — the one condition the port treats as "ask for a reset".
///
/// What must hold, and is asserted step by step below:
/// - nothing is reclaimed before the device acknowledges (`available` stays
///   short by exactly the quarantined frame);
/// - exactly **one** recovery attempt is made;
/// - the acknowledged reset is what recovers the frame, and it kills the
///   stale handle rather than leaving a readable alias to memory the device
///   may have been writing;
/// - the flush is then submitted **once** more and succeeds, so the port is
///   genuinely usable rather than merely reporting that it is.
#[test]
fn a2_exhaustion_recovery_admits_a_new_operation() {
    let mut f = PortFlow::new(2, false);

    // A request the device never completed in time. Its frame is quarantined.
    let (id, h) = f.submit_read_async(70, 2, 1024, Some(500)).unwrap();
    assert_eq!(f.session.expire_deadlines(1_000).len(), 1);
    // The device then answers the request it never answered in time. The
    // session reports the abandonment rather than the device's status, and
    // the frame stays quarantined: the device did touch it.
    let cookie = f.cookies[&id.0];
    f.device_completes_cookie(cookie, DeviceStatus::Ok);
    let c = f.poll(None).unwrap();
    assert_eq!(c.id, id);
    assert_eq!(c.status, ReqStatus::TimedOut);
    assert_eq!(f.pool.available(), 1, "a quarantined frame is not free");
    assert_eq!(
        f.pool.validate_access(h, 1024),
        Err(dma_state::PoolError::Quarantined),
        "the device may still be writing this frame; it must not be readable"
    );

    // The flush ring is full of chains the device never released.
    f.exhaust_flush_ring();
    assert_eq!(f.flush_calls(), 0, "nothing submitted yet");

    // The refusal is `Exhausted`, the recovery trigger, and the retry that
    // follows the acknowledgement succeeds -- so the caller sees a real
    // durability point, not a refusal.
    assert_eq!(f.flush_blocking(), Ok(()));
    assert_eq!(f.reset_calls(), 1, "exactly one recovery attempt");
    assert_eq!(
        f.flush_calls(),
        2,
        "the flush was refused once and then submitted once more"
    );
    assert!(!f.is_unavailable(), "one acknowledgement is a recovery");
    assert_eq!(f.recovery_failures(), 0);

    // The acknowledged reset is what recovered the frame -- and it did so by
    // invalidating the handle, so no alias to that memory survives.
    assert_eq!(f.pool.available(), 2);
    assert_eq!(
        f.pool.validate_access(h, 1024),
        Err(dma_state::PoolError::StaleGeneration)
    );

    // The port really works: a fresh write completes, reads back its bytes,
    // and flushes.
    let payload = [0x5Au8; 512];
    let (wid, wh) = f.try_write(200, 1, &payload).unwrap();
    let cookie = f.cookies[&wid.0];
    f.device_completes_cookie(cookie, DeviceStatus::Ok);
    assert_eq!(f.poll(None).unwrap().status, ReqStatus::Ok);
    assert_eq!(f.reap(wh, 512).unwrap(), &payload[..]);
    f.release(wh, wid.0).unwrap();
    assert_eq!(f.pool.available(), 2);
    assert_eq!(f.flush_blocking(), Ok(()));
    assert_eq!(f.session.outstanding(), 0);
}

// ---------------------------------------------------------------------------
// A2.8 — a refused recovery reclaims nothing and stops at the budget
// ---------------------------------------------------------------------------

/// **A device that will not prove quiescence must fail boundedly.**
///
/// The frame stays quarantined through every refusal — that is the whole
/// point: it is not freed to recover capacity. After the budget the port is
/// terminal, and further attempts are declined rather than honoured.
///
/// The test also pins a fact about *reachability* that is easy to get wrong
/// when reading the policy in isolation: the flush path can ask **once**. A
/// refused reset leaves the session `Failed`, so a second `flush_blocking`
/// reports `Reset` without touching the device. The ladder past the first
/// rung is therefore reachable only through the explicit `recover()` entry
/// point. That is asserted below rather than assumed.
#[test]
fn a2_a_refused_recovery_reclaims_nothing_and_reaches_a_bounded_terminal_state() {
    let mut f = PortFlow::new(2, false);

    let (id, h) = f.submit_read_async(70, 2, 1024, Some(500)).unwrap();
    assert_eq!(f.session.expire_deadlines(1_000).len(), 1);
    let cookie = f.cookies[&id.0];
    f.device_completes_cookie(cookie, DeviceStatus::Ok);
    let c = f.poll(None).unwrap();
    assert_eq!(c.id, id);
    assert_eq!(c.status, ReqStatus::TimedOut);
    assert_eq!(f.pool.available(), 1);

    // The device will not acknowledge a reset, ever.
    f.set_reset_succeeds(false);
    f.exhaust_flush_ring();

    // First rung, reached through the flush path.
    assert_eq!(f.flush_blocking(), Err(SyncError::Reset));
    assert_eq!(f.reset_calls(), 1);
    assert_eq!(f.recovery_failures(), 1);
    assert_eq!(f.pool.available(), 1, "a refusal frees nothing");
    assert_eq!(
        f.flush_calls(),
        1,
        "the refusal reached the transport, which is where capacity is checked"
    );
    assert_eq!(
        f.pool.validate_access(h, 1024),
        Err(dma_state::PoolError::Quarantined),
        "ownership is still unproven, so the frame is still quarantined"
    );

    // The flush path cannot ask again: the session is `Failed`.
    assert_eq!(f.flush_blocking(), Err(SyncError::Reset));
    assert_eq!(
        f.reset_calls(),
        1,
        "the flush path did not ask a second time"
    );
    assert_eq!(f.recovery_failures(), 1);

    // Driving the ladder explicitly. Each refusal reclaims nothing and
    // climbs; the budget ends it.
    let budget = RecoveryPolicy::DEFAULT_MAX_ATTEMPTS;
    for n in 2..=budget {
        let (decision, reclaimed, failed) = f.recover();
        assert_eq!(reclaimed, 0, "refusal {n} reclaimed nothing");
        assert_eq!(failed, 0, "nothing of the caller's was in flight");
        assert_eq!(f.recovery_failures(), n);
        assert_eq!(f.pool.available(), 1);
        if n < budget {
            assert_eq!(
                decision,
                RecoveryDecision::Retry {
                    consecutive_failures: n
                }
            );
        } else {
            assert_eq!(decision, RecoveryDecision::Unavailable);
        }
    }

    // Terminal, and it stays terminal: the attempt is declined, so the device
    // is not asked a fourth time.
    assert!(f.is_unavailable());
    let (decision, reclaimed, failed) = f.recover();
    assert_eq!(decision, RecoveryDecision::Unavailable);
    assert_eq!((reclaimed, failed), (0, 0));
    assert_eq!(
        f.reset_calls(),
        budget as usize,
        "the device was asked exactly the budget, no more"
    );
    assert_eq!(f.pool.available(), 1, "nothing was ever reclaimed");
    assert_eq!(f.flush_blocking(), Err(SyncError::Reset));
    assert_eq!(
        f.reset_calls(),
        budget as usize,
        "and still not asked again"
    );
}

// ---------------------------------------------------------------------------
// A3 — resource stability under repetition
// ---------------------------------------------------------------------------

/// **One cycle of the port's real work: a write, a flush, and a recovery.**
///
/// The four shapes are the four ways the accounting can move, so a cycle that
/// exercises all of them cannot pass by never touching the paths under test:
///
/// * a clean write that completes and is released — the frame comes back;
/// * a device-error completion — the frame comes back, nothing is quarantined,
///   and the request finished differently from a success;
/// * a timed-out request whose late completion quarantines a frame — nothing
///   comes back, and the frame is unreadable until ownership is proven;
/// * a flush against a full ring, which is the exhaustion path that triggers
///   recovery, followed by the acknowledged reset that is the only thing that
///   may reclaim what the device did not prove it released.
///
/// Returns after the cycle has settled, with the port usable again.
fn one_cycle(f: &mut PortFlow, tag: u64) {
    // Asserted as a delta, not an absolute: the port is reused across cycles,
    // so an absolute count here would only be right on the first one.
    let resets_before = f.reset_calls();

    // (1) A write that completes normally.
    let payload = [0x11u8; 512];
    let (wid, wh) = f.try_write(100 + tag, 1, &payload).unwrap();
    let cookie = f.cookies[&wid.0];
    f.device_completes_cookie(cookie, DeviceStatus::Ok);
    assert_eq!(f.poll(None).unwrap().status, ReqStatus::Ok);
    assert_eq!(f.reap(wh, 512).unwrap(), &payload[..]);
    f.release(wh, wid.0).unwrap();

    // (2) A request the device answers with an error: the frame returns.
    let (eid, _eh) = f.submit_read_async(200 + tag, 2, 1024, None).unwrap();
    let cookie = f.cookies[&eid.0];
    f.device_completes_cookie(cookie, DeviceStatus::IoError);
    assert_eq!(f.poll(None).unwrap().status, ReqStatus::DeviceError);

    // (3) A request the device never finishes in time, which it then answers.
    // Its frame is quarantined -- the device touched it, so the driver may not
    // take it back on its own authority.
    let (tid, th) = f.submit_read_async(300 + tag, 2, 1024, Some(500)).unwrap();
    assert_eq!(f.session.expire_deadlines(1_000).len(), 1);
    let cookie = f.cookies[&tid.0];
    f.device_completes_cookie(cookie, DeviceStatus::Ok);
    let c = f.poll(None).unwrap();
    assert_eq!(c.status, ReqStatus::TimedOut);
    assert_eq!(
        f.pool.validate_access(th, 1024),
        Err(dma_state::PoolError::Quarantined),
        "the device may still be writing this frame; it must not be readable"
    );

    // (4) Fill the ring with chains the device never releases, and let the
    // flush path hit the condition recovery exists for.
    f.exhaust_flush_ring();
    assert_eq!(
        f.flush_blocking(),
        Ok(()),
        "the acknowledged reset must make the flush succeed, not merely be attempted"
    );
    assert_eq!(
        f.reset_calls(),
        resets_before + 1,
        "exactly one recovery attempt"
    );
    assert!(!f.is_unavailable(), "one acknowledgement is a recovery");
    assert_eq!(f.recovery_failures(), 0);
    assert_eq!(
        f.pool.validate_access(th, 1024),
        Err(dma_state::PoolError::StaleGeneration),
        "the reset must kill the stale handle, not leave a readable alias"
    );
}

/// **Repetition does not erode the port.**
///
/// The single-cycle versions of each of these shapes are asserted in A2, and
/// what none of them can show is *drift*: drift is by definition invisible in
/// one cycle. Here the same cycle is run many times and the whole accounting is
/// compared against `Accounting::idle` after every one, plus against the
/// baseline measured on the first cycle -- so a leak of a single frame per
/// cycle, which no individual step would reveal, fails on the second cycle.
///
/// The criterion is deliberately **not** "a counter reaches zero". A port that
/// retains bounded infrastructure is healthy; a port whose retention grows with
/// the number of operations is not. `Accounting` therefore includes `capacity`
/// alongside the counts, because a pool that shrank would satisfy "nothing is
/// outstanding" and be useless.
///
/// `reset_calls` is asserted to grow by exactly one per cycle, and that is the
/// part that makes this a *repetition* test rather than a loop of independent
/// ones: the recovery path is the only thing that may reclaim what the device
/// did not release, so a cycle that silently stopped reaching it would leave the
/// later cycles testing a port that had never been stressed.
#[test]
fn a_bounded_repetition_of_the_full_cycle_leaves_no_drift() {
    const CYCLES: u64 = 64;
    let mut f = PortFlow::new(2, false);

    let baseline = f.accounting();
    assert_eq!(baseline, Accounting::idle(2), "the pool starts whole");
    let mut resets = 0usize;

    for cycle in 1..=CYCLES {
        one_cycle(&mut f, cycle);
        assert_eq!(
            f.accounting(),
            baseline,
            "cycle {cycle}: the accounting did not return to its baseline"
        );
        resets += 1;
        assert_eq!(
            f.reset_calls(),
            resets,
            "cycle {cycle}: the recovery path was not reached exactly once"
        );
    }

    // The port is genuinely usable, not merely balanced: a fresh write, read
    // back and flushed, on the real path.
    let payload = [0x5Au8; 512];
    let (wid, wh) = f.try_write(999, 1, &payload).unwrap();
    let cookie = f.cookies[&wid.0];
    f.device_completes_cookie(cookie, DeviceStatus::Ok);
    assert_eq!(f.poll(None).unwrap().status, ReqStatus::Ok);
    assert_eq!(f.reap(wh, 512).unwrap(), &payload[..]);
    f.release(wh, wid.0).unwrap();
    assert_eq!(f.flush_blocking(), Ok(()));
    assert_eq!(f.accounting(), baseline);
}

/// **A device that will not prove quiescence retains a bounded amount, and then
/// stops being given work.**
///
/// This is the terminal limitation the milestone asks to be made explicit,
/// stated as a property rather than a hope. A device that never completes and
/// never acknowledges a reset can never be proven to have released anything, so
/// nothing may be reclaimed — freeing a frame "to recover capacity" would hand
/// the caller memory the device may still be writing. The resources therefore
/// stay quarantined *by design*, and the only safe thing left to do is to stop
/// accepting work before the retained set is reused unsafely.
///
/// What must hold, and is asserted below:
///
/// * the retained set plateaus — it is bounded by the pool and the recovery
///   budget, not by the number of attempts, so hammering the port does not
///   consume anything further;
/// * the plateau is reached by *refusing*, and a refusal allocates nothing: the
///   accounting is byte-for-byte identical before and after each attempt;
/// * once terminal, the port declines without touching the device at all, so the
///   failure is bounded in work as well as in memory.
///
/// The one thing deliberately **not** asserted is that the resources are
/// eventually released. They are not, and no sequence of caller actions can
/// release them. That is the limitation.
#[test]
fn a_no_reset_device_retains_a_bounded_amount_and_then_stops_accepting_work() {
    let mut f = PortFlow::new(2, false);
    let budget = RecoveryPolicy::DEFAULT_MAX_ATTEMPTS;

    // Park a frame the device never finished, so something is retained.
    let (id, th) = f.submit_read_async(70, 2, 1024, Some(500)).unwrap();
    assert_eq!(f.session.expire_deadlines(1_000).len(), 1);
    let cookie = f.cookies[&id.0];
    f.device_completes_cookie(cookie, DeviceStatus::Ok);
    assert_eq!(f.poll(None).unwrap().status, ReqStatus::TimedOut);
    assert_eq!(
        f.pool.validate_access(th, 1024),
        Err(dma_state::PoolError::Quarantined)
    );

    // The device will not acknowledge a reset, ever.
    f.set_reset_succeeds(false);
    f.exhaust_flush_ring();

    let retained = f.accounting();
    assert_eq!(
        retained.quarantined, 1,
        "the parked frame is the retained set"
    );

    // Spend the whole recovery budget. Every refusal must leave the retained
    // set untouched -- a refusal that freed something would be the unsafe reuse
    // this state exists to prevent.
    for attempt in 1..=budget {
        let before = f.accounting();
        let (decision, reclaimed, failed) = f.recover();
        assert_eq!(
            (reclaimed, failed),
            (0, 0),
            "refusal {attempt} reclaimed nothing"
        );
        assert_eq!(
            f.accounting(),
            before,
            "refusal {attempt} changed the accounting"
        );
        if attempt < budget {
            assert_eq!(
                decision,
                RecoveryDecision::Retry {
                    consecutive_failures: attempt
                }
            );
        } else {
            assert_eq!(decision, RecoveryDecision::Unavailable);
        }
    }

    assert!(f.is_unavailable());
    let asked = f.reset_calls();
    assert_eq!(asked, budget as usize);

    // Terminal. Hammering it consumes nothing further and does not reach the
    // device: bounded in work as well as in memory.
    for _ in 0..(budget * 4) {
        assert_eq!(f.recover().0, RecoveryDecision::Unavailable);
        assert_eq!(f.flush_blocking(), Err(SyncError::Reset));
    }
    assert_eq!(
        f.reset_calls(),
        asked,
        "a terminal port must not keep asking the device"
    );
    assert_eq!(
        f.accounting(),
        retained,
        "the retained set is exactly what it was when the device stopped answering"
    );
    assert_eq!(f.recovery_failures(), budget);
}

#[test]
fn session_storage_refusal_precedes_dma_ownership_and_first_request_id() {
    let (transport, shared) = ScriptedTransport::new(1, false);
    let mut session = BlockIoSession::new(transport, 512, 65536, 128, 1, false);
    assert_eq!(session.reserve_requests(usize::MAX), Err(SubmitError::AllocationRefused));
    assert_eq!(session.outstanding(), 0);
    assert!(session.owned_tokens().is_empty());
    assert!(shared.borrow().submitted.is_empty());
    let id = session.submit_read(0, 1, DmaToken(0x1000), 512, None).unwrap();
    assert_eq!(id, RequestId(1));
    assert_eq!(shared.borrow().submitted[0].cookie, 1);
    assert_eq!(session.owned_tokens(), &[DmaToken(0x1000)]);
}

#[test]
fn completion_stash_reserves_for_unreaped_resets_and_never_grows_while_draining() {
    let (transport, shared) = ScriptedTransport::new(1, false);
    let mut session = BlockIoSession::new(transport, 512, 65536, 128, 1, false);
    let mut stash = VecDeque::new();
    session.reserve_completion_stash(&mut stash, 1).unwrap();
    // Derive the number of reset completions from actual capacity rather than
    // assume a particular allocator rounding policy. All use the same token:
    // acknowledged reset releases it before old completions are delivered.
    let requests = stash.capacity().checked_add(3).unwrap();
    for n in 0..requests {
        session.reserve_completion_stash(&mut stash, 1).unwrap();
        assert_eq!(session.submit_read(0, 1, DmaToken(0x1000), 512, None).unwrap(), RequestId(n as u64 + 1));
        session.reset().unwrap();
        if n == 0 {
            stash.push_back(session.poll(None).unwrap());
        }
    }
    session.reserve_completion_stash(&mut stash, 0).unwrap();
    assert!(stash.capacity() >= requests);
    let before = (stash.len(), stash.capacity());
    assert_eq!(session.reserve_completion_stash(&mut stash, usize::MAX), Err(SubmitError::AllocationRefused));
    assert_eq!((stash.len(), stash.capacity()), before);
    while let Some(completion) = session.poll(None) {
        stash.push_back(completion);
        assert_eq!(stash.capacity(), before.1);
    }
    assert_eq!(stash.len(), requests);
    for (n, completion) in stash.iter().enumerate() {
        assert_eq!(completion.id, RequestId(n as u64 + 1));
        assert_eq!(completion.status, ReqStatus::Reset);
    }
    assert!(session.owned_tokens().is_empty());
    assert_eq!(shared.borrow().reset_calls, requests);
}
