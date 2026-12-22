//! Gate 7 asynchronous block I/O layer.
//!
//! Everything the gate demands of the request path is pure bookkeeping —
//! bounds, alignment, deadlines, cancellation, DMA ownership, reset recovery,
//! read-only enforcement — so it lives here, hardware-free and host-tested,
//! and the kernel's virtio-blk driver only has to implement [`BlockTransport`].
//!
//! ## Execution model
//!
//! There are no threads in the kernel (UEFI `no_std`, polling or
//! interrupt-driven), so "asynchronous" means: `submit_*` never waits. It
//! validates the request, takes ownership of the DMA buffer, and either pushes
//! it to the transport or parks it in a software queue when the hardware ring
//! is full. Completions are reaped later, one at a time, through [`poll`],
//! which the caller drives from its main loop or interrupt handler.
//!
//! ## DMA ownership
//!
//! A [`DmaToken`] is an opaque handle for a caller-owned, physically
//! contiguous buffer (the kernel passes its physical address; tests pass any
//! unique number). Ownership moves **caller → session → device → session →
//! caller**, and the ledger makes every transition explicit:
//!
//! - a token still owned by the session or device cannot be re-submitted
//!   ([`BlockError::DmaBusy`]);
//! - an in-flight request that times out or is cancelled keeps its buffer
//!   device-owned until the device really completes or a reset reclaims it —
//!   handing a buffer back while the device may still be writing it is the
//!   classic DMA use-after-free, and the layer refuses to do it;
//! - [`BlockIoSession::reset`] reclaims every outstanding buffer at once
//!   (when the transport reset succeeds) so no DMA memory leaks across a
//!   device reset.
//!
//! ## Generation safety
//!
//! Completions are correlated by a session-wide monotonically increasing
//! `cookie`, never by buffer token. Tokens are reusable once reclaimed; if
//! completions were matched by token, a stale post-reset completion could be
//! mistaken for a new request that happens to reuse the same buffer. Cookies
//! are never reused, so a completion arriving after a reset matches nothing
//! and is dropped.

use alloc::collections::VecDeque;
use alloc::vec::Vec;

use crate::{BlockError, SyncError};

/// Opaque handle for a caller-owned, physically contiguous DMA buffer.
///
/// The session never dereferences it; the transport (which knows the platform)
/// maps it to a real address. Inside tests it is just a unique number.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DmaToken(pub u64);

/// A request identifier. Monotonic per session; never reused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RequestId(pub u64);

/// Buffer operation direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    Read,
    Write,
}

/// Final status of a completed request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReqStatus {
    /// Device reported success.
    Ok,
    /// Deadline passed before the device completed the request.
    TimedOut,
    /// Cancelled before the device completed the request.
    Canceled,
    /// Failed because the session was reset (device reset recovery).
    Reset,
    /// Device reported an I/O error.
    DeviceError,
}

/// One reaped request: final status plus the DMA buffer, whose ownership
/// returns to the caller with this value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Completion {
    pub id: RequestId,
    pub status: ReqStatus,
    pub buffer: DmaToken,
    /// Sectors actually transferred. 0 for anything but `Ok`.
    pub sectors: u64,
}

/// A raw request as handed to the transport. `cookie` correlates the
/// completion; the session guarantees it is unique across the session's
/// lifetime (including across resets), so a stale completion can never be
/// mistaken for a newer request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RawRequest {
    pub op: Op,
    pub lba: u64,
    pub sectors: u64,
    pub buffer: DmaToken,
    pub buffer_len: usize,
    pub cookie: u64,
}

/// Why the transport could not take a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportError {
    /// The hardware ring is full; retry after reaping completions.
    RingFull,
    /// The device is in a state where it accepts nothing (resetting/failed).
    NotReady,
    /// The transport could not even enqueue (e.g. out of DMA descriptors).
    DeviceError,
}

/// Status the device reports for one cookie.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceStatus {
    Ok,
    IoError,
}

/// The hardware seam. Implemented by the virtio-blk driver in the kernel and
/// by `FakeTransport` in the host tests.
///
/// ## Contract
///
/// - `submit` only enqueues; it must not wait for the device.
/// - `poll` reports at most one completion per call and **must not** report a
///   completion for a request submitted before the last successful `reset`
///   (a reset discards the device-side queue; `reset` returns the driver to a
///   state where nothing stale can surface).
/// - `reset` must be implementable when the device wedges: it reclaims every
///   device-side buffer reference. On `Err`, the driver may keep buffers.
pub trait BlockTransport {
    /// Push one request toward the device.
    fn submit(&mut self, req: &RawRequest) -> Result<(), TransportError>;
    /// Reap at most one completion, as `(cookie, status)`.
    fn poll(&mut self) -> Option<(u64, DeviceStatus)>;
    /// Reset the device. On success, no pre-reset completion may ever surface.
    fn reset(&mut self) -> Result<(), TransportError>;
    /// Synchronize the device's volatile write cache to stable media.
    ///
    /// **Blocking, and it must not return until the device has completed the
    /// flush.** Returning on submission would make every durability claim in
    /// the tree false. The method is deliberately *not* part of the
    /// cookie/poll machinery: a flush has no payload, so it cannot be
    /// expressed as a [`RawRequest`] (no LBA, no sector count, no buffer),
    /// and forcing one would mean dummy fields a caller could mistake for a
    /// real request.
    ///
    /// No default body: a transport that has not thought about flushing must
    /// not inherit `Ok(())`. See [`SyncError`].
    ///
    /// ## Ordering precondition
    ///
    /// A flush must not overtake the writes it covers. A transport that still
    /// owns outstanding chains must refuse with [`SyncError::Busy`] rather
    /// than submit a flush that could complete before them.
    fn flush(&mut self) -> Result<(), SyncError>;
    /// Polls the most recent [`Self::flush`] consumed, and the largest any
    /// flush has consumed on this transport: `(last, max)`, in whatever unit
    /// the transport's own wait is bounded in.
    ///
    /// A *reporting* method with a default body, deliberately. `None` means
    /// "this transport does not account for its wait" — the honest answer for
    /// a fake, and a different statement from `Some((0, 0))`, which would
    /// claim a flush that waited no time at all. A transport with a real
    /// blocking wait overrides it.
    ///
    /// Nothing in the flush path consults this, so it cannot change the wait
    /// it reports.
    fn flush_poll_counts(&self) -> Option<(u32, u32)> {
        None
    }
    /// Hardware queue depth (maximum requests the transport accepts before
    /// returning [`TransportError::RingFull`]).
    fn queue_depth(&self) -> usize;
}

/// Why a submission was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubmitError {
    /// Sector range exceeds the device.
    OutOfBounds,
    /// Buffer length is not exactly `sectors * sector_size`, or the token is
    /// not aligned as the device requires, or `sectors` is 0 / above the
    /// per-request maximum.
    InvalidArg,
    /// The device is read-only and a write was requested.
    ReadOnly,
    /// The buffer is still owned by a previous request (double submit, or
    /// previous request not yet reaped).
    DmaBusy,
    /// Session is mid-reset, failed, or the transport refuses new work.
    NotReady,
    /// Bookkeeping storage was refused before taking DMA ownership or
    /// publishing a transport request.
    AllocationRefused,
}

impl From<TransportError> for SubmitError {
    fn from(e: TransportError) -> Self {
        match e {
            TransportError::RingFull => SubmitError::NotReady, // parked by session, shouldn't escape
            TransportError::NotReady => SubmitError::NotReady,
            TransportError::DeviceError => SubmitError::NotReady,
        }
    }
}

impl SubmitError {
    /// Map to the crate-wide error type for callers that want one.
    pub fn into_block_error(self) -> BlockError {
        match self {
            SubmitError::OutOfBounds => BlockError::OutOfBounds,
            SubmitError::InvalidArg => BlockError::InvalidArg,
            SubmitError::ReadOnly => BlockError::WriteError,
            SubmitError::DmaBusy => BlockError::InvalidArg,
            SubmitError::NotReady | SubmitError::AllocationRefused => BlockError::WriteError,
        }
    }
}

/// Where an in-flight request currently lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LiveState {
    /// Parked in the software queue; buffer owned by the session.
    Queued,
    /// Handed to the transport; buffer owned by the device.
    Submitted,
}

struct InFlight {
    id: RequestId,
    op: Op,
    lba: u64,
    sectors: u64,
    buffer: DmaToken,
    cookie: u64,
    deadline: Option<u64>,
    state: LiveState,
    /// Set when the request was abandoned (timed out / cancelled) so the late
    /// device completion reports the abandonment, not success.
    abandoned_as: Option<ReqStatus>,
}

/// Session state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionState {
    /// Accepting and completing requests.
    Ready,
    /// The transport failed to reset; buffers handed to the device before the
    /// failed reset are still device-owned. Call `reset` again.
    Failed,
}

/// Result of [`BlockIoSession::expire_deadlines`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Expiry {
    /// The request was still software-queued: it failed now and its buffer
    /// is reclaimed (ownership returns with the completion in `poll`).
    Failed(RequestId),
    /// The request was already in the device: it is marked failed, but the
    /// buffer stays device-owned until the device completes or a reset
    /// reclaims it. The final completion still surfaces through `poll`.
    Marked(RequestId),
}

/// Result of [`BlockIoSession::cancel`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelStatus {
    /// The request had not reached the device: cancelled now, buffer
    /// reclaimed (completion surfaces through `poll`).
    Queued,
    /// The request reached the device: marked cancelled; buffer returns when
    /// the device completes it or on reset.
    InFlight,
}

/// An asynchronous block I/O session over some [`BlockTransport`].
pub struct BlockIoSession<T: BlockTransport> {
    transport: T,
    sector_size: u32,
    sector_count: u64,
    /// Maximum sectors a single request may transfer.
    max_sectors: u64,
    /// Buffer address alignment the device requires (bytes).
    buffer_alignment: u64,
    read_only: bool,

    in_flight: Vec<InFlight>,
    /// Requests parked because the transport ring was full.
    parked: VecDeque<InFlight>,
    /// Completions ready to be reaped (already detached from the device).
    ready: VecDeque<Completion>,
    /// DMA tokens currently owned by the session or the device.
    ledger: Vec<DmaToken>,

    next_request: u64,
    next_cookie: u64,
    state: SessionState,
    /// What the most recent [`Self::flush`] *call* waited on: `None` if the
    /// call was refused by this session's own preconditions and so never
    /// reached a transport at all, otherwise the transport's own
    /// `(last, max)` poll pair.
    ///
    /// Stored rather than forwarded on demand because the transport's
    /// counters describe its last *call*, and a session-level refusal does
    /// not touch the transport — reading through would report a previous
    /// flush's wait as if it belonged to the refused one. Clearing it at the
    /// top of every `flush` is what keeps the value attributable to one call.
    last_flush_polls: Option<(u32, u32)>,
}

impl<T: BlockTransport> BlockIoSession<T> {
    /// Build a session over `transport` with the device geometry `info`.
    ///
    /// `max_sectors` caps one request (clamped to `u32::MAX` when 0).
    /// `buffer_alignment` is the DMA address alignment the device requires
    /// (1 for "any").
    pub fn new(
        transport: T,
        sector_size: u32,
        sector_count: u64,
        max_sectors: u64,
        buffer_alignment: u64,
        read_only: bool,
    ) -> Self {
        let buffer_alignment = if buffer_alignment == 0 {
            1
        } else {
            buffer_alignment
        };
        Self {
            transport,
            sector_size,
            sector_count,
            max_sectors: if max_sectors == 0 {
                u64::MAX
            } else {
                max_sectors
            },
            buffer_alignment,
            read_only,
            in_flight: Vec::new(),
            parked: VecDeque::new(),
            ready: VecDeque::new(),
            ledger: Vec::new(),
            next_request: 1,
            next_cookie: 1,
            state: SessionState::Ready,
            last_flush_polls: None,
        }
    }

    pub fn state(&self) -> SessionState {
        self.state
    }

    pub fn read_only(&self) -> bool {
        self.read_only
    }

    pub fn sector_size(&self) -> u32 {
        self.sector_size
    }

    pub fn sector_count(&self) -> u64 {
        self.sector_count
    }

    /// Requests currently owned by the session (parked + in-flight).
    pub fn outstanding(&self) -> usize {
        self.in_flight.len() + self.parked.len()
    }

    /// Reserve bookkeeping for `additional` submissions before acquiring DMA
    /// ownership. Every existing request, including a ready completion, can
    /// move into any destination without another allocation after admission.
    /// On refusal contents, IDs and transport state remain unchanged; earlier
    /// successful reservations may have increased capacity.
    pub fn reserve_requests(&mut self, additional: usize) -> Result<(), SubmitError> {
        self.reserve_requests_with(additional, |_| Ok(()))
    }

    fn reserve_requests_with(
        &mut self,
        additional: usize,
        mut admit: impl FnMut(usize) -> Result<(), SubmitError>,
    ) -> Result<(), SubmitError> {
        let total = self.in_flight.len()
            .checked_add(self.parked.len())
            .and_then(|n| n.checked_add(self.ready.len()))
            .and_then(|n| n.checked_add(additional))
            .ok_or(SubmitError::AllocationRefused)?;
        // The admission seam permits deterministic reservation refusal in
        // host tests; successful admission still performs the real reserve.
        admit(0)?;
        self.in_flight.try_reserve(total - self.in_flight.len())
            .map_err(|_| SubmitError::AllocationRefused)?;
        admit(1)?;
        self.parked.try_reserve(total - self.parked.len())
            .map_err(|_| SubmitError::AllocationRefused)?;
        admit(2)?;
        self.ready.try_reserve(total - self.ready.len())
            .map_err(|_| SubmitError::AllocationRefused)?;
        admit(3)?;
        self.ledger.try_reserve(total - self.ledger.len())
            .map_err(|_| SubmitError::AllocationRefused)?;
        Ok(())
    }

    /// Reserve a caller's completion stash before any additional submission.
    /// Count ready completions too: reset may release their DMA frames before
    /// the caller reaps them and submits fresh work using those frames.
    pub fn reserve_completion_stash(
        &self,
        stash: &mut VecDeque<Completion>,
        additional: usize,
    ) -> Result<(), SubmitError> {
        let pending = self.in_flight.len()
            .checked_add(self.parked.len())
            .and_then(|n| n.checked_add(self.ready.len()))
            .and_then(|n| n.checked_add(additional))
            .ok_or(SubmitError::AllocationRefused)?;
        stash.try_reserve(pending).map_err(|_| SubmitError::AllocationRefused)
    }

    fn owns(&self, token: DmaToken) -> bool {
        self.ledger.contains(&token)
    }

    fn validate(
        &self,
        op: Op,
        lba: u64,
        sectors: u64,
        token: DmaToken,
        len: usize,
    ) -> Result<(), SubmitError> {
        if sectors == 0 || sectors > self.max_sectors {
            return Err(SubmitError::InvalidArg);
        }
        let end = lba.checked_add(sectors).ok_or(SubmitError::OutOfBounds)?;
        if end > self.sector_count {
            return Err(SubmitError::OutOfBounds);
        }
        let expected = sectors
            .checked_mul(self.sector_size as u64)
            .ok_or(SubmitError::InvalidArg)?;
        if len != expected as usize {
            return Err(SubmitError::InvalidArg);
        }
        if !token.0.is_multiple_of(self.buffer_alignment) {
            return Err(SubmitError::InvalidArg);
        }
        if op == Op::Write && self.read_only {
            return Err(SubmitError::ReadOnly);
        }
        Ok(())
    }

    /// Submit a read of `sectors` starting at `lba` into `token`/`len`.
    ///
    /// `deadline` is an absolute point on the caller's clock (the same clock
    /// passed to [`Self::poll`] / [`Self::expire_deadlines`]); `None` means
    /// no deadline.
    pub fn submit_read(
        &mut self,
        lba: u64,
        sectors: u64,
        token: DmaToken,
        len: usize,
        deadline: Option<u64>,
    ) -> Result<RequestId, SubmitError> {
        self.submit(Op::Read, lba, sectors, token, len, deadline)
    }

    /// Submit a write of `sectors` starting at `lba` from `token`/`len`.
    pub fn submit_write(
        &mut self,
        lba: u64,
        sectors: u64,
        token: DmaToken,
        len: usize,
        deadline: Option<u64>,
    ) -> Result<RequestId, SubmitError> {
        self.submit(Op::Write, lba, sectors, token, len, deadline)
    }

    fn submit(
        &mut self,
        op: Op,
        lba: u64,
        sectors: u64,
        token: DmaToken,
        len: usize,
        deadline: Option<u64>,
    ) -> Result<RequestId, SubmitError> {
        if self.state != SessionState::Ready {
            return Err(SubmitError::NotReady);
        }
        self.validate(op, lba, sectors, token, len)?;
        if self.owns(token) {
            return Err(SubmitError::DmaBusy);
        }

        self.reserve_requests(1)?;
        let id = RequestId(self.next_request);
        self.next_request += 1;
        let cookie = self.next_cookie;
        self.next_cookie += 1;
        self.ledger.push(token);
        self.push_to_transport(InFlight {
            id,
            op,
            lba,
            sectors,
            buffer: token,
            cookie,
            deadline,
            state: LiveState::Queued,
            abandoned_as: None,
        });
        Ok(id)
    }

    /// Try to hand `req` to the transport; park it if the ring is full.
    /// Only called with `state == Queued`.
    fn push_to_transport(&mut self, mut req: InFlight) {
        debug_assert_eq!(req.state, LiveState::Queued);
        let raw = RawRequest {
            op: req.op,
            lba: req.lba,
            sectors: req.sectors,
            buffer: req.buffer,
            buffer_len: req.sectors as usize * self.sector_size as usize,
            cookie: req.cookie,
        };
        match self.transport.submit(&raw) {
            Ok(()) => {
                req.state = LiveState::Submitted;
                self.in_flight.push(req);
            }
            Err(TransportError::RingFull) => {
                self.parked.push_back(req);
            }
            Err(_) => {
                // Transport refuses work: fail the request immediately and
                // reclaim the buffer.
                self.ready.push_back(Completion {
                    id: req.id,
                    status: ReqStatus::DeviceError,
                    buffer: req.buffer,
                    sectors: 0,
                });
                self.ledger.retain(|&t| t != req.buffer);
            }
        }
    }

    /// Flush parked requests to the transport while it accepts them.
    /// Parked entries are never `abandoned`: cancel and expiry remove them
    /// from the queue directly, so no abandonment handling is needed here.
    fn flush_parked(&mut self) {
        while let Some(front) = self.parked.front() {
            let raw = RawRequest {
                op: front.op,
                lba: front.lba,
                sectors: front.sectors,
                buffer: front.buffer,
                buffer_len: front.sectors as usize * self.sector_size as usize,
                cookie: front.cookie,
            };
            match self.transport.submit(&raw) {
                Ok(()) => {
                    let mut req = self.parked.pop_front().unwrap();
                    req.state = LiveState::Submitted;
                    self.in_flight.push(req);
                }
                Err(TransportError::RingFull) => break,
                Err(_) => {
                    let req = self.parked.pop_front().unwrap();
                    self.ready.push_back(Completion {
                        id: req.id,
                        status: ReqStatus::DeviceError,
                        buffer: req.buffer,
                        sectors: 0,
                    });
                    self.ledger.retain(|&t| t != req.buffer);
                }
            }
        }
    }

    /// Drive one step: flush parked requests, then reap at most one completion
    /// (internal first, then from the device).
    ///
    /// `now` is the caller's clock, used to detect in-flight deadlines when a
    /// completion arrives; proactive expiry is [`Self::expire_deadlines`].
    /// Pass `None` to skip deadline checks.
    pub fn poll(&mut self, now: Option<u64>) -> Option<Completion> {
        if self.state == SessionState::Ready {
            self.flush_parked();
        }
        if let Some(c) = self.ready.pop_front() {
            return Some(c);
        }
        if self.state == SessionState::Failed {
            // Still allow reaping internal completions, but do not talk to a
            // device whose reset has not succeeded.
            return None;
        }
        let (cookie, status) = self.transport.poll()?;
        self.reap_cookie(cookie, status, now)
    }

    fn reap_cookie(
        &mut self,
        cookie: u64,
        status: DeviceStatus,
        now: Option<u64>,
    ) -> Option<Completion> {
        let idx = self.in_flight.iter().position(|r| r.cookie == cookie)?;
        let req = self.in_flight.remove(idx);
        // Deadline that passed before the device answered wins over the
        // device's own status: the caller asked to hear about the timeout.
        let deadline_hit = match (now, req.deadline) {
            (Some(n), Some(d)) => n >= d,
            _ => false,
        };
        let final_status = if let Some(why) = req.abandoned_as {
            why
        } else if deadline_hit {
            ReqStatus::TimedOut
        } else {
            match status {
                DeviceStatus::Ok => ReqStatus::Ok,
                DeviceStatus::IoError => ReqStatus::DeviceError,
            }
        };
        let sectors = if final_status == ReqStatus::Ok {
            req.sectors
        } else {
            0
        };
        self.ledger.retain(|&t| t != req.buffer);
        Some(Completion {
            id: req.id,
            status: final_status,
            buffer: req.buffer,
            sectors,
        })
    }

    /// Cancel a request.
    ///
    /// Cancelled-in-flight requests keep their buffer device-owned until the
    /// device completes them (surfacing as a `Canceled` completion) or a
    /// reset reclaims them.
    pub fn cancel(&mut self, id: RequestId) -> Result<CancelStatus, BlockError> {
        if let Some(idx) = self.parked.iter().position(|r| r.id == id) {
            let req = self.parked.remove(idx).unwrap();
            self.ready.push_back(Completion {
                id: req.id,
                status: ReqStatus::Canceled,
                buffer: req.buffer,
                sectors: 0,
            });
            self.ledger.retain(|&t| t != req.buffer);
            return Ok(CancelStatus::Queued);
        }
        if let Some(req) = self.in_flight.iter_mut().find(|r| r.id == id) {
            if req.abandoned_as.is_some() {
                // Already timed out or cancelled; nothing new to do.
                return Ok(CancelStatus::InFlight);
            }
            req.abandoned_as = Some(ReqStatus::Canceled);
            return Ok(CancelStatus::InFlight);
        }
        Err(BlockError::InvalidArg)
    }

    /// Expire requests whose deadline is at or before `now`.
    ///
    /// Software-queued requests fail immediately and reclaim their buffers;
    /// in-flight requests are *marked* — their buffer stays device-owned
    /// until the device completes (the completion then surfaces as
    /// `TimedOut`) or a reset reclaims it.
    pub fn expire_deadlines(&mut self, now: u64) -> Vec<Expiry> {
        let mut out = Vec::new();
        // Parked (never reached the device): fail now.
        let mut i = 0;
        while i < self.parked.len() {
            let expired = self.parked[i].deadline.map(|d| now >= d).unwrap_or(false);
            if expired {
                let req = self.parked.remove(i).unwrap();
                self.ready.push_back(Completion {
                    id: req.id,
                    status: ReqStatus::TimedOut,
                    buffer: req.buffer,
                    sectors: 0,
                });
                self.ledger.retain(|&t| t != req.buffer);
                out.push(Expiry::Failed(req.id));
            } else {
                i += 1;
            }
        }
        // In-flight: mark only; the device still owns the buffer.
        for req in self.in_flight.iter_mut() {
            if req.abandoned_as.is_some() {
                continue;
            }
            if req.deadline.map(|d| now >= d).unwrap_or(false) {
                req.abandoned_as = Some(ReqStatus::TimedOut);
                out.push(Expiry::Marked(req.id));
            }
        }
        out
    }

    /// Synchronize the device's volatile write cache to stable media.
    ///
    /// This is the session's durability boundary, and it is deliberately a
    /// *blocking* call on the same session that issued the writes: the flush
    /// is ordered behind them by construction, because the session will not
    /// submit it while it still owns an outstanding request.
    ///
    /// ## Draining the queue is not the same thing
    ///
    /// `outstanding() == 0` means every request has been *reaped*, which is
    /// the precondition this method needs — not the guarantee it provides.
    /// The device may still hold acknowledged-but-unflushed writes in a
    /// volatile cache. Only the device's own flush completion moves those to
    /// stable media, which is why `Ok(())` here requires
    /// [`BlockTransport::flush`] to have completed and not merely been
    /// accepted. (The word "flush" also appears on
    /// [`Self::flush_parked`], which drains *parked requests into the ring* —
    /// a queue operation with no durability meaning at all.)
    ///
    /// ## Outcomes
    ///
    /// - `Ok(())` — the device completed a flush. Prior writes are durable.
    /// - [`SyncError::Unsupported`] — the device has no flush. Prior writes
    ///   are **not** durable; the caller must decide its own policy.
    /// - [`SyncError::DeviceError`] — the device reported an error.
    /// - [`SyncError::Timeout`] — unknown; the flush may still complete.
    /// - [`SyncError::Reset`] — the session is not in a state where the
    ///   device can be trusted to answer.
    /// - [`SyncError::Busy`] — this session still owns outstanding requests,
    ///   so a flush now would not be ordered behind them. Nothing was
    ///   submitted. Reap them (or [`Self::reset`]) and retry.
    pub fn flush(&mut self) -> Result<(), SyncError> {
        // From here on, `last_flush_polls` describes *this* call. Every exit
        // below either leaves it `None` (the session refused, so no transport
        // wait happened) or overwrites it with the transport's own count.
        self.last_flush_polls = None;
        if self.state != SessionState::Ready {
            // A session whose reset was never acknowledged cannot establish
            // any ordering, and the device may still be writing. Refuse
            // rather than submit into an unknown device.
            return Err(SyncError::Reset);
        }
        if self.outstanding() != 0 {
            // The ordering precondition, enforced by contract rather than by
            // luck: a flush submitted while our own writes are still in
            // flight could complete before them and prove nothing.
            return Err(SyncError::Busy);
        }
        let result = self.transport.flush();
        self.last_flush_polls = self.transport.flush_poll_counts();
        result
    }

    /// What the most recent [`Self::flush`] **call** waited on: `(last, max)`
    /// polls, `Some((0, 0))` if it reached the transport but the transport
    /// did not wait (an unsupported feature, or a chain the transport still
    /// owned), or `None` if this session refused the call outright and never
    /// reached a transport.
    ///
    /// The three cases are deliberately distinguishable: `None` is "no wait
    /// was attempted", `Some((0, _))` is "the wait was attempted and skipped",
    /// `Some((n, _))` is "the wait happened and cost `n` polls". Collapsing
    /// them would make a refused flush look like a fast one.
    ///
    /// Deliberately a value accessor rather than a `transport()` getter:
    /// handing out `&T` would let a caller drive the transport directly and
    /// skip the ordering preconditions this session exists to enforce.
    pub fn last_flush_polls(&self) -> Option<(u32, u32)> {
        self.last_flush_polls
    }

    /// Reset the device and fail every outstanding request.
    ///
    /// On success all DMA buffers are reclaimed and returned through
    /// subsequent `poll` calls (status `Reset`); the session returns to
    /// `Ready` (after the caller observes the completions, or immediately —
    /// new submissions are allowed as soon as the state is `Ready`).
    ///
    /// On transport failure the session enters [`SessionState::Failed`]:
    /// buffers that were already handed to the device are **not** reclaimed
    /// (the device may still own them); retry `reset`.
    pub fn reset(&mut self) -> Result<(), TransportError> {
        // Fail everything we own outright: parked requests never reached the
        // device, so their buffers are unconditionally ours.
        while let Some(req) = self.parked.pop_front() {
            self.ready.push_back(Completion {
                id: req.id,
                status: ReqStatus::Reset,
                buffer: req.buffer,
                sectors: 0,
            });
            self.ledger.retain(|&t| t != req.buffer);
        }

        match self.transport.reset() {
            Ok(()) => {
                // Transport contract: reset reclaimed every device-side
                // reference, so all in-flight buffers are ours again.
                for req in self.in_flight.drain(..) {
                    self.ready.push_back(Completion {
                        id: req.id,
                        status: ReqStatus::Reset,
                        buffer: req.buffer,
                        sectors: 0,
                    });
                    self.ledger.retain(|&t| t != req.buffer);
                }
                self.state = SessionState::Ready;
                Ok(())
            }
            Err(e) => {
                self.state = SessionState::Failed;
                // In-flight buffers stay in the ledger: the device may still
                // own them. `outstanding()` keeps reporting them.
                Err(e)
            }
        }
    }

    /// Tokens still owned by the session or device (tests + diagnostics).
    pub fn owned_tokens(&self) -> &[DmaToken] {
        &self.ledger
    }
}

#[cfg(test)]
mod tests;
