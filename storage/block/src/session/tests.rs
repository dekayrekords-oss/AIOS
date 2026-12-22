//! Host tests for the Gate 7 async block layer (`session.rs`).
//!
//! `FakeTransport` simulates a device: it records submitted requests, holds
//! them until the test "finishes" them, and can simulate ring-full, errors,
//! read-only media and wedged resets. Everything here runs on the host with
//! no hardware — this is where the request-path correctness lives.

use super::*;

/// A programmable device double.
struct FakeTransport {
    depth: usize,
    read_only: bool,
    /// Requests the device currently holds.
    held: Vec<(RawRequest,)>,
    /// Completions ready to be reaped (cookie, status).
    done: VecDeque<(u64, DeviceStatus)>,
    submitted: Vec<RawRequest>,
    reset_calls: usize,
    /// When true, reset() fails (device wedged).
    reset_fails: bool,
    /// When true, submit() reports NotReady.
    refuses: bool,
    /// What `flush` reports.
    sync: crate::SyncBehaviour,
    /// Flushes the device was asked for (so a test can prove the durability
    /// point was actually reached, not skipped).
    flush_calls: usize,
}

impl FakeTransport {
    fn new(depth: usize) -> Self {
        Self {
            depth,
            read_only: false,
            held: Vec::new(),
            done: VecDeque::new(),
            submitted: Vec::new(),
            reset_calls: 0,
            reset_fails: false,
            refuses: false,
            sync: crate::SyncBehaviour::Durable,
            flush_calls: 0,
        }
    }

    /// Device finishes its oldest held request with `status`.
    fn finish(&mut self, status: DeviceStatus) {
        let (req,) = self.held.remove(0);
        self.done.push_back((req.cookie, status));
    }
}

impl BlockTransport for FakeTransport {
    fn submit(&mut self, req: &RawRequest) -> Result<(), TransportError> {
        if self.refuses {
            return Err(TransportError::NotReady);
        }
        if self.held.len() + self.done.len() >= self.depth {
            return Err(TransportError::RingFull);
        }
        if req.op == Op::Write && self.read_only {
            return Err(TransportError::DeviceError);
        }
        self.submitted.push(*req);
        self.held.push((*req,));
        Ok(())
    }

    fn poll(&mut self) -> Option<(u64, DeviceStatus)> {
        self.done.pop_front()
    }

    fn reset(&mut self) -> Result<(), TransportError> {
        self.reset_calls += 1;
        if self.reset_fails {
            return Err(TransportError::DeviceError);
        }
        // Contract: reset discards everything device-side.
        self.held.clear();
        self.done.clear();
        Ok(())
    }

    fn flush(&mut self) -> Result<(), SyncError> {
        self.flush_calls += 1;
        match self.sync {
            crate::SyncBehaviour::Durable => Ok(()),
            crate::SyncBehaviour::Unsupported => Err(SyncError::Unsupported),
            crate::SyncBehaviour::Fails => Err(SyncError::DeviceError),
            crate::SyncBehaviour::NeverCompletes => Err(SyncError::Timeout),
        }
    }

    fn queue_depth(&self) -> usize {
        self.depth
    }
}

/// Standard geometry for tests: 512-byte sectors, 1024 sectors.
const SS: u32 = 512;
const COUNT: u64 = 1024;

fn session(depth: usize) -> BlockIoSession<FakeTransport> {
    BlockIoSession::new(FakeTransport::new(depth), SS, COUNT, 64, 1, false)
}

fn read_only_session() -> BlockIoSession<FakeTransport> {
    BlockIoSession::new(FakeTransport::new(8), SS, COUNT, 64, 1, true)
}

/// Drive `s` until it yields no more completions, collecting them.
fn drain(s: &mut BlockIoSession<FakeTransport>, now: u64) -> Vec<Completion> {
    let mut out = Vec::new();
    while let Some(c) = s.poll(Some(now)) {
        out.push(c);
    }
    out
}

// ── 1. asynchronous submit / completion ─────────────────────────────────────

#[test]
fn submit_then_complete_asynchronously() {
    let mut s = session(8);
    let tok = DmaToken(0x1000);
    let id = s
        .submit_read(10, 2, tok, 2 * SS as usize, Some(1000))
        .unwrap();

    // Nothing complete yet: the request is with the device.
    assert!(s.poll(Some(0)).is_none());
    assert_eq!(s.outstanding(), 1);
    assert_eq!(s.owned_tokens(), &[tok]);

    // Device finishes; the session reports exactly one completion.
    s.transport.finish(DeviceStatus::Ok);
    let c = s.poll(Some(1)).unwrap();
    assert_eq!(c.id, id);
    assert_eq!(c.status, ReqStatus::Ok);
    assert_eq!(c.sectors, 2);
    assert_eq!(c.buffer, tok);
    assert_eq!(s.outstanding(), 0);
    assert!(s.owned_tokens().is_empty());
    // Polling again yields nothing (no double completion).
    assert!(s.poll(Some(1)).is_none());
}

#[test]
fn request_ids_are_unique_and_monotonic() {
    let mut s = session(8);
    let a = s
        .submit_read(0, 1, DmaToken(0x1000), SS as usize, None)
        .unwrap();
    let b = s
        .submit_read(1, 1, DmaToken(0x2000), SS as usize, None)
        .unwrap();
    let c = s
        .submit_write(2, 1, DmaToken(0x3000), SS as usize, None)
        .unwrap();
    assert_ne!(a, b);
    assert_ne!(b, c);
    assert!(b.0 > a.0 && c.0 > b.0);
}

#[test]
fn write_completes_and_reports_sectors() {
    let mut s = session(8);
    let id = s
        .submit_write(4, 3, DmaToken(0x5000), 3 * SS as usize, None)
        .unwrap();
    assert_eq!(s.transport.submitted[0].op, Op::Write);
    assert_eq!(s.transport.submitted[0].lba, 4);
    s.transport.finish(DeviceStatus::Ok);
    let c = s.poll(None).unwrap();
    assert_eq!(c.id, id);
    assert_eq!(c.status, ReqStatus::Ok);
    assert_eq!(c.sectors, 3);
}

#[test]
fn device_error_surfaces_as_status() {
    let mut s = session(8);
    let id = s
        .submit_read(0, 1, DmaToken(0x1000), SS as usize, None)
        .unwrap();
    s.transport.finish(DeviceStatus::IoError);
    let c = s.poll(None).unwrap();
    assert_eq!(c.id, id);
    assert_eq!(c.status, ReqStatus::DeviceError);
    assert_eq!(c.sectors, 0);
    // Buffer still returns to the caller after an error.
    assert_eq!(c.buffer, DmaToken(0x1000));
    assert!(s.owned_tokens().is_empty());
}

// ── 2. sector bounds and alignment enforcement ──────────────────────────────

#[test]
fn out_of_bounds_rejected_without_touching_device() {
    let mut s = session(8);
    // 1023 + 2 > 1024.
    assert_eq!(
        s.submit_read(1023, 2, DmaToken(0x1000), 2 * SS as usize, None),
        Err(SubmitError::OutOfBounds)
    );
    // lba far beyond the device (checked_add overflow path).
    assert_eq!(
        s.submit_read(u64::MAX, 2, DmaToken(0x1000), 2 * SS as usize, None),
        Err(SubmitError::OutOfBounds)
    );
    // Nothing was submitted or owned.
    assert!(s.transport.submitted.is_empty());
    assert!(s.owned_tokens().is_empty());
    assert_eq!(s.outstanding(), 0);
}

#[test]
fn misaligned_or_wrong_length_buffers_rejected() {
    let mut s = session(8);
    // Length not sectors * sector_size.
    assert_eq!(
        s.submit_read(0, 2, DmaToken(0x1000), SS as usize, None),
        Err(SubmitError::InvalidArg)
    );
    assert_eq!(
        s.submit_read(0, 2, DmaToken(0x1000), 3 * SS as usize, None),
        Err(SubmitError::InvalidArg)
    );
    // Zero sectors is invalid.
    assert_eq!(
        s.submit_read(0, 0, DmaToken(0x1000), 0, None),
        Err(SubmitError::InvalidArg)
    );
    // Above the per-request cap (64 sectors in these fixtures).
    assert_eq!(
        s.submit_read(0, 65, DmaToken(0x1000), 65 * SS as usize, None),
        Err(SubmitError::InvalidArg)
    );
}

#[test]
fn buffer_address_alignment_enforced() {
    let mut s = BlockIoSession::new(FakeTransport::new(8), SS, COUNT, 64, 512, false);
    // 0x1100 is not 512-aligned.
    assert_eq!(
        s.submit_read(0, 1, DmaToken(0x1100), SS as usize, None),
        Err(SubmitError::InvalidArg)
    );
    // 0x1200 in a 1-alignment session would be fine; here 0x1000 is aligned.
    assert!(s
        .submit_read(0, 1, DmaToken(0x1000), SS as usize, None)
        .is_ok());
}

// ── 3. read-only device support ─────────────────────────────────────────────

#[test]
fn read_only_device_rejects_writes_at_submission() {
    let mut s = read_only_session();
    assert_eq!(
        s.submit_write(0, 1, DmaToken(0x1000), SS as usize, None),
        Err(SubmitError::ReadOnly)
    );
    assert!(s.transport.submitted.is_empty());
    // Reads are still fine.
    assert!(s
        .submit_read(0, 1, DmaToken(0x1000), SS as usize, None)
        .is_ok());
}

// ── 4. ring-full parking and flush ──────────────────────────────────────────

#[test]
fn ring_full_parks_then_flushes_on_completion() {
    let mut s = session(2);
    let t1 = DmaToken(0x1000);
    let t2 = DmaToken(0x2000);
    let t3 = DmaToken(0x3000);
    let r1 = s.submit_read(0, 1, t1, SS as usize, None).unwrap();
    let _r2 = s.submit_read(1, 1, t2, SS as usize, None).unwrap();
    let r3 = s.submit_read(2, 1, t3, SS as usize, None).unwrap();

    // Only two reached the device; the third is parked.
    assert_eq!(s.transport.submitted.len(), 2);
    assert_eq!(s.outstanding(), 3);

    // Completing one moves it to the device's done queue; the poll reaps it,
    // and only then does the ring slot free — so the *next* poll flushes the
    // parked request to the transport.
    s.transport.finish(DeviceStatus::Ok);
    let c1 = s.poll(None).unwrap();
    assert_eq!(c1.id, r1);
    assert!(s.poll(None).is_none()); // flushes r3, nothing else to reap
    assert_eq!(s.transport.submitted.len(), 3);
    assert_eq!(s.transport.submitted[2].cookie, 3);

    s.transport.finish(DeviceStatus::Ok);
    s.transport.finish(DeviceStatus::Ok);
    let rest = drain(&mut s, 0);
    assert_eq!(rest.len(), 2);
    assert!(rest.iter().any(|c| c.id == r3));
}

// ── 5. DMA ownership tracking ───────────────────────────────────────────────

#[test]
fn owned_buffer_cannot_be_resubmitted() {
    let mut s = session(8);
    let tok = DmaToken(0x1000);
    s.submit_read(0, 1, tok, SS as usize, None).unwrap();
    // Same buffer in a second request while the first is outstanding.
    assert_eq!(
        s.submit_read(1, 1, tok, SS as usize, None),
        Err(SubmitError::DmaBusy)
    );
    // Reclaimable after completion.
    s.transport.finish(DeviceStatus::Ok);
    s.poll(None).unwrap();
    assert!(s.submit_read(1, 1, tok, SS as usize, None).is_ok());
}

#[test]
fn failed_submission_returns_buffer_immediately() {
    let mut s = session(8);
    s.transport.refuses = true;
    let tok = DmaToken(0x1000);
    let id = s.submit_read(0, 1, tok, SS as usize, None).unwrap();
    // The transport refused: the completion is already pending internally.
    let c = s.poll(None).unwrap();
    assert_eq!(c.id, id);
    assert_eq!(c.status, ReqStatus::DeviceError);
    assert_eq!(c.buffer, tok);
    assert!(s.owned_tokens().is_empty());
}

// ── 6. deadlines and cancellation ───────────────────────────────────────────

#[test]
fn queued_request_deadline_fails_and_reclaims() {
    let mut s = session(1);
    let t1 = DmaToken(0x1000);
    let t2 = DmaToken(0x2000);
    let id1 = s.submit_read(0, 1, t1, SS as usize, Some(100)).unwrap();
    let id2 = s.submit_read(1, 1, t2, SS as usize, Some(100)).unwrap(); // parked

    // Before the deadline: nothing expires.
    assert!(s.expire_deadlines(99).is_empty());
    // At the deadline: the parked request (never reached the device) fails
    // immediately and reclaims its buffer; the device-held request is only
    // *marked* — its buffer stays device-owned.
    let exp = s.expire_deadlines(100);
    assert_eq!(exp, vec![Expiry::Failed(id2), Expiry::Marked(id1)]);
    let c = s.poll(None).unwrap();
    assert_eq!(c.id, id2);
    assert_eq!(c.status, ReqStatus::TimedOut);
    assert_eq!(c.buffer, t2);
    assert_eq!(s.owned_tokens(), &[t1]);
    // The device-held request was marked: its late completion surfaces as a
    // timeout, and only now is its buffer reclaimed.
    s.transport.finish(DeviceStatus::Ok);
    let c = s.poll(None).unwrap();
    assert_eq!(c.id, id1);
    assert_eq!(c.status, ReqStatus::TimedOut);
    assert!(s.owned_tokens().is_empty());
}

#[test]
fn in_flight_deadline_marks_but_keeps_device_ownership() {
    let mut s = session(8);
    let tok = DmaToken(0x1000);
    let id = s.submit_read(0, 1, tok, SS as usize, Some(50)).unwrap();

    let exp = s.expire_deadlines(50);
    assert_eq!(exp, vec![Expiry::Marked(id)]);
    // The buffer is still device-owned: the ledger has it.
    assert_eq!(s.owned_tokens(), &[tok]);
    // Re-submitting the buffer must fail — the device may still write it.
    assert_eq!(
        s.submit_read(0, 1, tok, SS as usize, None),
        Err(SubmitError::DmaBusy)
    );
    // The device still completes the request; the session reports the
    // timeout (not the device's OK) and only now reclaims the buffer.
    s.transport.finish(DeviceStatus::Ok);
    let c = s.poll(None).unwrap();
    assert_eq!(c.id, id);
    assert_eq!(c.status, ReqStatus::TimedOut);
    assert_eq!(c.buffer, tok);
    assert!(s.owned_tokens().is_empty());
}

#[test]
fn cancel_queued_reclaims_immediately() {
    let mut s = session(1);
    let t1 = DmaToken(0x1000);
    let t2 = DmaToken(0x2000);
    let id1 = s.submit_read(0, 1, t1, SS as usize, None).unwrap();
    let id2 = s.submit_read(1, 1, t2, SS as usize, None).unwrap(); // parked

    assert_eq!(s.cancel(id2), Ok(CancelStatus::Queued));
    assert_eq!(s.owned_tokens(), &[t1]);
    let c = s.poll(None).unwrap();
    assert_eq!(c.id, id2);
    assert_eq!(c.status, ReqStatus::Canceled);
    assert_eq!(c.buffer, t2);
    // id1 still completes normally.
    s.transport.finish(DeviceStatus::Ok);
    let c = s.poll(None).unwrap();
    assert_eq!(c.id, id1);
    assert_eq!(c.status, ReqStatus::Ok);
}

#[test]
fn cancel_in_flight_returns_buffer_on_completion() {
    let mut s = session(8);
    let tok = DmaToken(0x1000);
    let id = s.submit_read(0, 1, tok, SS as usize, None).unwrap();

    assert_eq!(s.cancel(id), Ok(CancelStatus::InFlight));
    // Buffer still device-owned after cancellation.
    assert_eq!(s.owned_tokens(), &[tok]);
    // Late device completion reports Canceled, not the device status.
    s.transport.finish(DeviceStatus::Ok);
    let c = s.poll(None).unwrap();
    assert_eq!(c.status, ReqStatus::Canceled);
    assert_eq!(c.buffer, tok);
    assert!(s.owned_tokens().is_empty());
}

#[test]
fn cancel_unknown_or_completed_fails() {
    let mut s = session(8);
    assert_eq!(s.cancel(RequestId(999)), Err(BlockError::InvalidArg));
    let id = s
        .submit_read(0, 1, DmaToken(0x1000), SS as usize, None)
        .unwrap();
    s.transport.finish(DeviceStatus::Ok);
    s.poll(None).unwrap();
    assert_eq!(s.cancel(id), Err(BlockError::InvalidArg));
    // Double cancel of an in-flight abandoned request is idempotent.
    let id2 = s
        .submit_read(1, 1, DmaToken(0x2000), SS as usize, None)
        .unwrap();
    assert_eq!(s.cancel(id2), Ok(CancelStatus::InFlight));
    assert_eq!(s.cancel(id2), Ok(CancelStatus::InFlight));
}

// ── 7. device-reset recovery ────────────────────────────────────────────────

#[test]
fn reset_fails_all_outstanding_and_reclaims_every_buffer() {
    let mut s = session(2);
    let t1 = DmaToken(0x1000);
    let t2 = DmaToken(0x2000);
    let t3 = DmaToken(0x3000);
    let ids = [
        s.submit_read(0, 1, t1, SS as usize, None).unwrap(),
        s.submit_read(1, 1, t2, SS as usize, None).unwrap(),
        s.submit_read(2, 1, t3, SS as usize, None).unwrap(), // parked
    ];

    s.reset().unwrap();
    assert_eq!(s.state(), SessionState::Ready);
    assert_eq!(s.outstanding(), 0);
    assert!(s.owned_tokens().is_empty());
    assert_eq!(s.transport.reset_calls, 1);

    let cs = drain(&mut s, 0);
    assert_eq!(cs.len(), 3);
    // Parked requests are failed before in-flight ones; compare as a set.
    let mut got: Vec<_> = cs.iter().map(|c| c.id).collect();
    got.sort_by_key(|id| id.0);
    let mut want: Vec<_> = ids.to_vec();
    want.sort_by_key(|id| id.0);
    assert_eq!(got, want);
    for c in &cs {
        assert_eq!(c.status, ReqStatus::Reset);
    }
    // All three buffers came home.
    let mut toks: Vec<_> = cs.iter().map(|c| c.buffer).collect();
    toks.sort();
    assert_eq!(toks, vec![t1, t2, t3]);

    // The session accepts new work right away.
    assert!(s.submit_read(0, 1, t1, SS as usize, None).is_ok());
}

#[test]
fn failed_reset_leaves_device_owned_buffers_tracked() {
    let mut s = session(8);
    let tok = DmaToken(0x1000);
    s.submit_read(0, 1, tok, SS as usize, None).unwrap();

    s.transport.reset_fails = true;
    assert!(s.reset().is_err());
    assert_eq!(s.state(), SessionState::Failed);
    // The buffer may still be device-owned: it stays in the ledger and the
    // caller cannot reuse it.
    assert_eq!(s.owned_tokens(), &[tok]);
    assert_eq!(
        s.submit_read(0, 1, tok, SS as usize, None),
        Err(SubmitError::NotReady)
    );

    // The wedged device recovers: retrying reset reclaims everything.
    s.transport.reset_fails = false;
    s.reset().unwrap();
    assert_eq!(s.state(), SessionState::Ready);
    let cs = drain(&mut s, 0);
    assert_eq!(cs.len(), 1);
    assert_eq!(cs[0].status, ReqStatus::Reset);
    assert!(s.owned_tokens().is_empty());
}

#[test]
fn stale_completion_after_reset_is_dropped_safely() {
    let mut s = session(8);
    let tok = DmaToken(0x1000);
    s.submit_read(0, 1, tok, SS as usize, None).unwrap();
    s.reset().unwrap();
    drain(&mut s, 0);

    // A (contract-violating) transport still holding a pre-reset completion:
    // the cookie matches no live request, so it is dropped without touching
    // any state — in particular without matching a *new* request that
    // happens to reuse the same buffer.
    s.transport.done.push_back((1, DeviceStatus::Ok));
    assert!(s.poll(None).is_none());

    // New request reusing the same buffer completes normally.
    let id2 = s.submit_read(5, 1, tok, SS as usize, None).unwrap();
    s.transport.finish(DeviceStatus::Ok);
    let c = s.poll(None).unwrap();
    assert_eq!(c.id, id2);
    assert_eq!(c.status, ReqStatus::Ok);
    assert_eq!(c.sectors, 1);
}

#[test]
fn cookies_are_unique_across_resets() {
    let mut s = session(8);
    let t1 = DmaToken(0x1000);
    let t2 = DmaToken(0x2000);
    s.submit_read(0, 1, t1, SS as usize, None).unwrap();
    s.reset().unwrap();
    drain(&mut s, 0);
    let raw2 = {
        let id = s.submit_read(0, 1, t2, SS as usize, None).unwrap();
        assert_ne!(id, RequestId(1)); // ids also never reused
        s.transport.submitted.last().unwrap().cookie
    };
    assert_ne!(raw2, 1);
}

#[test]
fn mid_reset_session_rejects_submissions() {
    let mut s = session(8);
    // Force Resetting by a failing reset; while failed, nothing is accepted.
    s.transport.reset_fails = true;
    s.reset().unwrap_err();
    assert_eq!(
        s.submit_read(0, 1, DmaToken(0x1000), SS as usize, None),
        Err(SubmitError::NotReady)
    );
}

// ── 8. deadline + poll interaction ──────────────────────────────────────────

#[test]
fn late_device_answer_after_deadline_polls_as_timeout() {
    let mut s = session(8);
    let tok = DmaToken(0x1000);
    let id = s.submit_read(0, 1, tok, SS as usize, Some(10)).unwrap();
    // The test never calls expire_deadlines; the deadline is noticed when
    // the completion is reaped past its time.
    s.transport.finish(DeviceStatus::Ok);
    let c = s.poll(Some(10)).unwrap();
    assert_eq!(c.id, id);
    assert_eq!(c.status, ReqStatus::TimedOut);
    assert_eq!(c.sectors, 0);
    // ...but before the deadline it polls as success.
    let id2 = s.submit_read(1, 1, tok, SS as usize, Some(10)).unwrap();
    s.transport.finish(DeviceStatus::Ok);
    let c = s.poll(Some(9)).unwrap();
    assert_eq!(c.id, id2);
    assert_eq!(c.status, ReqStatus::Ok);
}

#[test]
fn expired_abandoned_request_completes_once() {
    let mut s = session(8);
    let tok = DmaToken(0x1000);
    let id = s.submit_read(0, 1, tok, SS as usize, Some(5)).unwrap();
    s.expire_deadlines(5);
    s.cancel(id).unwrap(); // cancel after expiry: idempotent abandonment
    s.transport.finish(DeviceStatus::Ok);
    let c = s.poll(None).unwrap();
    assert_eq!(c.status, ReqStatus::TimedOut); // first abandonment wins
    assert!(s.poll(None).is_none());
    assert!(s.owned_tokens().is_empty());
    assert_eq!(s.outstanding(), 0);
}

// ── the session's durability boundary ──────────────────────────────────────

#[test]
fn flush_reaches_the_transport_and_reports_success() {
    let mut s = session(8);
    assert_eq!(s.flush(), Ok(()));
    assert_eq!(
        s.transport.flush_calls, 1,
        "the flush must reach the device, not be short-circuited"
    );
}

#[test]
fn flush_is_refused_while_the_session_still_owns_writes() {
    // The ordering precondition. A flush that could overtake the write it is
    // meant to cover proves nothing, so the session must refuse it rather
    // than submit it and hope.
    let mut s = session(8);
    let tok = DmaToken(0x1000);
    s.submit_write(0, 1, tok, SS as usize, None).unwrap();
    assert_eq!(s.flush(), Err(SyncError::Busy));
    assert_eq!(
        s.transport.flush_calls, 0,
        "a refused flush must not have been submitted to the device"
    );

    // Reap the write: the same flush now reaches the device.
    s.transport.finish(DeviceStatus::Ok);
    assert_eq!(s.poll(None).unwrap().status, ReqStatus::Ok);
    assert_eq!(s.flush(), Ok(()));
    assert_eq!(s.transport.flush_calls, 1);
}

#[test]
fn flush_is_refused_while_a_request_is_only_parked() {
    // A parked request is still owned by the session even though the device
    // has not seen it. Issuing a flush now would place it ahead of that
    // write in the device's view.
    let mut s = session(1);
    s.submit_read(0, 1, DmaToken(0x1000), SS as usize, None)
        .unwrap();
    s.submit_read(1, 1, DmaToken(0x2000), SS as usize, None)
        .unwrap(); // parked: depth 1
    assert_eq!(s.outstanding(), 2);
    assert_eq!(s.flush(), Err(SyncError::Busy));
    assert_eq!(s.transport.flush_calls, 0);
}

#[test]
fn unsupported_and_failed_flushes_are_distinguishable() {
    let mut s = session(8);
    s.transport.sync = crate::SyncBehaviour::Unsupported;
    assert_eq!(s.flush(), Err(SyncError::Unsupported));
    s.transport.sync = crate::SyncBehaviour::Fails;
    assert_eq!(s.flush(), Err(SyncError::DeviceError));
    s.transport.sync = crate::SyncBehaviour::NeverCompletes;
    assert_eq!(s.flush(), Err(SyncError::Timeout));
    // ...and the distinction survives: Unsupported is not an IoError and not
    // a success.
    s.transport.sync = crate::SyncBehaviour::Durable;
    assert_eq!(s.flush(), Ok(()));
}

#[test]
fn a_failed_session_refuses_to_flush() {
    // After a reset the device never acknowledged, nothing about its cache is
    // knowable, so the session must not report a sync.
    let mut s = session(8);
    s.submit_read(0, 1, DmaToken(0x1000), SS as usize, None)
        .unwrap();
    s.transport.reset_fails = true;
    assert_eq!(s.reset(), Err(TransportError::DeviceError));
    assert_eq!(s.state(), SessionState::Failed);
    assert_eq!(s.flush(), Err(SyncError::Reset));
    assert_eq!(s.transport.flush_calls, 0);
}

/// **A timed-out flush and a later success are two outcomes, not one.**
///
/// This is the racing pair at the session boundary. The first attempt is not
/// answered inside its budget, so the session reports [`SyncError::Timeout`]
/// — an outcome of *unknown* durability, not a failure and not a success. The
/// device then answers that same flush, late. That answer belongs to an
/// attempt already reported, so it must not surface as a completion, a
/// cookie, or a retroactive success. A retry is a genuinely new attempt with
/// its own outcome.
///
/// What this pins, in the assignment's terms: exactly one terminal outcome
/// per attempt, no incorrect success, and no premature release.
#[test]
fn a_timed_out_flush_and_a_later_success_are_two_distinct_outcomes() {
    let mut s = session(8);
    s.transport.sync = crate::SyncBehaviour::NeverCompletes;
    assert_eq!(s.flush(), Err(SyncError::Timeout));
    assert_eq!(s.transport.flush_calls, 1);

    // The late answer arrives. A flush carries no cookie, so there is
    // nothing to report and nothing to release.
    assert!(
        s.poll(None).is_none(),
        "a flush has no cookie; a late answer must not fabricate one"
    );
    assert!(s.owned_tokens().is_empty());
    assert_eq!(s.outstanding(), 0);

    // The retry is a new attempt: it really reaches the device, and its
    // success says nothing about the attempt that timed out.
    s.transport.sync = crate::SyncBehaviour::Durable;
    assert_eq!(s.flush(), Ok(()));
    assert_eq!(s.transport.flush_calls, 2, "the retry reached the device");

    // The request path is untouched by either.
    let t = DmaToken(0x3000);
    let id = s.submit_read(0, 1, t, SS as usize, None).unwrap();
    s.transport.finish(DeviceStatus::Ok);
    assert_eq!(s.poll(None).unwrap().id, id);
    assert!(s.owned_tokens().is_empty());
    assert_eq!(s.outstanding(), 0);
}

#[test]
fn flushing_does_not_disturb_the_request_path() {
    // A flush between requests must leave the cookie space, the DMA ledger
    // and the outstanding count exactly as they were.
    let mut s = session(8);
    let a = DmaToken(0x1000);
    let id = s.submit_read(0, 1, a, SS as usize, None).unwrap();
    s.transport.finish(DeviceStatus::Ok);
    assert_eq!(s.poll(None).unwrap().id, id);
    assert!(s.owned_tokens().is_empty());

    assert_eq!(s.flush(), Ok(()));

    // The next request is unaffected.
    let b = DmaToken(0x1000);
    let id2 = s.submit_read(1, 1, b, SS as usize, None).unwrap();
    s.transport.finish(DeviceStatus::Ok);
    let c = s.poll(None).unwrap();
    assert_eq!(c.id, id2);
    assert_eq!(c.status, ReqStatus::Ok);
    assert_eq!(c.buffer, b);
    assert!(s.owned_tokens().is_empty());
    assert_eq!(s.outstanding(), 0);
}

#[test]
fn request_storage_refuses_each_reservation_before_publication() {
    for refused in 0..4 {
        let mut s = session(1);
        let mut seen = Vec::new();
        assert_eq!(s.reserve_requests_with(2, |stage| {
            seen.push(stage);
            if stage == refused { Err(SubmitError::AllocationRefused) } else { Ok(()) }
        }), Err(SubmitError::AllocationRefused));
        assert_eq!(seen, (0..=refused).collect::<Vec<_>>());
        assert!(s.in_flight.is_empty() && s.parked.is_empty() && s.ready.is_empty());
        assert!(s.ledger.is_empty() && s.transport.submitted.is_empty());
        assert_eq!((s.next_request, s.next_cookie), (1, 1));
        assert_eq!(s.state(), SessionState::Ready);
        let id = s.submit_read(0, 1, DmaToken(0x1000), SS as usize, None).unwrap();
        assert_eq!(id, RequestId(1));
        assert_eq!(s.transport.submitted[0].cookie, 1);
    }
}

fn storage_capacities(s: &BlockIoSession<FakeTransport>) -> [usize; 4] {
    [s.in_flight.capacity(), s.parked.capacity(), s.ready.capacity(), s.ledger.capacity()]
}

#[test]
fn reserved_request_storage_never_grows_during_cancel_reset_and_reap() {
    let mut s = session(1);
    s.reserve_requests(4).unwrap();
    let capacities = storage_capacities(&s);
    let mut ids = Vec::new();
    for n in 1..=4 {
        ids.push(s.submit_read(0, 1, DmaToken(n * 0x1000), SS as usize, None).unwrap());
        assert_eq!(storage_capacities(&s), capacities);
    }
    assert_eq!(s.cancel(ids[1]), Ok(CancelStatus::Queued));
    assert_eq!(storage_capacities(&s), capacities);
    s.reset().unwrap();
    assert_eq!(storage_capacities(&s), capacities);
    let completions = drain(&mut s, 0);
    assert_eq!(storage_capacities(&s), capacities);
    assert_eq!(completions.len(), 4);
    for id in ids {
        let completion = completions.iter().find(|c| c.id == id).unwrap();
        assert_eq!(completion.status, if id == RequestId(2) { ReqStatus::Canceled } else { ReqStatus::Reset });
    }
    assert!(s.owned_tokens().is_empty());
}

#[test]
fn reserved_request_storage_preserves_failed_reset_ownership_without_growth() {
    let mut s = session(1);
    s.reserve_requests(2).unwrap();
    let capacities = storage_capacities(&s);
    let a = s.submit_read(0, 1, DmaToken(0x1000), SS as usize, None).unwrap();
    let b = s.submit_read(0, 1, DmaToken(0x2000), SS as usize, None).unwrap();
    s.transport.reset_fails = true;
    assert_eq!(s.reset(), Err(TransportError::DeviceError));
    assert_eq!(storage_capacities(&s), capacities);
    let parked = s.poll(None).unwrap();
    assert_eq!((parked.id, parked.status), (b, ReqStatus::Reset));
    assert_eq!(s.owned_tokens(), &[DmaToken(0x1000)]);
    assert!(s.poll(None).is_none());
    s.transport.reset_fails = false;
    s.reset().unwrap();
    let in_flight = s.poll(None).unwrap();
    assert_eq!((in_flight.id, in_flight.status), (a, ReqStatus::Reset));
    assert_eq!(storage_capacities(&s), capacities);
    assert!(s.owned_tokens().is_empty());
    assert!(s.poll(None).is_none());
}
