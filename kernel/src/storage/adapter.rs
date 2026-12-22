//! `BlockPort`: the kernel's handle on a virtio-blk device.
//!
//! This is the whole point of the storage seam. `aios_storage_block` owns the
//! request rules (bounds, alignment, read-only enforcement, the DMA ownership
//! ledger, deadlines, cancellation, reset recovery) and is host-tested;
//! `aios_virtio_block` owns virtio's descriptor bookkeeping and is host-tested.
//! Neither can allocate a frame, touch MMIO, or order a store against a
//! device. `BlockPort` supplies exactly that and nothing else.
//!
//! ## Frame lifecycle
//!
//! Every payload frame walks `Free -> Reserved -> Submitted -> Completed ->
//! Free`, driven by the session's own request ids — never by raw addresses.
//! A completion is bound to its request via [`DmaPool::mark_completed`];
//! release requires the bound request id, so a premature release (frame
//! still submitted, device possibly still writing) fails instead of
//! recycling the frame. Timeout, cancellation or a spun-out blocking wait
//! quarantines the frame; only a successfully acknowledged reset reclaims
//! quarantined buffers.

use aios_storage_block::recovery::{RecoveryDecision, RecoveryPolicy};
use aios_storage_block::session::{BlockIoSession, Completion, ReqStatus, RequestId, SubmitError};
use aios_storage_block::SyncError;
use aios_virtio_block::transport::VirtioBlkTransport;

use super::backend::{BackendError, MmioBackend};
use super::dma::DmaPool;
use super::dma_state::{BufferHandle, PoolError};
use super::validate::{self, Invalid};
use alloc::collections::VecDeque;

/// Descriptor slots to program. Three descriptors per request, so this is
/// also the ceiling on requests in flight.
const QUEUE_SIZE: u16 = 64;

/// Payload frames. One per in-flight request; a page each.
const DMA_FRAMES: usize = 16;

/// Byte written into a payload frame before every read.
///
/// Frames are recycled and nothing clears them, so a read that transferred
/// nothing would otherwise hand back whatever the previous request left
/// there -- including, after a write, the very bytes the caller staged.
/// Poisoning first makes "the device filled this buffer" falsifiable: a
/// no-op read leaves 0xA5, which matches no signature and no test pattern.
const READ_POISON: u8 = 0xA5;

/// Spin budget for the blocking paths.
///
/// This is an iteration count, not a wall-clock timeout: the early-boot path
/// runs before the timer is a dependable clock, so the bound is deliberately
/// crude. Its only job is to make a wedged device fail the boot instead of
/// hanging it.
const BLOCKING_SPINS: u32 = 50_000_000;

/// Narrow counters for the reset-recovery path.
///
/// Same contract as [`flush_stats`]: nothing branches on these, they are
/// incremented on the way out of [`BlockPort::recover`], and they exist so
/// "the device refused to prove quiescence" is a printed fact rather than an
/// inference from a caller's error code.
pub mod recovery_stats {
    use core::sync::atomic::{AtomicU64, Ordering};

    /// Calls to [`super::BlockPort::recover`].
    pub static ATTEMPTS: AtomicU64 = AtomicU64::new(0);
    /// Attempts the device acknowledged.
    pub static ACKNOWLEDGED: AtomicU64 = AtomicU64::new(0);
    /// Attempts the device refused (no acknowledgement).
    pub static REFUSED: AtomicU64 = AtomicU64::new(0);
    /// Payload frames returned to the pool by acknowledged resets.
    pub static FRAMES_RECLAIMED: AtomicU64 = AtomicU64::new(0);
    /// Requests failed by acknowledged resets.
    pub static REQUESTS_FAILED: AtomicU64 = AtomicU64::new(0);
    /// Times a port entered the terminal unavailable state.
    pub static UNAVAILABLE_ENTERED: AtomicU64 = AtomicU64::new(0);
    /// Flushes that were satisfied **after** the recovery path reset the
    /// device.
    ///
    /// Such a barrier synchronized the device's cache as it stood *after* the
    /// reset, so it cannot be used to argue that anything written before the
    /// reset is durable: whether a reset preserves the volatile write cache is
    /// device behaviour, and it is not observable from the driver. A non-zero
    /// value means this port has issued a barrier whose coverage is narrower
    /// than a caller would naturally assume.
    ///
    /// This counter is deliberately not a *decision* input — nothing branches
    /// on it, for the same reason nothing branches on the others — but it is
    /// also deliberately not zero-forever: a durability claim that cannot be
    /// seen is a durability claim that cannot be audited. See
    /// `tools/cache-model/src/journal.rs`,
    /// `a_barrier_after_a_cache_discarding_reset_covers_nothing_before_it`.
    pub static FLUSH_AFTER_RESET: AtomicU64 = AtomicU64::new(0);

    /// `(attempts, acknowledged, refused, frames_reclaimed, requests_failed,
    /// unavailable_entered, flush_after_reset)`.
    pub fn snapshot() -> (u64, u64, u64, u64, u64, u64, u64) {
        (
            ATTEMPTS.load(Ordering::Relaxed),
            ACKNOWLEDGED.load(Ordering::Relaxed),
            REFUSED.load(Ordering::Relaxed),
            FRAMES_RECLAIMED.load(Ordering::Relaxed),
            REQUESTS_FAILED.load(Ordering::Relaxed),
            UNAVAILABLE_ENTERED.load(Ordering::Relaxed),
            FLUSH_AFTER_RESET.load(Ordering::Relaxed),
        )
    }
}

/// What one [`BlockPort::recover`] call achieved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryOutcome {
    /// The device acknowledged the reset. Quiescence is established: it has
    /// dropped every reference, so every Submitted and Quarantined frame has
    /// been returned to the pool and every request the session owned has been
    /// failed with [`ReqStatus::Reset`]. The port is usable again.
    Recovered {
        frames_reclaimed: usize,
        requests_failed: usize,
    },
    /// The device did not acknowledge. **Nothing was reclaimed** — its
    /// ownership of the buffers is unproven, so returning them would be a
    /// use-after-free. The port may be retried.
    NotAcknowledged { consecutive_failures: u32 },
    /// The port is in the terminal unavailable state: the device has refused
    /// [`RecoveryPolicy::DEFAULT_MAX_ATTEMPTS`] consecutive resets, so it will
    /// never prove quiescence. No new work is accepted and nothing further is
    /// reclaimed. This is a decision to stop, not an error to retry.
    Unavailable,
}

/// Narrow counters for the device-flush path.
///
/// ## Why these exist
///
/// "A flush reached the device and the device acknowledged it" is otherwise
/// invisible from the serial log, and a durability claim that cannot be
/// observed is not evidence. These make the difference between *negotiated a
/// flush and completed one* and *had no flush at all* a printed fact rather
/// than an inference from the feature mask.
///
/// ## Why they are safe to trust
///
/// Nothing branches on them: they are incremented on the way out of
/// [`BlockPort::flush_blocking`] and read only by diagnostics and the guest
/// evidence case. A counter that cannot change a decision cannot change the
/// behaviour it measures. They are always compiled (not `cfg(test)`), so the
/// guest path being measured is the same code the tests observe.
pub mod flush_stats {
    use core::sync::atomic::{AtomicU64, Ordering};

    /// Flushes attempted through [`super::BlockPort::flush_blocking`].
    pub static ATTEMPTS: AtomicU64 = AtomicU64::new(0);
    /// Attempts the device acknowledged as completed.
    pub static SYNCED: AtomicU64 = AtomicU64::new(0);
    /// Attempts refused because the device never offered a flush.
    pub static UNSUPPORTED: AtomicU64 = AtomicU64::new(0);
    /// Attempts the device answered with an error.
    pub static FAILED: AtomicU64 = AtomicU64::new(0);
    /// Attempts that timed out, or that the session refused because it was
    /// not in a state where the device could be trusted.
    pub static UNCERTAIN: AtomicU64 = AtomicU64::new(0);
    /// Attempts refused before submission because the session still owned
    /// outstanding writes (the ordering precondition).
    pub static BUSY: AtomicU64 = AtomicU64::new(0);

    /// Polls the most recent flush consumed, and the largest any flush has
    /// consumed, in the transport's own poll-loop iterations — the same unit
    /// the flush spin budget is expressed in.
    ///
    /// These exist because the acceptance kernel is a **release** build
    /// (`scripts/build.sh` passes `--release`) with no `AIOS_LOCK_DIAG`, so
    /// `sync_diag::DIAG` is off there and every hold-time counter in the lock
    /// layer is compiled away. A `DIAG`-gated measurement here would report
    /// zeros on the very device the question is about. The question these
    /// answer is whether the blocking flush wait is a *busy* wait in the
    /// normal case or merely a poll that succeeds immediately.
    ///
    /// `POLLS_LAST` is a plain store, so with more than one port flushing
    /// concurrently it names whichever finished last; that ambiguity is
    /// acceptable because the load-bearing value is the monotone `POLLS_MAX`,
    /// and flushes are serialized by the filesystem lock in practice.
    pub static POLLS_LAST: AtomicU64 = AtomicU64::new(0);
    pub static POLLS_MAX: AtomicU64 = AtomicU64::new(0);
    /// Flush calls whose wait consumed more than one poll — i.e. the calls
    /// where the loop actually had to spin. A run with `POLLS_SPUN == 0` has
    /// never busy-waited at all, which is a stronger and more useful statement
    /// than "the wait is bounded".
    pub static POLLS_SPUN: AtomicU64 = AtomicU64::new(0);

    /// `(attempts, synced, unsupported, failed, uncertain, busy)`.
    pub fn snapshot() -> (u64, u64, u64, u64, u64, u64) {
        (
            ATTEMPTS.load(Ordering::Relaxed),
            SYNCED.load(Ordering::Relaxed),
            UNSUPPORTED.load(Ordering::Relaxed),
            FAILED.load(Ordering::Relaxed),
            UNCERTAIN.load(Ordering::Relaxed),
            BUSY.load(Ordering::Relaxed),
        )
    }

    /// Record one flush call's wait: `last` polls this call consumed, `max`
    /// the transport's monotone worst.
    ///
    /// Called once per `flush_blocking` flush attempt that reached a
    /// transport. `last == 0` means the call never reached the poll loop, and
    /// counts as neither a spin nor a maximum — which is why a refused flush
    /// cannot inflate the spin count.
    pub fn record_polls(last: u32, max: u32) {
        POLLS_LAST.store(u64::from(last), Ordering::Relaxed);
        POLLS_MAX.fetch_max(u64::from(max), Ordering::Relaxed);
        if last > 1 {
            POLLS_SPUN.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// `(polls_last, polls_max, polls_spun)`.
    pub fn poll_snapshot() -> (u64, u64, u64) {
        (
            POLLS_LAST.load(Ordering::Relaxed),
            POLLS_MAX.load(Ordering::Relaxed),
            POLLS_SPUN.load(Ordering::Relaxed),
        )
    }
}

/// What went wrong on the kernel side of a block operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PortError {
    /// Device discovery or bring-up failed.
    Attach(BackendError),
    /// virtio refused the feature set or the queue geometry.
    BringUp,
    /// No payload frame was free.
    NoBuffer,
    /// The session refused the request.
    Submit(SubmitError),
    /// The spin budget ran out with the request still in flight. The buffer
    /// is quarantined: the device may still write it, and only an
    /// acknowledged reset reclaims it.
    SpunOut,
    /// The device completed the request with a non-Ok status.
    Failed(ReqStatus),
    /// Caller asked for a transfer this simple path cannot express.
    BadRequest,
    /// The request was refused before any descriptor was published: it does
    /// not fit the DMA frame backing its token, or its length and sector
    /// count disagree.
    Capacity(Invalid),
    /// A handle was stale, forged, already freed, crossed pool boundaries,
    /// or was released before its completion bound it.
    Ownership(PoolError),
    /// The port is in the terminal unavailable state: the device refused
    /// enough consecutive resets that quiescence can never be established, so
    /// no new work is accepted. Distinct from [`SubmitError::NotReady`], which
    /// is transient — the two call for opposite responses.
    Unavailable,
}

/// A virtio-blk device, ready for I/O.
pub struct BlockPort {
    session: BlockIoSession<VirtioBlkTransport<MmioBackend>>,
    pool: DmaPool,
    /// Device limits recorded at bring-up, for the evidence log. The
    /// session owns the enforcement; these are kept so the probe can state
    /// what the device actually claimed rather than what we assumed.
    negotiated: u64,
    max_sectors: u64,
    /// Whether a real device flush is available. Recorded at bring-up,
    /// alongside `negotiated`, so the filesystem can ask the question without
    /// owning the transport.
    flush_available: bool,
    /// Completions reaped while waiting for a different request.
    ///
    /// A blocking call must not recycle a buffer belonging to a request
    /// somebody else submitted asynchronously and still owns; it holds the
    /// completion here instead, and [`Self::poll`] hands it to that owner.
    stash: VecDeque<Completion>,
    /// Bounded reset-recovery budget and terminal state.
    ///
    /// The policy itself is pure and host-tested
    /// (`aios_storage_block::recovery`); this port only wires it to a device.
    recovery: RecoveryPolicy,
}

impl BlockPort {
    /// Bring up a specific virtio-blk function.
    pub fn attach_on(pci: super::virtio_pci::VirtioPciDevice) -> Result<Self, PortError> {
        // Port identity: the device's PCI location. Handles this port issues
        // are meaningless anywhere else, which is what makes a cross-port
        // handle a checked rejection instead of a silent alias.
        let port_id = (u64::from(pci.bus) << 16) | (u64::from(pci.dev) << 8) | u64::from(pci.func);
        let backend = MmioBackend::attach_on(pci, QUEUE_SIZE).map_err(PortError::Attach)?;
        let programmed = backend.queue_size();
        let transport =
            VirtioBlkTransport::bring_up(backend, programmed).map_err(|_| PortError::BringUp)?;

        // Geometry has to be read before the transport moves into the session.
        let sector_size = transport.sector_size();
        let sector_count = transport.sector_count();
        let max_sectors = u64::from(transport.max_request_sectors());
        let alignment = transport.buffer_alignment();
        // VIRTIO_BLK_F_RO is advisory until something enforces it; the session
        // is what enforces it, so the device's answer is carried straight in.
        let read_only = transport.read_only();
        let negotiated = transport.negotiated_features();
        let flush_available = transport.flush_available();

        let mut session = BlockIoSession::new(
            transport,
            sector_size,
            sector_count,
            max_sectors,
            alignment,
            read_only,
        );
        // Admit heap bookkeeping before pinning any payload frames. Later
        // submissions re-check capacities, including old reset completions.
        session.reserve_requests(DMA_FRAMES).map_err(PortError::Submit)?;
        let mut stash = VecDeque::new();
        session.reserve_completion_stash(&mut stash, DMA_FRAMES)
            .map_err(PortError::Submit)?;
        let pool = DmaPool::with_port(port_id, DMA_FRAMES).ok_or(PortError::NoBuffer)?;
        Ok(Self {
            session,
            pool,
            negotiated,
            max_sectors,
            flush_available,
            stash,
            recovery: RecoveryPolicy::new(RecoveryPolicy::DEFAULT_MAX_ATTEMPTS),
        })
    }

    /// Sector size the device reports.
    pub fn sector_size(&self) -> u32 {
        self.session.sector_size()
    }

    /// Device capacity, in sectors of [`Self::sector_size`].
    pub fn sector_count(&self) -> u64 {
        self.session.sector_count()
    }

    /// True if the medium refuses writes.
    pub fn read_only(&self) -> bool {
        self.session.read_only()
    }

    /// Feature bits the device and driver agreed on.
    pub fn negotiated_features(&self) -> u64 {
        self.negotiated
    }

    /// Whether the device negotiated a real flush. False means
    /// [`Self::flush_blocking`] will report [`SyncError::Unsupported`] — the
    /// honest answer, and the reason a caller that needs durability must
    /// check before claiming it.
    pub fn flush_available(&self) -> bool {
        self.flush_available
    }

    /// Sectors the *device* permits per request. The frame is the smaller,
    /// operative bound; see [`Self::frame_bytes`].
    pub fn max_sectors(&self) -> u64 {
        self.max_sectors
    }

    /// Bytes in each payload frame: the hard ceiling on one transfer.
    pub fn frame_bytes(&self) -> u64 {
        self.pool.frame_bytes()
    }

    /// Payload frames not currently owned by a request.
    pub fn free_buffers(&self) -> usize {
        self.pool.available()
    }

    /// Read sectors starting at `lba` into `buf`, spinning until the device
    /// completes or the spin budget runs out.
    ///
    /// This is the early-boot path: it exists so a partition table or a
    /// superblock can be read before there is a scheduler to yield to. `buf`
    /// must be a whole number of sectors and fit in one payload frame.
    pub fn read_blocking(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), PortError> {
        self.guard_available()?;
        let ss = self.session.sector_size() as usize;
        if ss == 0 || buf.is_empty() || buf.len() % ss != 0 {
            return Err(PortError::BadRequest);
        }
        let sectors = (buf.len() / ss) as u64;
        // One shared rule for every submission path, blocking or not.
        validate::check_payload(
            buf.len() as u64,
            sectors,
            self.session.sector_size(),
            self.pool.frame_bytes(),
        )
        .map_err(PortError::Capacity)?;

        self.session.reserve_completion_stash(&mut self.stash, 1)
            .map_err(PortError::Submit)?;
        let handle = self.pool.alloc().ok_or(PortError::NoBuffer)?;
        // SAFETY: the frame is Reserved and not yet published, so the device
        // does not own it and this is the only live reference. See
        // READ_POISON.
        unsafe { self.pool.bytes_mut(handle, buf.len()) }
            .map_err(PortError::Ownership)?
            .fill(READ_POISON);

        let token = self.pool.token(handle);
        let id = match self
            .session
            .submit_read(lba, sectors, token, buf.len(), None)
        {
            Ok(id) => {
                self.pool
                    .mark_submitted(handle, id.0)
                    .map_err(PortError::Ownership)?;
                id
            }
            Err(e) => {
                // The session rejected it before publication: back to Free.
                self.pool.abort_or_log(handle);
                return Err(PortError::Submit(e));
            }
        };

        match self.spin_for(id) {
            Some(c) => self.finish_read(c, handle, buf),
            // Device ownership is unproven: quarantine, never recycle.
            None => {
                self.pool.quarantine_or_log(id.0);
                Err(PortError::SpunOut)
            }
        }
    }

    /// Poll until `id` completes or the spin budget is exhausted.
    fn spin_for(&mut self, id: RequestId) -> Option<Completion> {
        for _ in 0..BLOCKING_SPINS {
            // A completion already set aside for its owner may be the one
            // this call is waiting for.
            if let Some(pos) = self.stash.iter().position(|c| c.id == id) {
                return self.stash.remove(pos);
            }
            if let Some(c) = self.session.poll(None) {
                if c.id == id {
                    return Some(c);
                }
                // Somebody else's completion. Recycling its buffer here would
                // reclaim a frame its owner still holds a token for, and
                // destroy the payload before they ever read it. Set it aside
                // for `poll` to deliver instead.
                self.stash.push_back(c);
                continue;
            }
            core::hint::spin_loop();
        }
        None
    }

    /// Settle one completion: bind it to its frame, dispose of the frame
    /// according to the status, and for a successful read copy the payload
    /// out. The frame is reclaimed only on a release path that the state
    /// machine authorizes.
    fn finish_read(
        &mut self,
        c: Completion,
        handle: BufferHandle,
        buf: &mut [u8],
    ) -> Result<(), PortError> {
        match c.status {
            ReqStatus::Ok => {
                // Bind the completion to its frame; the pool returns the
                // authoritative handle, which must be the one we staged.
                let bound = self
                    .pool
                    .mark_completed(c.id.0)
                    .map_err(PortError::Ownership)?;
                if bound.addr() != handle.addr() || bound.port() != handle.port() {
                    // The session delivered a request id bound to a different
                    // frame than this call staged: fail closed, leave the
                    // frame Completed (releasable only via its true owner).
                    return Err(PortError::Ownership(PoolError::NotCompleted));
                }
                // SAFETY: the frame is Completed -- the session reaped this
                // completion, so the device has released the buffer and this
                // is the only live reference to it.
                let src =
                    unsafe { self.pool.bytes(handle, buf.len()) }.map_err(PortError::Ownership)?;
                buf.copy_from_slice(src);
                self.pool
                    .release(handle, c.id.0)
                    .map_err(PortError::Ownership)
            }
            // Device confirmed the request is over (with an error), or the
            // session completed it after a successful, acknowledged reset
            // (which reclaimed device-side references). The frame is no
            // longer device-owned: complete and release it.
            ReqStatus::DeviceError | ReqStatus::Reset => {
                let bound = self
                    .pool
                    .mark_completed(c.id.0)
                    .map_err(PortError::Ownership)?;
                self.pool.release_or_log(bound, c.id.0);
                Err(PortError::Failed(c.status))
            }
            // Timeout or cancellation does not prove the device is done:
            // quarantine the frame. Only a later acknowledged reset
            // reclaims it.
            ReqStatus::TimedOut | ReqStatus::Canceled => {
                self.pool.quarantine_or_log(c.id.0);
                Err(PortError::Failed(c.status))
            }
        }
    }

    /// Submit a read without waiting. The caller drives [`Self::poll`] and
    /// owns the returned handle until the matching completion is reaped;
    /// release it with [`Self::release`] and the completion's request id.
    pub fn submit_read(
        &mut self,
        lba: u64,
        sectors: u64,
        len: usize,
        deadline: Option<u64>,
    ) -> Result<(RequestId, BufferHandle), PortError> {
        self.guard_available()?;
        // The session checks `len` against the sector count, but knows
        // nothing about how big the buffer behind the token is. Without this
        // the asynchronous path would publish a descriptor longer than the
        // frame -- the blocking path's 4096-byte guard never covered it.
        validate::check_payload(
            len as u64,
            sectors,
            self.session.sector_size(),
            self.pool.frame_bytes(),
        )
        .map_err(PortError::Capacity)?;

        self.session.reserve_completion_stash(&mut self.stash, 1)
            .map_err(PortError::Submit)?;
        let handle = self.pool.alloc().ok_or(PortError::NoBuffer)?;
        // SAFETY: the frame is Reserved and not yet published. Poisoned for
        // the same reason as the blocking path: a read that transfers
        // nothing must not hand back whatever the frame last held.
        unsafe { self.pool.bytes_mut(handle, len) }
            .map_err(PortError::Ownership)?
            .fill(READ_POISON);

        let token = self.pool.token(handle);
        match self.session.submit_read(lba, sectors, token, len, deadline) {
            Ok(id) => {
                self.pool
                    .mark_submitted(handle, id.0)
                    .map_err(PortError::Ownership)?;
                Ok((id, handle))
            }
            Err(e) => {
                // Refused before publication: back to Free.
                self.pool.abort_or_log(handle);
                Err(PortError::Submit(e))
            }
        }
    }

    /// Write sectors from `buf` to `lba`, spinning until the device completes.
    ///
    /// The counterpart to [`Self::read_blocking`], and the control that makes
    /// a refusal meaningful: a rejection is only evidence of enforcement if
    /// the same call succeeds where the device permits it.
    pub fn write_blocking(&mut self, lba: u64, buf: &[u8]) -> Result<(), PortError> {
        self.guard_available()?;
        let ss = self.session.sector_size() as usize;
        if ss == 0 || buf.is_empty() || buf.len() % ss != 0 {
            return Err(PortError::BadRequest);
        }
        let sectors = (buf.len() / ss) as u64;
        validate::check_payload(
            buf.len() as u64,
            sectors,
            self.session.sector_size(),
            self.pool.frame_bytes(),
        )
        .map_err(PortError::Capacity)?;

        self.session.reserve_completion_stash(&mut self.stash, 1)
            .map_err(PortError::Submit)?;
        let handle = self.pool.alloc().ok_or(PortError::NoBuffer)?;
        // SAFETY: the frame is Reserved and not yet published, so the device
        // does not own it and this is the only live reference.
        unsafe { self.pool.bytes_mut(handle, buf.len()) }
            .map_err(PortError::Ownership)?
            .copy_from_slice(buf);

        let token = self.pool.token(handle);
        let id = match self
            .session
            .submit_write(lba, sectors, token, buf.len(), None)
        {
            Ok(id) => {
                self.pool
                    .mark_submitted(handle, id.0)
                    .map_err(PortError::Ownership)?;
                id
            }
            Err(e) => {
                // Refused before the ledger took it: back to Free.
                self.pool.abort_or_log(handle);
                return Err(PortError::Submit(e));
            }
        };

        match self.spin_for(id) {
            Some(c) => match c.status {
                ReqStatus::Ok => {
                    let bound = self
                        .pool
                        .mark_completed(c.id.0)
                        .map_err(PortError::Ownership)?;
                    if bound.addr() != handle.addr() || bound.port() != handle.port() {
                        return Err(PortError::Ownership(PoolError::NotCompleted));
                    }
                    self.pool
                        .release(bound, c.id.0)
                        .map_err(PortError::Ownership)
                }
                ReqStatus::DeviceError | ReqStatus::Reset => {
                    let bound = self
                        .pool
                        .mark_completed(c.id.0)
                        .map_err(PortError::Ownership)?;
                    // Same reasoning as the async poll path below: the
                    // release targets the frame just marked Completed, so a
                    // refusal here is unexpected, not routine.
                    self.pool.release_or_log(bound, c.id.0);
                    Err(PortError::Failed(c.status))
                }
                ReqStatus::TimedOut | ReqStatus::Canceled => {
                    self.pool.quarantine_or_log(c.id.0);
                    Err(PortError::Failed(c.status))
                }
            },
            // Device ownership is unproven: quarantine, never recycle.
            None => {
                self.pool.quarantine_or_log(id.0);
                Err(PortError::SpunOut)
            }
        }
    }

    /// Offer a write to the session and report its answer.
    ///
    /// The session validates before it touches the DMA ledger or the
    /// transport, so a refused write reaches no hardware and strands no
    /// buffer — this is how the read-only guarantee is observed from the
    /// kernel without risking the medium.
    ///
    /// On a writable device the session *accepts*, and the write really does
    /// go to the device; the handle then belongs to the request until its
    /// completion is reaped. Callers that only want to observe a refusal must
    /// therefore only call this where a refusal is certain.
    pub fn try_write(
        &mut self,
        lba: u64,
        sectors: u64,
        payload: &[u8],
    ) -> Result<(RequestId, BufferHandle), PortError> {
        self.guard_available()?;
        // Takes the bytes rather than a length: a write must never publish a
        // recycled frame's contents.
        validate::check_payload(
            payload.len() as u64,
            sectors,
            self.session.sector_size(),
            self.pool.frame_bytes(),
        )
        .map_err(PortError::Capacity)?;

        self.session.reserve_completion_stash(&mut self.stash, 1)
            .map_err(PortError::Submit)?;
        let handle = self.pool.alloc().ok_or(PortError::NoBuffer)?;
        // SAFETY: the frame is Reserved and not yet published, so the device
        // does not own it and this is the only live reference.
        unsafe { self.pool.bytes_mut(handle, payload.len()) }
            .map_err(PortError::Ownership)?
            .copy_from_slice(payload);

        let token = self.pool.token(handle);
        match self
            .session
            .submit_write(lba, sectors, token, payload.len(), None)
        {
            Ok(id) => {
                self.pool
                    .mark_submitted(handle, id.0)
                    .map_err(PortError::Ownership)?;
                Ok((id, handle))
            }
            Err(e) => {
                self.pool.abort_or_log(handle);
                Err(PortError::Submit(e))
            }
        }
    }

    /// Reap at most one completion. `now` is the caller's clock, for deadline
    /// expiry; `None` disables it.
    ///
    /// The completion is settled against the frame lifecycle before it is
    /// delivered: an Ok completion marks its frame Completed, so the caller
    /// may read the payload and then [`Self::release`] it with the
    /// completion's request id; a timed-out or cancelled completion
    /// quarantines its frame — device ownership is unproven; a
    /// DeviceError/Reset completion releases its frame (the device provably
    /// let go, and a Reset completion only follows an acknowledged reset).
    pub fn poll(&mut self, now: Option<u64>) -> Option<Completion> {
        // Anything a blocking call set aside belongs to its submitter and is
        // delivered before newly reaped work, so completions stay in order.
        let c = match self.stash.pop_front() {
            Some(c) => c,
            None => self.session.poll(now)?,
        };
        match c.status {
            ReqStatus::Ok => {
                // Bind the completion to its frame. This is the one discard
                // in this file that stays deliberately silent, and the reason
                // is that its failure state is already the safe one: a refusal
                // means the frame is not this pool's, or is no longer
                // Submitted, so the frame remains Submitted — the state that
                // must never be recycled. The caller's own release then fails
                // closed with `InFlight` rather than returning the frame, and
                // the timeout/cancel arm's `quarantine_or_log` (or a later
                // acknowledged reset) is what moves it out. Nothing is lost
                // silently here, so there is nothing to count.
                let _ = self.pool.mark_completed(c.id.0);
                Some(c)
            }
            ReqStatus::DeviceError | ReqStatus::Reset => {
                if let Ok(bound) = self.pool.mark_completed(c.id.0) {
                    self.pool.release_or_log(bound, c.id.0);
                }
                Some(c)
            }
            ReqStatus::TimedOut | ReqStatus::Canceled => {
                self.pool.quarantine_or_log(c.id.0);
                Some(c)
            }
        }
    }

    /// Return a reaped, successful completion's buffer to the pool.
    ///
    /// Authority is the frame's current handle **plus the completion's
    /// request id**: a handle alone no longer releases anything. A premature
    /// release — the completion has not been reaped, so the frame is still
    /// Submitted — fails with [`PoolError::InFlight`] and the frame stays
    /// unavailable.
    pub fn release(&mut self, handle: BufferHandle, req: u64) -> Result<(), PoolError> {
        self.pool.release(handle, req)
    }

    /// Synchronize the device's volatile cache to stable media, blocking
    /// until the device completes the flush or the transport's own bounded
    /// wait expires.
    ///
    /// This is the kernel's durability point. It deliberately does **not**
    /// allocate a payload frame: a flush carries no data, so there is no
    /// buffer to leak, quarantine, or hand back. What it can leave behind is
    /// a *descriptor chain*, and only on [`SyncError::Timeout`] — the
    /// transport parks that chain rather than reclaiming it, because the
    /// device may still be reading it. Repeated timeouts therefore consume
    /// descriptors monotonically until the ring refuses further work with
    /// `Exhausted`; they cannot silently recycle a chain the device still owns.
    ///
    /// The outcome is returned verbatim. `Ok(())` means the device
    /// acknowledged a completed flush and nothing weaker.
    ///
    /// ## The one place this path triggers recovery
    ///
    /// [`SyncError::Exhausted`] is not a caller error and reaping cannot clear
    /// it: the session already established that it owns nothing, so the
    /// missing capacity is chains this transport is still holding for a device
    /// that never proved it released them. That is precisely the condition a
    /// reset is for, so one bounded [`Self::recover`] is attempted, and if the
    /// device acknowledges, the flush is submitted **once** more.
    ///
    /// Retrying here is safe for a reason specific to this call: a flush is
    /// idempotent. It asks the device to synchronize; it adds no data and
    /// changes no state the caller owns. This is not the "blindly retry a
    /// non-idempotent write after an uncertain completion" that this layer must
    /// never do — nothing on this path re-issues a write.
    ///
    /// ## What the retried flush's `Ok(())` does **not** establish
    ///
    /// A barrier that completes after a reset covers the device's cache *as it
    /// stands after the reset*. It cannot be used to argue that anything
    /// written before the reset is durable, and this is not a technicality:
    /// whether a reset preserves or discards the volatile write cache is device
    /// behaviour, and the driver has no way to observe which happened. Under the
    /// discarding reading, writes the device had already acknowledged are **gone**
    /// — not unflushed — and the retried flush then synchronizes an empty cache
    /// and returns `Ok(())`. Reporting that as a durability point for the
    /// caller's earlier writes would be a false claim that no ordering of
    /// flushes can repair, because the data was destroyed rather than
    /// mis-ordered.
    ///
    /// The driver cannot distinguish the two readings, so the honest position is
    /// the weaker one: **durability of everything written before the reset is
    /// unproven.** This method still returns the flush's own result — a barrier
    /// is a barrier, and the caller needs the port to work again — but the
    /// occurrence is counted in [`recovery_stats::FLUSH_AFTER_RESET`] so the
    /// condition is auditable rather than silent.
    ///
    /// A strict fix needs an interface that can *say* "durability state
    /// invalidated", which is a change to `SyncError` and to every caller's
    /// mapping. That is deliberately **not** done here; it crosses into the
    /// integration lane and is recorded as a proposal instead. See
    /// `docs/WORKBUDDY_DEVICE_FAILURE_TESTS_20260926.md` and the filesystem
    /// consequence analysis in `docs/WORKBUDDY_DEVICE_JOURNAL_CONSEQUENCES_20260926.md`.
    /// The model-side witness is
    /// `tools/cache-model/src/journal.rs`,
    /// `a_barrier_after_a_cache_discarding_reset_covers_nothing_before_it`.
    ///
    /// The trigger is deliberately narrow. Recovery is *not* attempted on a
    /// timeout, even though a timeout is what fills the quarantine: a slow
    /// device that would have answered on the next spin should not have its
    /// queue torn down, and a refused reset would leave the session `Failed`
    /// and the whole port unusable. Waiting until the ring is genuinely full
    /// means the device has already failed repeatedly, and there is nothing
    /// outstanding whose failure a reset could cause.
    pub fn flush_blocking(&mut self) -> Result<(), SyncError> {
        use core::sync::atomic::Ordering;
        if !self.recovery.allows_new_work() {
            // A port that cannot prove the device released anything must not
            // claim durability for it either. Nothing is submitted, so this is
            // not counted as an attempt against the device.
            flush_stats::UNCERTAIN.fetch_add(1, Ordering::Relaxed);
            return Err(SyncError::Reset);
        }
        flush_stats::ATTEMPTS.fetch_add(1, Ordering::Relaxed);
        let mut result = self.session.flush();
        // What that call actually waited on. Recorded per attempt, so the
        // second (post-recovery) flush below is accounted separately rather
        // than hidden behind the first.
        if let Some((last, max)) = self.session.last_flush_polls() {
            flush_stats::record_polls(last, max);
        }

        // Whether the flush below is satisfied *after* a reset. If it is, its
        // `Ok(())` is a weaker statement than a normal barrier's: it covers the
        // device's cache as it stands after the reset, not what was written
        // before it. Recorded so that the difference is auditable rather than
        // silent -- see `recovery_stats::FLUSH_AFTER_RESET`.
        let mut satisfied_after_reset = false;

        if matches!(result, Err(SyncError::Exhausted)) {
            match self.recover() {
                RecoveryOutcome::Recovered { .. } => {
                    flush_stats::ATTEMPTS.fetch_add(1, Ordering::Relaxed);
                    result = self.session.flush();
                    if let Some((last, max)) = self.session.last_flush_polls() {
                        flush_stats::record_polls(last, max);
                    }
                    satisfied_after_reset = result.is_ok();
                }
                // The device would not prove it released the chains, so the
                // capacity is still gone and the session is no longer in a
                // state where a flush can be ordered at all. `Reset` says that;
                // repeating `Exhausted` would suggest that reaping helps.
                RecoveryOutcome::NotAcknowledged { .. } | RecoveryOutcome::Unavailable => {
                    result = Err(SyncError::Reset);
                }
            }
        }

        if satisfied_after_reset {
            recovery_stats::FLUSH_AFTER_RESET.fetch_add(1, Ordering::Relaxed);
        }

        match result {
            Ok(()) => {
                flush_stats::SYNCED.fetch_add(1, Ordering::Relaxed);
            }
            Err(SyncError::Unsupported) => {
                flush_stats::UNSUPPORTED.fetch_add(1, Ordering::Relaxed);
            }
            Err(SyncError::DeviceError) => {
                flush_stats::FAILED.fetch_add(1, Ordering::Relaxed);
            }
            Err(SyncError::Timeout) | Err(SyncError::Reset) => {
                flush_stats::UNCERTAIN.fetch_add(1, Ordering::Relaxed);
            }
            // `Exhausted` reaching here means the recovery attempt did not
            // happen (the port was already unavailable and returned early, so
            // `result` was never `Exhausted`). Counted with the ordering
            // refusals because both are "nothing was submitted", but kept as
            // its own variant on the wire so a caller can tell them apart.
            Err(SyncError::Busy) | Err(SyncError::Exhausted) => {
                flush_stats::BUSY.fetch_add(1, Ordering::Relaxed);
            }
        }
        result
    }

    /// Reset recovery for this port. `ok` must reflect whether the transport
    /// reset was **acknowledged as successful**: only then are Submitted and
    /// Quarantined frames reclaimed (with fresh generations, so every stale
    /// handle dies). A failed reset reclaims nothing. Returns the number of
    /// frames reclaimed.
    pub fn note_reset_result(&mut self, ok: bool) -> usize {
        self.pool.reclaim_after_reset(ok)
    }

    /// Whether the port has reached the terminal unavailable state. A port in
    /// this state accepts no new work and reclaims nothing further; it is a
    /// decision, not a transient condition.
    pub fn is_unavailable(&self) -> bool {
        self.recovery.is_unavailable()
    }

    /// Consecutive resets this device has refused, since the last
    /// acknowledgement.
    pub fn recovery_failures(&self) -> u32 {
        self.recovery.consecutive_failures()
    }

    /// Refuse new work while the port is unavailable.
    ///
    /// Separate from the session's own `NotReady`, because the two mean
    /// different things to a caller: `NotReady` says "the device is mid-reset,
    /// try again", this says "the device will never prove it let go, stop".
    fn guard_available(&self) -> Result<(), PortError> {
        if self.recovery.allows_new_work() {
            Ok(())
        } else {
            Err(PortError::Unavailable)
        }
    }

    /// **Reset-driven recovery: one bounded attempt to re-establish
    /// quiescence.**
    ///
    /// ## What this establishes, and what it does not
    ///
    /// A device that times out, never completes and never resets retains one
    /// descriptor chain per timeout; the transport quarantines those rather
    /// than recycling them, and the pool quarantines the payload frames. The
    /// **only** way out is an acknowledged reset, because that is the only
    /// observation that proves the device released what it held. This method
    /// asks for one, and reclaims strictly on the answer.
    ///
    /// ## Bounded by construction
    ///
    /// One reset attempt per call. There is no retry loop here: the caller
    /// decides whether to try again, and after [`MAX_RECOVERY_ATTEMPTS`]
    /// consecutive refusals the port enters a terminal state and stops
    /// accepting work. A device that can never be quiesced must produce a
    /// bounded failure, not an unbounded attempt.
    ///
    /// ## Why a refusal reclaims nothing
    ///
    /// `reclaim_after_reset(false)` returns zero, deliberately. A refused
    /// reset means the device may still be reading the descriptor table and
    /// writing the used ring, so returning those frames would be a
    /// use-after-free — and, for a write, could hand a caller a buffer the
    /// device is still filling. **Nothing here frees DMA-visible memory in
    /// order to recover capacity.** Capacity is recovered only as a
    /// consequence of proving the device is done.
    ///
    /// ## In-flight requests
    ///
    /// They are failed, never retried. A request whose completion was
    /// uncertain may have been a non-idempotent write, and re-issuing it would
    /// be a second write the caller did not ask for. They surface as
    /// [`ReqStatus::Reset`] through [`Self::poll`], so their owner learns the
    /// outcome instead of being left waiting.
    ///
    /// ## Serialization
    ///
    /// `&mut self` is the whole of it, and it is sufficient: submission,
    /// polling and reset all take `&mut self`, so two recovery attempts cannot
    /// interleave, and no submission can slip in between the transport reset
    /// and the reclamation. Recovery is *not* re-entrant and does not need to
    /// be. Across ports the state is disjoint — each owns its own session,
    /// transport and pool — so a recovery on one device cannot corrupt
    /// another's queue.
    ///
    /// The queue itself is rebuilt by the backend's reset, which replays the
    /// negotiated features and re-programs the queue before returning
    /// (`MmioBackend::reset`); this method does not re-implement that, and a
    /// reset that returns `Ok` is the assertion that it happened.
    pub fn recover(&mut self) -> RecoveryOutcome {
        use core::sync::atomic::Ordering;
        recovery_stats::ATTEMPTS.fetch_add(1, Ordering::Relaxed);

        if !self.recovery.allows_new_work() {
            // Terminal. Touching the queue here would be exactly the unsafe
            // reuse this state exists to prevent, so the attempt is declined
            // rather than honoured.
            return RecoveryOutcome::Unavailable;
        }

        // One attempt. `session.reset` fails every request it owned, asks the
        // transport to reset, and returns the device's answer.
        let acknowledged = self.session.reset().is_ok();

        // The reclamation, and the only place it happens. A refused reset
        // recycles nothing.
        let frames_reclaimed = self.note_reset_result(acknowledged);

        // Hand every completion the reset produced to its owner. On a
        // successful reset the frames are already Free above, so `poll`'s
        // guarded `mark_completed` leaves them alone rather than
        // double-reclaiming; on a refused reset the *parked* requests' frames
        // are still Submitted (they never reached the device) and `poll`
        // releases them through the normal path.
        let mut requests_failed = 0usize;
        while let Some(c) = self.session.poll(None) {
            self.stash.push_back(c);
            requests_failed += 1;
        }

        // The decision itself lives in `aios_storage_block::recovery`, where
        // the whole ladder from "refused once" to "terminal" is host-tested
        // without a device. This method only feeds it and acts on the answer.
        match if acknowledged {
            self.recovery.note_acknowledged()
        } else {
            self.recovery.note_refused()
        } {
            RecoveryDecision::Recovered => {
                recovery_stats::ACKNOWLEDGED.fetch_add(1, Ordering::Relaxed);
                recovery_stats::FRAMES_RECLAIMED
                    .fetch_add(frames_reclaimed as u64, Ordering::Relaxed);
                recovery_stats::REQUESTS_FAILED
                    .fetch_add(requests_failed as u64, Ordering::Relaxed);
                RecoveryOutcome::Recovered {
                    frames_reclaimed,
                    requests_failed,
                }
            }
            RecoveryDecision::Retry {
                consecutive_failures,
            } => {
                recovery_stats::REFUSED.fetch_add(1, Ordering::Relaxed);
                RecoveryOutcome::NotAcknowledged {
                    consecutive_failures,
                }
            }
            RecoveryDecision::Unavailable => {
                recovery_stats::REFUSED.fetch_add(1, Ordering::Relaxed);
                recovery_stats::UNAVAILABLE_ENTERED.fetch_add(1, Ordering::Relaxed);
                RecoveryOutcome::Unavailable
            }
        }
    }
}
