//! virtio-blk transport: the driver-side half of the virtio-blk request
//! path, over a backend seam.
//!
//! [`VirtioBlkTransport`] implements `aios_storage_block`'s
//! [`BlockTransport`] using a split virtqueue ([`super::virtqueue`]) and a
//! [`VirtioBackend`] — the seam the real kernel MMIO code will implement
//! (common-config writes, notify doorbells, ISR/used-ring reads, DMA
//! windows). On the host, tests drive a fake device.
//!
//! Ownership rules implemented here:
//!
//! - every submitted request reserves a 3-descriptor chain (header, data,
//!   status); the chain stays outstanding until the device's used-ring entry
//!   is reaped;
//! - completions are correlated by the session's cookie, mapped to the chain
//!   head; a used entry whose head matches no outstanding chain is a stale
//!   (pre-reset) completion and is **dropped** — heads are reused after
//!   reclaim, so matching by head alone would be an ABA bug;
//! - reset clears the cookie/head maps and returns every chain, so no
//!   descriptor or request leaks across a device reset.

use alloc::vec::Vec;

use aios_storage_block::session::{BlockTransport, DeviceStatus, Op, RawRequest, TransportError};
use aios_storage_block::SyncError;

use super::features::{self, FeatureError};
use super::virtqueue::{reserve, Desc, QueueError, SplitVirtqueue};

/// virtio-blk request type codes.
pub const REQ_TYPE_IN: u32 = 0; // device -> driver (read)
pub const REQ_TYPE_OUT: u32 = 1; // driver -> device (write)
/// VIRTIO_BLK_T_FLUSH (virtio 1.1 §5.2.6.2): a request with no payload. The
/// device must not report it complete until every write it has acknowledged
/// is on stable media. `sector` is ignored and is sent as 0.
pub const REQ_TYPE_FLUSH: u32 = 4;
/// virtio-blk status byte values.
pub const STATUS_OK: u8 = 0;
pub const STATUS_IOERR: u8 = 1;
pub const STATUS_UNSUPPORTED: u8 = 2;

/// Spin budget for the blocking flush wait.
///
/// A flush has to block — its whole meaning is "wait for completion" — but it
/// must not block forever: a wedged device would then hang the caller, which
/// is strictly worse than reporting [`SyncError::Timeout`]. This is an
/// iteration count, not a clock, for the same reason `BLOCKING_SPINS` in the
/// kernel adapter is: the early-boot path has no dependable clock.
pub const FLUSH_SPINS: u32 = 50_000_000;

/// Descriptor-chain shape of a flush: header (device-readable) + status
/// (device-writable). There is no payload descriptor, which is exactly why a
/// flush cannot reuse the read/write chain builder.
const FLUSH_CHAIN_DESCS: usize = 2;

/// The 16-byte virtio-blk request header (desc 0, device-read).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlkReqHeader {
    pub req_type: u32,
    pub reserved: u32,
    /// Sector offset in 512-byte units, per the virtio-blk spec, regardless
    /// of the device's blk_size.
    pub sector: u64,
}

/// One device-side completion as popped from the used ring.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UsedElem {
    /// Head descriptor of the completed chain.
    pub head: u16,
    /// Bytes the device wrote (per spec; informational for the driver).
    pub len: u32,
    /// virtio-blk status byte (desc 2 contents).
    pub status: u8,
}

/// The platform seam. The kernel MMIO backend implements this; host tests
/// use a fake device. All methods are infallible bookkeeping — real error
/// surfaces (ISR status, config-space read faults) belong to the kernel
/// adapter phase.
pub trait VirtioBackend {
    /// Device-advertised feature bits.
    fn device_features(&self) -> u64;
    /// Driver acknowledges its feature subset (common config write).
    /// Acknowledge the driver's feature subset. Fails if the device refuses
    /// the set (FEATURES_OK cleared).
    fn set_driver_features(&mut self, features: u64) -> Result<(), BackendError>;
    /// Program a queue's size in the common config (layout registers follow
    /// in the real backend).
    /// Program a queue's layout and enable it. Fails if the device's own
    /// notify configuration does not validate.
    fn set_queue(&mut self, queue_index: u16, size: u16) -> Result<(), BackendError>;
    /// virtio-blk device config: capacity in 512-byte sectors.
    fn capacity_sectors(&self) -> u64;
    /// Device config: blk_size (honored only if the feature is negotiated).
    fn blk_size(&self) -> u32 {
        512
    }
    /// Device config: read-only medium.
    fn read_only(&self) -> bool {
        false
    }
    /// Per-request cap in sectors (from size_max/seg_max on a real device).
    fn max_request_sectors(&self) -> u32 {
        128
    }
    /// The device observed one avail buffer with this head.
    fn notify(&mut self, head: u16);
    /// Materialize the real descriptor chain for `head` before it is made
    /// available to the device.
    ///
    /// `parts` are this chain's descriptor indices in chain order:
    /// `[header, data, status]`. `data_addr` is the payload of the request's
    /// `DmaToken` (the kernel passes a physical address) and `data_len` its
    /// length; `device_writes` is true for reads (the device fills the
    /// buffer) and false for writes.
    ///
    /// The header and status descriptors are the backend's own DMA memory,
    /// so only the data descriptor has to cross this seam.
    ///
    /// Called after [`Self::write_header`] and before [`Self::notify`].
    /// Defaults to a no-op: host models carry the buffer in their own
    /// bookkeeping and own no descriptor memory.
    fn program_chain(
        &mut self,
        _head: u16,
        _parts: &[u16],
        _data_addr: u64,
        _data_len: u32,
        _device_writes: bool,
    ) {
    }

    /// Materialize the descriptor chain for a flush: `[header, status]`.
    ///
    /// A separate seam from [`Self::program_chain`] on purpose. A flush has
    /// no payload descriptor, so it is a two-descriptor chain; forcing it
    /// through the three-descriptor read/write shape would mean publishing a
    /// zero-length payload descriptor the device never asked for, and the
    /// kernel backend's own `parts.len() != 3` guard would silently skip the
    /// programming entirely — a flush that reaches the device with an
    /// unprogrammed chain.
    ///
    /// Called after [`Self::write_header`] and before [`Self::notify`].
    /// Defaults to a no-op for host models that carry no descriptor memory.
    fn program_flush_chain(&mut self, _head: u16, _parts: &[u16]) {}

    /// Device wrote the request header into desc memory (model hook; lets
    /// tests assert sector/op translation).
    fn write_header(&mut self, head: u16, hdr: BlkReqHeader);
    /// Pop one used-ring entry the device has posted.
    fn take_used(&mut self) -> Option<UsedElem>;
    /// Reset the device: all device-side state (including queued used
    /// entries) is discarded before this returns.
    /// Reset the device. On `Err` the driver must assume the device still
    /// owns every buffer it was given: nothing may be reclaimed or reused.
    fn reset(&mut self) -> Result<(), BackendError>;
}

/// Why a hardware-side backend operation failed.
///
/// The backend is the only layer that can tell whether the *device* actually
/// did what it was told. Reporting that has to be possible, or a driver ends
/// up telling the session a reset succeeded when the device never
/// acknowledged it, and the session hands device-owned DMA back to callers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendError {
    /// The device did not acknowledge a reset within the driver's bound.
    /// Its rings and buffers must be treated as still device-owned.
    ResetTimeout,
    /// The device cleared FEATURES_OK: it will not accept the driver's set.
    FeaturesRejected,
    /// A device-supplied window, offset or geometry failed validation.
    BadConfig,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BringUpError {
    Features(FeatureError),
    Queue(QueueError),
    /// The hardware backend refused a bring-up step.
    Backend(BackendError),
    /// Device geometry the driver refuses (blk_size must be a power-of-two
    /// multiple of 512).
    BadConfig,
}

/// virtio-blk transport over `B`. Feed it to `BlockIoSession::new` with the
/// geometry getters below.
pub struct VirtioBlkTransport<B: VirtioBackend> {
    backend: B,
    queue: SplitVirtqueue,
    /// session cookie -> chain head.
    inflight: Vec<(u64, u16)>,
    /// chain head -> (session cookie, bytes this chain made device-writable).
    /// The second half is what a completion's reported length is checked
    /// against; a success status alone does not prove the payload arrived.
    heads: Vec<(u16, (u64, u64))>,
    /// Chain heads belonging to a flush that was submitted but whose
    /// completion never arrived inside the spin budget.
    ///
    /// A timed-out flush's chain is **not** reclaimed: the device may still
    /// be reading its header and writing its status byte, so returning those
    /// descriptors to the free pool would be a use-after-free of the
    /// descriptor table. They are parked here instead, and `poll` reclaims
    /// them the moment the device finally posts the matching used entry —
    /// reporting no cookie, because a flush has none and because the caller
    /// was already told the outcome was unknown.
    flush_quarantine: Vec<u16>,
    /// Spin budget for the blocking flush wait. A field rather than the
    /// constant so a host test can drive the timeout path without spinning
    /// fifty million times; the production value is [`FLUSH_SPINS`].
    flush_spins: u32,
    /// Polls the most recent flush consumed, and the largest any flush has
    /// consumed on this transport.
    ///
    /// ## Why these are always compiled, not `cfg(test)` or `DIAG`-gated
    ///
    /// The question they answer is "is the blocking wait actually a *busy*
    /// wait in the normal case?" — which is a measurement, not an assertion,
    /// and it has to be taken on the acceptance device, in the release kernel
    /// the acceptance run boots. That kernel has `sync_diag::DIAG` off (it is
    /// a release build without `AIOS_LOCK_DIAG`), so every hold-time and
    /// contention counter in the lock layer is compiled away there; a
    /// `DIAG`-gated counter here would report zeros and measure nothing.
    /// These two are plain integers touched once per flush, they branch on
    /// nothing, and they are never read by the flush itself — a counter that
    /// cannot change a decision cannot change the behaviour it measures.
    ///
    /// A successful flush that the device answers immediately records `1`:
    /// the loop's first `take_used` found the completion and returned. A
    /// flush that exhausts the budget records `flush_spins`, because that is
    /// exactly how many polls it spent. So `flush_polls_max` is the observed
    /// cost of the worst flush on this device, in units the timeout budget is
    /// also expressed in — the only way to see how much headroom the budget
    /// actually had.
    ///
    /// Both describe the most recent [`BlockTransport::flush`] **call** on
    /// this transport: `last` is `0` when that call did not reach the poll
    /// loop (an unsupported feature, a chain still owned, a ring with no
    /// room, or a malformed chain), and `0` before the first call ever.
    /// `max` is monotone over the transport's life.
    flush_polls_last: u32,
    flush_polls_max: u32,
    negotiated: u64,
    sector_size: u32,
    sector_count: u64,
    max_request_sectors: u32,
    /// How many times this transport has *successfully* reset the device.
    /// Bumped only when the device acknowledged the reset (which is also the
    /// only time every chain is reclaimed and every cookie<->head correlation
    /// is wiped); a resets that the device never acknowledged leaves it
    /// unchanged. Every chain pushed after a bump is owned under the new
    /// generation, and `poll` resolves a used-ring entry *only* against the
    /// currently owned chains -- so a completion left over from an older
    /// generation can never surface an older generation's cookie.
    generation: u64,
}

impl<B: VirtioBackend> VirtioBlkTransport<B> {
    /// Negotiate features, program queue 0, and read the device geometry.
    pub fn bring_up(backend: B, queue_size: u16) -> Result<Self, BringUpError> {
        Self::bring_up_with_reservation(backend, queue_size, &mut || Ok(()))
    }

    fn bring_up_with_reservation(
        mut backend: B,
        queue_size: u16,
        admit: &mut impl FnMut() -> Result<(), QueueError>,
    ) -> Result<Self, BringUpError> {
        // Admit all local bookkeeping before touching backend features.
        // Even device_features() can write feature-selector registers; a
        // refused reservation must precede that query as well as FEATURES_OK.
        let queue =
            SplitVirtqueue::new_with_reservation(queue_size, admit).map_err(BringUpError::Queue)?;
        // Each owned head consumes at least one queue descriptor. Reserve
        // queue_size entries for every table before enabling the queue, so
        // submission, completion, timeout quarantine and reset cannot grow
        // bookkeeping after notification.
        let mut inflight = Vec::new();
        reserve(&mut inflight, queue_size as usize, admit).map_err(BringUpError::Queue)?;
        let mut heads = Vec::new();
        reserve(&mut heads, queue_size as usize, admit).map_err(BringUpError::Queue)?;
        let mut flush_quarantine = Vec::new();
        reserve(&mut flush_quarantine, queue_size as usize, admit).map_err(BringUpError::Queue)?;

        let negotiated =
            features::negotiate(backend.device_features()).map_err(BringUpError::Features)?;
        backend
            .set_driver_features(negotiated)
            .map_err(BringUpError::Backend)?;

        let blk_size = if negotiated & features::BLK_F_BLK_SIZE != 0 {
            backend.blk_size()
        } else {
            512
        };
        if blk_size < 512 || !blk_size.is_power_of_two() || blk_size % 512 != 0 {
            return Err(BringUpError::BadConfig);
        }

        backend
            .set_queue(0, queue_size)
            .map_err(BringUpError::Backend)?;

        let sector_count = backend.capacity_sectors();
        let max_request_sectors = backend.max_request_sectors();

        Ok(VirtioBlkTransport {
            backend,
            queue,
            inflight,
            heads,
            flush_quarantine,
            flush_spins: FLUSH_SPINS,
            flush_polls_last: 0,
            flush_polls_max: 0,
            negotiated,
            sector_size: blk_size,
            sector_count,
            max_request_sectors,
            generation: 0,
        })
    }

    pub fn negotiated_features(&self) -> u64 {
        self.negotiated
    }

    /// Geometry getters for `BlockIoSession::new`.
    pub fn sector_size(&self) -> u32 {
        self.sector_size
    }
    pub fn sector_count(&self) -> u64 {
        self.sector_count
    }
    pub fn max_request_sectors(&self) -> u32 {
        self.max_request_sectors
    }
    /// Buffers must be aligned to the device block size.
    pub fn buffer_alignment(&self) -> u64 {
        u64::from(self.sector_size)
    }
    pub fn read_only(&self) -> bool {
        self.negotiated & features::BLK_F_RO != 0
    }

    /// Whether the device offered, and the driver negotiated,
    /// `VIRTIO_BLK_F_FLUSH`. False means every [`BlockTransport::flush`] on
    /// this transport returns [`SyncError::Unsupported`] — the honest answer,
    /// not a silent success.
    pub fn flush_available(&self) -> bool {
        self.negotiated & features::BLK_F_FLUSH != 0
    }

    /// Flush chains whose completion never arrived and which are still
    /// device-owned. Diagnostics/tests only: this is the quarantine, and it
    /// is the reason a timed-out flush does not leak a descriptor silently.
    pub fn flushes_quarantined(&self) -> usize {
        self.flush_quarantine.len()
    }

    /// Reclaim a quarantined flush chain if the device has just released it.
    /// Returns true if `head` belonged to a flush we had given up on.
    fn reap_quarantined_flush(&mut self, head: u16) -> bool {
        let Some(index) = self.flush_quarantine.iter().position(|&h| h == head) else {
            return false;
        };
        self.flush_quarantine.swap_remove(index);
        // The device posted a used entry for this head, so it has finished
        // with the chain; the descriptors may go back to the pool.
        let _ = self.queue.reclaim_chain(head);
        true
    }

    /// Outstanding chains (diagnostics).
    pub fn chains_outstanding(&self) -> usize {
        self.queue.chains_outstanding()
    }

    /// Reset generations completed by this transport (0 before the first
    /// acknowledged reset). Diagnostics/tests only: lets callers observe that
    /// a successful reset actually regenerated the ownership state, and that
    /// a failed one did not.
    pub fn reset_generation(&self) -> u64 {
        self.generation
    }

    /// Polls the most recent flush consumed, and the largest any flush has
    /// consumed on this transport: `(last, max)`, both in `take_used` calls,
    /// the same unit [`FLUSH_SPINS`] is expressed in.
    ///
    /// Read-only and never consulted by the flush path. Both values describe
    /// the most recent flush **call**, not the transport's history: `last` is
    /// `0` when that call did not reach the poll loop (unsupported feature, a
    /// chain still owned, a ring with no room, a malformed chain) and `0`
    /// before the first call. `max` is the largest wait any call has cost and
    /// only ever grows.
    ///
    /// Named distinctly from [`BlockTransport::flush_poll_counts`] so the
    /// inherent accessor and the trait method cannot shadow one another; the
    /// trait method forwards here and returns the same pair wrapped in
    /// `Some`.
    pub fn flush_polls(&self) -> (u32, u32) {
        (self.flush_polls_last, self.flush_polls_max)
    }

    /// Record the polls a flush just consumed. `max` is monotone: a cheap
    /// flush after an expensive one does not lower it, so the worst observed
    /// wait on a device stays visible for the life of the transport.
    fn record_flush_polls(&mut self, polls: u32) {
        self.flush_polls_last = polls;
        if polls > self.flush_polls_max {
            self.flush_polls_max = polls;
        }
    }

    /// Shrink the flush wait so a host test can reach the timeout path
    /// without spinning the production budget. Test-only: production code
    /// must not be able to weaken its own bounded wait.
    #[cfg(test)]
    pub fn set_flush_spins(&mut self, n: u32) {
        self.flush_spins = n;
    }

    fn submit_with_reservation(
        &mut self,
        req: &RawRequest,
        admit: &mut impl FnMut() -> Result<(), QueueError>,
    ) -> Result<(), TransportError> {
        // virtio-blk addresses sectors in fixed 512-byte units.
        let byte_off = u64::from(self.sector_size)
            .checked_mul(req.lba)
            .ok_or(TransportError::DeviceError)?;
        let hdr = BlkReqHeader {
            req_type: match req.op {
                Op::Read => REQ_TYPE_IN,
                Op::Write => REQ_TYPE_OUT,
            },
            reserved: 0,
            sector: byte_off / 512,
        };
        let data_len = req.buffer_len as u32;
        let data = match req.op {
            Op::Read => Desc::from_device(data_len),
            Op::Write => Desc::to_device(data_len),
        };
        let chain = [Desc::to_device(16), data, Desc::from_device(1)];
        // Guard even an inconsistent/under-capacity table before acquiring
        // descriptors. Duplicate cookies retain the old map's replacement
        // behavior; their heads remain independently owned.
        let cookie_slot = self
            .inflight
            .iter()
            .position(|&(cookie, _)| cookie == req.cookie);
        if (cookie_slot.is_none() && self.inflight.len() == self.inflight.capacity())
            || self.heads.len() == self.heads.capacity()
        {
            return Err(TransportError::DeviceError);
        }
        let head = self
            .queue
            .push_chain_with_reservation(&chain, admit)
            .map_err(|e| match e {
                QueueError::Full => TransportError::RingFull,
                _ => TransportError::DeviceError,
            })?;
        self.backend.write_header(head, hdr);
        // The model queue owns no descriptor memory, so a backend that does
        // gets the chain's indices plus the one descriptor it cannot derive:
        // the caller's DMA buffer.
        if let Some(parts) = self.queue.chain_parts(head) {
            let parts: [u16; 3] = match parts {
                [a, b, c] => [*a, *b, *c],
                _ => return Err(TransportError::DeviceError),
            };
            self.backend.program_chain(
                head,
                &parts,
                req.buffer.0,
                data_len,
                matches!(req.op, Op::Read),
            );
        }
        let writable = writable_bytes(req.op, data_len);
        if let Some(index) = cookie_slot {
            self.inflight[index].1 = head;
        } else {
            self.inflight.push((req.cookie, head));
        }
        self.heads.push((head, (req.cookie, writable)));
        self.backend.notify(head);
        Ok(())
    }

    /// Submit `VIRTIO_BLK_T_FLUSH` and **wait for the device to complete it**.
    ///
    /// `Ok(())` here means the used-ring entry for *this* flush arrived with a
    /// success status. It does not mean the request was accepted, and it does
    /// not mean the avail ring was rung.
    fn flush_with_reservation(
        &mut self,
        admit: &mut impl FnMut() -> Result<(), QueueError>,
    ) -> Result<(), SyncError> {
        // "This call waited on nothing" — the default for every exit below
        // that does not reach the poll loop. Set once here rather than at
        // each early return, so a path added later cannot forget it and leave
        // a previous flush's wait standing as if it belonged to this call.
        // The two exits from the loop overwrite it with the real count.
        self.record_flush_polls(0);
        if !self.flush_available() {
            // Nothing is submitted. The device never offered the feature, so
            // there is no request it would understand.
            return Err(SyncError::Unsupported);
        }
        if !self.heads.is_empty() {
            // Ordering precondition: this transport still owns chains, so a
            // flush issued now could be completed by the device before them
            // and would prove nothing about the writes it is meant to cover.
            return Err(SyncError::Busy);
        }

        let hdr = BlkReqHeader {
            req_type: REQ_TYPE_FLUSH,
            reserved: 0,
            // Ignored by the device for a flush; sent as zero rather than as
            // a stale LBA a reader might mistake for a real target.
            sector: 0,
        };
        // header (device-readable) + status (device-writable). No payload.
        let chain = [Desc::to_device(16), Desc::from_device(1)];
        // A timeout must be able to retain this head without allocating.
        if self.flush_quarantine.len() == self.flush_quarantine.capacity() {
            return Err(SyncError::DeviceError);
        }
        let head = self
            .queue
            .push_chain_with_reservation(&chain, admit)
            .map_err(|e| match e {
                // A full ring is *not* the caller's problem to drain here: the
                // session already established that it owns nothing, so the missing
                // capacity is chains this transport is still holding for a device
                // that never proved it released them. Report it as the distinct
                // condition it is -- a caller that cannot tell this from `Busy`
                // will retry something retrying cannot fix.
                QueueError::Full => SyncError::Exhausted,
                _ => SyncError::DeviceError,
            })?;
        self.backend.write_header(head, hdr);
        if let Some(parts) = self.queue.chain_parts(head) {
            let parts: [u16; FLUSH_CHAIN_DESCS] = match parts {
                [a, b] => [*a, *b],
                // The queue handed back a chain of the wrong shape. Fail
                // closed: the chain is published below only on this path, and
                // a chain with no status descriptor must never be notified,
                // or the device would write a status byte into whatever the
                // third descriptor happened to be.
                _ => return Err(SyncError::DeviceError),
            };
            self.backend.program_flush_chain(head, &parts);
        }
        self.backend.notify(head);

        // Polls this flush consumed. The loop is the *only* place the flush
        // path waits, so this is the whole of its wait cost -- and it is
        // recorded on every exit below, success and timeout alike, so the
        // number a reader sees is the wait that actually happened rather than
        // the budget that was available.
        let mut polls: u32 = 0;
        for _ in 0..self.flush_spins {
            polls += 1;
            match self.backend.take_used() {
                Some(used) if used.head == head => {
                    // The device is done with the chain; reclaim it.
                    let _ = self.queue.reclaim_chain(head);
                    self.record_flush_polls(polls);
                    return match used.status {
                        // A flush's only device-writable byte is its status.
                        STATUS_OK if used.len == 1 => Ok(()),
                        // The device understood the request and refused it.
                        STATUS_UNSUPPORTED => Err(SyncError::Unsupported),
                        _ => Err(SyncError::DeviceError),
                    };
                }
                Some(used) => {
                    // Either a flush we had already given up on completing
                    // late, or a stale pre-reset entry. Reclaim the former;
                    // the latter names a head we do not own and is dropped.
                    self.reap_quarantined_flush(used.head);
                }
                None => core::hint::spin_loop(),
            }
        }

        // Timed out. The device may still be reading the header and writing
        // the status byte, so the chain must NOT be reclaimed here. Park it:
        // `poll` reclaims it if the completion ever arrives.
        self.record_flush_polls(polls);
        self.flush_quarantine.push(head);
        Err(SyncError::Timeout)
    }
}

/// Bytes a request's descriptor chain makes device-writable.
///
/// virtio 1.x defines the used-ring length as the number of bytes written
/// into the device-writable portion of the buffer. This driver's chain is
/// always header (device-readable) + payload + 1-byte status: for a read the
/// writable portion is the payload plus that status byte; for a write it is
/// the status byte alone. `submit` records this per request so `poll` can
/// check a completion's reported length against it -- a success status is
/// not proof the payload arrived.
fn writable_bytes(op: Op, payload_len: u32) -> u64 {
    match op {
        Op::Read => u64::from(payload_len) + 1,
        Op::Write => 1,
    }
}

impl<B: VirtioBackend> BlockTransport for VirtioBlkTransport<B> {
    fn submit(&mut self, req: &RawRequest) -> Result<(), TransportError> {
        self.submit_with_reservation(req, &mut || Ok(()))
    }

    fn poll(&mut self) -> Option<(u64, DeviceStatus)> {
        // A device may keep publishing stale entries as we consume them.
        // Bound one call independently of that producer so the caller's own
        // timeout can advance; entries beyond this budget stay for the next poll.
        for _ in 0..self.queue.size() {
            let Some(used) = self.backend.take_used() else { break };
            // A flush the driver gave up on has now completed: the device
            // released the chain, so the descriptors come back, but there is
            // no cookie to report and the caller was already told the
            // outcome was unknown.
            if self.reap_quarantined_flush(used.head) {
                continue;
            }
            // Only a head we currently own may complete. Stale entries from
            // before a reset (or a buggy device) are dropped.
            if let Some(index) = self.heads.iter().position(|&(head, _)| head == used.head) {
                let (_, (cookie, writable)) = self.heads.swap_remove(index);
                if let Some(index) = self.inflight.iter().position(|&(c, _)| c == cookie) {
                    self.inflight.swap_remove(index);
                }
                // Reclaim must run in --release (`debug_assert` is compiled
                // out). NotOwned is a stale used entry: drop it, do not panic.
                if self.queue.reclaim_chain(used.head).is_err() {
                    continue;
                }
                // A success status is not proof the bytes arrived. A device
                // that reports Ok having written only its status byte would
                // otherwise hand the caller whatever the frame held before.
                let status = if used.status == STATUS_OK && u64::from(used.len) == writable {
                    DeviceStatus::Ok
                } else {
                    DeviceStatus::IoError
                };
                return Some((cookie, status));
            }
        }
        None
    }

    fn flush(&mut self) -> Result<(), SyncError> {
        self.flush_with_reservation(&mut || Ok(()))
    }

    fn reset(&mut self) -> Result<(), TransportError> {
        if self.backend.reset().is_err() {
            // The device never acknowledged, so it may still be writing into
            // every buffer we handed it. Forget the cookie<->head
            // correlations -- this is the transport's own half of the
            // quarantine, not just the session's: without it, a used-ring
            // entry the device posts after this point would still resolve
            // through `self.heads` and `poll` would hand a cookie back to
            // whoever calls it, exactly as if the reset had succeeded. The
            // session's own Failed-state guard is a second, independent
            // layer, not the only one.
            //
            // The virtqueue itself is deliberately left untouched:
            // `queue.reset_all()` would free those descriptor slots for
            // reuse, and the device may still be writing through them.
            self.inflight.clear();
            self.heads.clear();
            // `flush_quarantine` is deliberately left as it is, for the same
            // reason the virtqueue is: the device never acknowledged, so it
            // may still be reading those flush chains. Only an acknowledged
            // reset may free them.
            return Err(TransportError::DeviceError);
        }
        // The device dropped everything it held; the session fails the
        // outstanding requests and reclaims the buffers. Our job: forget
        // the cookie<->head correlations and return every chain.
        self.inflight.clear();
        self.heads.clear();
        self.queue.reset_all();
        // An acknowledged reset returns every chain, including a flush chain
        // that had timed out: the device no longer holds any of them.
        self.flush_quarantine.clear();
        // A new generation now owns the queue. What that buys, precisely:
        // `heads` and `inflight` were cleared above, so a used entry can never
        // resolve to a *pre-reset cookie*.
        //
        // What it does NOT buy, stated here because the earlier version of this
        // comment claimed the stronger thing and was wrong: a stale used entry
        // naming head `h` can still falsely complete a NEW chain that happens to
        // own `h`. `reset_all` above returned every descriptor to the pool, so
        // the same head indices are handed out again, and the used-ring entry
        // carries only {head, len, status} -- there is no generation tag to tell
        // the two apart. Verified: a stale entry produced `DeviceStatus::Ok` for
        // a write the device never performed (see
        // `docs/WORKBUDDY_DEVICE_REQUEST_LIFETIME_20260926.md` §7, and the
        // limitation-pinning test below).
        //
        // A conformant device cannot trigger this: virtio requires a reset to
        // clear the device's used ring, so there are no stale entries to post.
        // The guarantee here therefore rests on that device contract, not on
        // anything this transport enforces. Part of the defence lives one layer
        // down and is easy to miss from here: `MmioBackend::reset` zeroes the
        // used ring and rewinds its used index, which drains any entry that was
        // already posted at reset time. That is load-bearing for this comment,
        // and a backend that stopped doing it would silently reopen the hazard.
        self.generation = self.generation.wrapping_add(1);
        Ok(())
    }

    fn queue_depth(&self) -> usize {
        self.queue.size() as usize
    }

    /// This transport's wait is a bounded poll loop, so it always has a
    /// number worth reporting; the fakes inherit the `None` default.
    fn flush_poll_counts(&self) -> Option<(u32, u32)> {
        Some(self.flush_polls())
    }
}

#[cfg(test)]
mod tests {
    use super::super::features::VERSION_1;
    use super::*;
    use aios_storage_block::session::{
        BlockIoSession, Completion, DmaToken, ReqStatus, SessionState, SubmitError,
    };
    use alloc::rc::Rc;
    use alloc::vec;
    use alloc::vec::Vec;
    use core::cell::RefCell;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum BringUpWrite {
        FeatureSelect(u32),
        DriverFeatures(u64),
        FeaturesOk,
        Queue(u16, u16),
    }

    /// The fake device state, shared between the backend handle the
    /// transport owns and the test's "device side" controls.
    #[derive(Default)]
    struct FakeDev {
        device_features: u64,
        bring_up_writes: Vec<BringUpWrite>,
        driver_features: Option<u64>,
        queue_set: Option<(u16, u16)>,
        notified: Vec<u16>,
        headers: Vec<BlkReqHeader>,
        /// Descriptor indices of every flush chain the driver programmed.
        /// Recorded so a test can assert the chain shape (2 descriptors, no
        /// payload) rather than trusting the driver's own bookkeeping.
        flush_chains: Vec<Vec<u16>>,
        used: Vec<UsedElem>,
        capacity: u64,
        blk_size: u32,
        ro: bool,
        resets: usize,
        /// Injection: the device never acknowledges a reset.
        reset_never_acks: bool,
        /// Injection: the device clears FEATURES_OK.
        reject_features: bool,
        /// When set, every notified buffer is completed immediately with this
        /// `(status, len)`. Lets a single-threaded test drive a blocking call.
        auto_complete: Option<(u8, u32)>,
        /// Injection: `take_used` returns `None` for this many calls before
        /// the device's posted completions become visible. This is how a test
        /// places a completion on an *exact* poll of a bounded wait, so the
        /// timeout boundary can be tested by construction rather than by
        /// racing the loop against a clock.
        used_gate: usize,
    }

    struct Handle(Rc<RefCell<FakeDev>>);

    impl VirtioBackend for Handle {
        fn device_features(&self) -> u64 {
            let mut d = self.0.borrow_mut();
            // MmioBackend writes DEVICE_FEATURE_SELECT for each 32-bit half.
            d.bring_up_writes.push(BringUpWrite::FeatureSelect(0));
            d.bring_up_writes.push(BringUpWrite::FeatureSelect(1));
            d.device_features
        }
        fn set_driver_features(&mut self, f: u64) -> Result<(), BackendError> {
            let mut d = self.0.borrow_mut();
            // Record the combined feature payload and FEATURES_OK status
            // write even when the device rejects the negotiated set.
            d.bring_up_writes.push(BringUpWrite::DriverFeatures(f));
            d.bring_up_writes.push(BringUpWrite::FeaturesOk);
            if d.reject_features {
                return Err(BackendError::FeaturesRejected);
            }
            d.driver_features = Some(f);
            Ok(())
        }
        fn set_queue(&mut self, idx: u16, size: u16) -> Result<(), BackendError> {
            let mut d = self.0.borrow_mut();
            d.bring_up_writes.push(BringUpWrite::Queue(idx, size));
            d.queue_set = Some((idx, size));
            Ok(())
        }
        fn capacity_sectors(&self) -> u64 {
            self.0.borrow().capacity
        }
        fn blk_size(&self) -> u32 {
            self.0.borrow().blk_size
        }
        fn read_only(&self) -> bool {
            self.0.borrow().ro
        }
        fn notify(&mut self, head: u16) {
            let mut d = self.0.borrow_mut();
            d.notified.push(head);
            // A real device completes asynchronously; the fake can be armed
            // to answer a notification at once, which is the only way to test
            // a *blocking* call such as `flush` from a single thread.
            if let Some((status, len)) = d.auto_complete {
                d.used.push(UsedElem { head, len, status });
            }
        }
        fn write_header(&mut self, _head: u16, hdr: BlkReqHeader) {
            self.0.borrow_mut().headers.push(hdr);
        }
        fn program_flush_chain(&mut self, _head: u16, parts: &[u16]) {
            self.0.borrow_mut().flush_chains.push(parts.to_vec());
        }
        fn take_used(&mut self) -> Option<UsedElem> {
            let mut d = self.0.borrow_mut();
            // The gate models a device that is slow to *publish* a completion
            // it has already produced. It delays visibility; it never changes
            // what the device eventually reports.
            if d.used_gate > 0 {
                d.used_gate -= 1;
                return None;
            }
            if d.used.is_empty() {
                None
            } else {
                Some(d.used.remove(0))
            }
        }
        fn reset(&mut self) -> Result<(), BackendError> {
            if self.0.borrow().reset_never_acks {
                // The device never acknowledged. Nothing is reclaimed: the
                // count still rises so a test can see the attempt.
                self.0.borrow_mut().resets += 1;
                return Err(BackendError::ResetTimeout);
            }
            let mut d = self.0.borrow_mut();
            d.resets += 1;
            d.notified.clear();
            d.used.clear();
            Ok(())
        }
    }

    /// Device-side controls the test keeps while the transport (inside the
    /// session) owns the backend handle.
    struct DevCtl(Rc<RefCell<FakeDev>>);

    impl DevCtl {
        /// The device processes its oldest notified buffer and posts a used
        /// entry with `status`.
        fn complete_oldest(&self, status: u8, len: u32) {
            let mut d = self.0.borrow_mut();
            let head = d.notified.remove(0);
            d.used.push(UsedElem { head, len, status });
        }
        fn outstanding_device_buffers(&self) -> usize {
            self.0.borrow().notified.len()
        }
        fn reset_calls(&self) -> usize {
            self.0.borrow().resets
        }
        fn queue_programmed(&self) -> Option<(u16, u16)> {
            self.0.borrow().queue_set
        }
        fn driver_features(&self) -> Option<u64> {
            self.0.borrow().driver_features
        }
        fn bring_up_writes(&self) -> Vec<BringUpWrite> {
            self.0.borrow().bring_up_writes.clone()
        }
        /// The device stops acknowledging resets from now on.
        fn wedge_reset(&self) {
            self.0.borrow_mut().reset_never_acks = true;
        }
        /// The device resumes acknowledging resets.
        fn unwedge_reset(&self) {
            self.0.borrow_mut().reset_never_acks = false;
        }
        /// The device will clear FEATURES_OK on the next negotiation.
        fn reject_features(&self) {
            self.0.borrow_mut().reject_features = true;
        }
        /// Plant a used entry the driver never submitted (post-reset stale
        /// completion, or a buggy device).
        fn inject_stale_used(&self, head: u16) {
            self.0.borrow_mut().used.push(UsedElem {
                head,
                len: 1,
                status: STATUS_OK,
            });
        }
        /// The device answers each notification at once with `(status, len)`.
        fn auto_complete(&self, status: u8, len: u32) {
            self.0.borrow_mut().auto_complete = Some((status, len));
        }
        /// The device stops answering notifications at once, so a blocking
        /// call reaches its own wait budget instead of the first poll. The
        /// mirror of [`Self::auto_complete`], and the only way to drive a
        /// *measured* timeout from a single thread.
        fn stop_auto_complete(&self) {
            self.0.borrow_mut().auto_complete = None;
        }
        /// Hide any posted completion for the next `n` calls to `take_used`,
        /// so it becomes visible on call `n + 1`. Used to place a completion
        /// on an exact poll of a bounded wait.
        fn delay_used(&self, n: usize) {
            self.0.borrow_mut().used_gate = n;
        }
        /// Flush chains the driver programmed, in order.
        fn flush_chains(&self) -> Vec<Vec<u16>> {
            self.0.borrow().flush_chains.clone()
        }
        /// Request headers the driver wrote, in order.
        fn headers(&self) -> Vec<BlkReqHeader> {
            self.0.borrow().headers.clone()
        }
    }

    fn dev(features: u64, capacity: u64, blk_size: u32, ro: bool) -> (Handle, DevCtl) {
        let shared = Rc::new(RefCell::new(FakeDev {
            device_features: features,
            capacity,
            blk_size,
            ro,
            ..Default::default()
        }));
        (Handle(shared.clone()), DevCtl(shared))
    }

    fn modern(caps: u64) -> u64 {
        VERSION_1 | caps
    }

    fn bring_up_session(
        features: u64,
        capacity: u64,
        blk_size: u32,
        ro: bool,
        queue_size: u16,
    ) -> (BlockIoSession<VirtioBlkTransport<Handle>>, DevCtl) {
        let (handle, ctl) = dev(features, capacity, blk_size, ro);
        let (sector_size, sector_count, max_sectors, alignment, read_only, transport) = {
            let t = VirtioBlkTransport::bring_up(handle, queue_size).unwrap();
            (
                t.sector_size(),
                t.sector_count(),
                u64::from(t.max_request_sectors()),
                t.buffer_alignment(),
                t.read_only(),
                t,
            )
        };
        let session = BlockIoSession::new(
            transport,
            sector_size,
            sector_count,
            max_sectors,
            alignment,
            read_only,
        );
        (session, ctl)
    }

    fn drain(s: &mut BlockIoSession<VirtioBlkTransport<Handle>>) -> Vec<Completion> {
        core::iter::from_fn(|| s.poll(None)).collect()
    }

    const SS: usize = 512;

    // ── bring-up / negotiation ─────────────────────────────────────────────

    #[test]
    fn bring_up_negotiates_and_programs_queue() {
        let (handle, ctl) = dev(modern(0), 1024, 512, false);
        let t = VirtioBlkTransport::bring_up(handle, 16).unwrap();
        assert_eq!(t.negotiated_features(), VERSION_1);
        assert_eq!(t.sector_size(), 512);
        assert_eq!(t.sector_count(), 1024);
        assert_eq!(t.buffer_alignment(), 512);
        assert!(!t.read_only());
        assert_eq!(t.queue_depth(), 16);
        // The backend saw the negotiation and queue programming.
        assert_eq!(ctl.driver_features(), Some(VERSION_1));
        assert_eq!(ctl.queue_programmed(), Some((0, 16)));
    }

    #[test]
    fn missing_version_1_refuses_bring_up() {
        let (handle, _ctl) = dev(0, 1024, 512, false); // no VERSION_1
        assert!(matches!(
            VirtioBlkTransport::bring_up(handle, 16),
            Err(BringUpError::Features(
                features::FeatureError::MissingRequired(VERSION_1)
            ))
        ));
    }

    #[test]
    fn bad_blk_size_refuses_bring_up() {
        for bad in [0u32, 100, 256, 1536] {
            let (handle, _ctl) = dev(modern(features::BLK_F_BLK_SIZE), 64, bad, false);
            assert!(
                matches!(
                    VirtioBlkTransport::bring_up(handle, 8),
                    Err(BringUpError::BadConfig)
                ),
                "blk_size {bad} must be refused"
            );
        }
    }

    #[test]
    fn read_only_negotiates_and_session_rejects_writes() {
        let (mut s, ctl) = bring_up_session(modern(features::BLK_F_RO), 64, 512, true, 8);
        assert!(s.read_only());
        assert_eq!(
            s.submit_write(0, 1, DmaToken(0x1000), SS, None),
            Err(SubmitError::ReadOnly)
        );
        assert_eq!(ctl.outstanding_device_buffers(), 0);
        // Reads still work end-to-end.
        let id = s.submit_read(0, 1, DmaToken(0x1000), SS, None).unwrap();
        ctl.complete_oldest(STATUS_OK, SS as u32 + 1);
        let c = s.poll(None).unwrap();
        assert_eq!(c.id, id);
        assert_eq!(c.status, ReqStatus::Ok);
    }

    // ── request path end-to-end ────────────────────────────────────────────

    #[test]
    fn read_end_to_end_reports_ok_and_reclaims() {
        let (mut s, ctl) = bring_up_session(modern(0), 1024, 512, false, 8);
        let id = s
            .submit_read(10, 2, DmaToken(0x2000), 2 * SS, None)
            .unwrap();
        // One 3-desc chain is outstanding on the device.
        assert_eq!(ctl.outstanding_device_buffers(), 1);
        assert_eq!(s.owned_tokens(), &[DmaToken(0x2000)]);

        ctl.complete_oldest(STATUS_OK, 2 * SS as u32 + 1);
        let c = s.poll(None).unwrap();
        assert_eq!(c.id, id);
        assert_eq!(c.status, ReqStatus::Ok);
        assert_eq!(c.sectors, 2);
        assert_eq!(c.buffer, DmaToken(0x2000));
        assert!(s.owned_tokens().is_empty());
        assert!(s.poll(None).is_none());
    }

    #[test]
    fn header_translates_lba_to_virtio_512_sectors() {
        // blk_size 4096: session LBA 1 == byte 4096 == virtio sector 8.
        let (mut s, ctl) = bring_up_session(modern(features::BLK_F_BLK_SIZE), 64, 4096, false, 8);
        assert_eq!(s.sector_size(), 4096);
        // Misaligned token refused by the session before any device traffic.
        assert_eq!(
            s.submit_read(1, 1, DmaToken(0x2100), 4096, None),
            Err(SubmitError::InvalidArg)
        );
        s.submit_read(1, 1, DmaToken(0x2000), 4096, None).unwrap();
        s.submit_write(3, 2, DmaToken(0x3000), 2 * 4096, None)
            .unwrap();
        let hdrs = ctl.0.borrow().headers.clone();
        assert_eq!(hdrs.len(), 2);
        assert_eq!(hdrs[0].req_type, REQ_TYPE_IN);
        assert_eq!(hdrs[0].sector, 8);
        assert_eq!(hdrs[1].req_type, REQ_TYPE_OUT);
        assert_eq!(hdrs[1].sector, 24); // 3 * 4096 / 512
    }

    #[test]
    fn ioerr_status_maps_to_device_error() {
        let (mut s, ctl) = bring_up_session(modern(0), 64, 512, false, 8);
        let id = s.submit_read(0, 1, DmaToken(0x1000), SS, None).unwrap();
        ctl.complete_oldest(STATUS_IOERR, 1);
        let c = s.poll(None).unwrap();
        assert_eq!(c.id, id);
        assert_eq!(c.status, ReqStatus::DeviceError);
        assert_eq!(c.sectors, 0);
        // The buffer still came home.
        assert!(s.owned_tokens().is_empty());
    }

    #[test]
    fn full_ring_parks_the_third_request() {
        // Queue of 2 chains (each request is a 3-descriptor chain).
        let (mut s, ctl) = bring_up_session(modern(0), 1024, 512, false, 8);
        s.submit_read(0, 1, DmaToken(0x1000), SS, None).unwrap();
        s.submit_read(1, 1, DmaToken(0x2000), SS, None).unwrap();
        s.submit_read(2, 1, DmaToken(0x3000), SS, None).unwrap(); // parked
        assert_eq!(ctl.outstanding_device_buffers(), 2);
        assert_eq!(s.outstanding(), 3);

        ctl.complete_oldest(STATUS_OK, SS as u32 + 1);
        let c = s.poll(None).unwrap();
        assert_eq!(c.buffer, DmaToken(0x1000));
        // The chain is only freed when its used entry is reaped: one slot
        // free, not enough for the parked request yet.
        assert_eq!(ctl.outstanding_device_buffers(), 1);
        // The next poll flushes the parked request.
        assert!(s.poll(None).is_none());
        assert_eq!(ctl.outstanding_device_buffers(), 2);
        ctl.complete_oldest(STATUS_OK, SS as u32 + 1);
        ctl.complete_oldest(STATUS_OK, SS as u32 + 1);
        let cs = drain(&mut s);
        assert_eq!(cs.len(), 2);
        assert!(s.owned_tokens().is_empty());
        assert_eq!(s.outstanding(), 0);
    }

    // ── reset / stale completions ──────────────────────────────────────────

    #[test]
    fn reset_fails_all_requests_and_returns_chains() {
        let (mut s, ctl) = bring_up_session(modern(0), 1024, 512, false, 8);
        s.submit_read(0, 1, DmaToken(0x1000), SS, None).unwrap();
        s.submit_read(1, 1, DmaToken(0x2000), SS, None).unwrap();
        s.reset().unwrap();
        assert_eq!(ctl.reset_calls(), 1);
        let cs = drain(&mut s);
        assert_eq!(cs.len(), 2);
        assert!(cs.iter().all(|c| c.status == ReqStatus::Reset));
        let mut bufs: Vec<u64> = cs.iter().map(|c| c.buffer.0).collect();
        bufs.sort_unstable();
        assert_eq!(bufs, vec![0x1000, 0x2000]);
        assert!(s.owned_tokens().is_empty());
        assert_eq!(s.state(), SessionState::Ready);
        // The transport is empty and accepts new work immediately.
        s.submit_read(0, 1, DmaToken(0x1000), SS, None).unwrap();
    }

    #[test]
    fn stale_used_entry_after_reset_is_dropped() {
        let (mut s, ctl) = bring_up_session(modern(0), 1024, 512, false, 8);
        s.submit_read(0, 1, DmaToken(0x1000), SS, None).unwrap();
        s.reset().unwrap();
        // Drain the reset completions first.
        drain(&mut s);

        // A contract-violating device still holds a pre-reset used entry.
        ctl.inject_stale_used(0);
        assert!(s.poll(None).is_none());

        // New work with the same (reused) head completes normally.
        let id = s.submit_read(5, 1, DmaToken(0x1000), SS, None).unwrap();
        ctl.complete_oldest(STATUS_OK, SS as u32 + 1);
        let c = s.poll(None).unwrap();
        assert_eq!(c.id, id);
        assert_eq!(c.status, ReqStatus::Ok);
    }

    #[test]
    fn device_posting_unknown_head_is_ignored() {
        let (mut s, ctl) = bring_up_session(modern(0), 1024, 512, false, 8);
        let id = s.submit_read(0, 1, DmaToken(0x1000), SS, None).unwrap();
        // The "device" completes a head that belongs to nobody.
        ctl.inject_stale_used(7);
        assert!(s.poll(None).is_none());
        // The real completion still surfaces afterwards.
        ctl.complete_oldest(STATUS_OK, SS as u32 + 1);
        let c = s.poll(None).unwrap();
        assert_eq!(c.id, id);
    }

    #[test]
    fn many_requests_exhaust_and_recover_descriptors() {
        // 16 descriptors hold 5 chains: push 5, the 6th parks, complete
        // all, pool recovers.
        let (mut s, ctl) = bring_up_session(modern(0), 1024, 512, false, 16);
        let mut ids = Vec::new();
        for i in 0..5u64 {
            ids.push(
                s.submit_read(i, 1, DmaToken(0x1000 + i * 0x200), SS, None)
                    .unwrap(),
            );
        }
        let parked_id = s.submit_read(9, 1, DmaToken(0x9000), SS, None).unwrap();
        assert_eq!(ctl.outstanding_device_buffers(), 5);

        // The first poll flushes nothing (ring still full) but reaps #1.
        for _ in 0..5 {
            ctl.complete_oldest(STATUS_OK, SS as u32 + 1);
            s.poll(None).unwrap();
        }
        // Room was freed by the reaps: the parked request was flushed by a
        // poll in between.
        assert_eq!(ctl.outstanding_device_buffers(), 1);
        ctl.complete_oldest(STATUS_OK, SS as u32 + 1);
        let c6 = s.poll(None).unwrap();
        assert_eq!(c6.id, parked_id);
        assert_eq!(c6.buffer, DmaToken(0x9000));
        assert!(s.owned_tokens().is_empty());
        assert_eq!(s.outstanding(), 0);
        assert!(s.poll(None).is_none());
    }

    // ── Goal C4: failure propagation and DMA quarantine ────────────────────

    #[test]
    fn a_device_that_never_acknowledges_reset_keeps_its_buffers() {
        let (mut s, ctl) = bring_up_session(modern(0), 64, 512, false, 8);
        let id = s.submit_read(0, 1, DmaToken(0x1000), SS, None).unwrap();
        assert_eq!(s.outstanding(), 1);

        ctl.wedge_reset();
        // The transport must report the failure rather than clearing its
        // bookkeeping and claiming success.
        assert_eq!(s.reset(), Err(TransportError::DeviceError));

        // The device may still be writing that buffer, so it stays in the
        // ledger and the session refuses new work.
        assert_eq!(s.state(), SessionState::Failed);
        assert_eq!(s.owned_tokens(), &[DmaToken(0x1000)]);
        assert_eq!(s.outstanding(), 1);
        assert_eq!(
            s.submit_read(0, 1, DmaToken(0x2000), SS, None),
            Err(SubmitError::NotReady)
        );
        let _ = id;
    }

    #[test]
    fn a_late_completion_after_a_failed_reset_releases_nothing() {
        let (mut s, ctl) = bring_up_session(modern(0), 64, 512, false, 8);
        let _ = s.submit_read(0, 1, DmaToken(0x1000), SS, None).unwrap();
        ctl.wedge_reset();
        assert_eq!(s.reset(), Err(TransportError::DeviceError));

        // The device finally answers, long after the driver gave up on it.
        // A Failed session must not surface it, and the buffer must stay
        // device-owned -- it is what the property in this test's name
        // actually claims, not merely that `state` is unchanged (which was
        // already true on the line above and asserting it again proves
        // nothing about this completion).
        ctl.complete_oldest(STATUS_OK, SS as u32 + 1);
        assert!(
            s.poll(None).is_none(),
            "a Failed session must not surface a device completion"
        );
        assert_eq!(s.state(), SessionState::Failed);
        assert_eq!(
            s.owned_tokens(),
            &[DmaToken(0x1000)],
            "the buffer must stay device-owned while the reset is unacknowledged"
        );
        assert_eq!(s.outstanding(), 1);
    }

    #[test]
    fn a_wedged_transport_does_not_report_a_stale_completion_to_its_caller() {
        // The session-level guard above makes the late completion
        // unreachable by construction (poll returns before touching the
        // transport while Failed). This test exercises the layer where that
        // used-ring entry is actually visible: the transport itself.
        let (handle, ctl) = dev(modern(0), 64, 512, false);
        let mut t = VirtioBlkTransport::bring_up(handle, 8).unwrap();
        let req = RawRequest {
            cookie: 1,
            op: Op::Read,
            lba: 0,
            sectors: 1,
            buffer: DmaToken(0x1000),
            buffer_len: SS,
        };
        t.submit(&req).unwrap();
        ctl.wedge_reset();
        assert_eq!(t.reset(), Err(TransportError::DeviceError));

        // The device answers post-facto. A transport that has just failed to
        // reset must not hand this cookie back as if the reset had worked.
        ctl.complete_oldest(STATUS_OK, SS as u32 + 1);
        assert!(
            <VirtioBlkTransport<Handle> as BlockTransport>::poll(&mut t).is_none(),
            "a transport whose reset failed must not report a pre-failure completion"
        );
    }

    #[test]
    fn a_recovered_reset_releases_the_quarantined_buffer_exactly_once() {
        // Guards against the double-release a stale used entry could cause:
        // reset fails and quarantines a buffer, the device later
        // acknowledges a second reset, and the buffer must come back through
        // exactly one Reset completion -- not the quarantine path and a
        // stale used-ring reap both releasing it.
        let (mut s, ctl) = bring_up_session(modern(0), 64, 512, false, 8);
        let _ = s.submit_read(0, 1, DmaToken(0x1000), SS, None).unwrap();
        ctl.wedge_reset();
        assert_eq!(s.reset(), Err(TransportError::DeviceError));
        assert_eq!(s.owned_tokens(), &[DmaToken(0x1000)]);

        // A completion the device never should have posted for this cookie.
        ctl.complete_oldest(STATUS_OK, SS as u32 + 1);

        ctl.unwedge_reset();
        assert_eq!(s.reset(), Ok(()));
        assert!(
            s.owned_tokens().is_empty(),
            "released exactly once, by reset"
        );

        let mut seen = Vec::new();
        while let Some(c) = s.poll(None) {
            seen.push(c);
        }
        assert_eq!(seen.len(), 1, "the buffer must not be reported twice");
        assert_eq!(seen[0].status, ReqStatus::Reset);
        assert_eq!(seen[0].buffer, DmaToken(0x1000));
    }

    #[test]
    fn repeated_recovery_attempts_keep_failing_closed() {
        let (mut s, ctl) = bring_up_session(modern(0), 64, 512, false, 8);
        let _ = s.submit_read(0, 1, DmaToken(0x1000), SS, None).unwrap();
        ctl.wedge_reset();
        for _ in 0..3 {
            assert_eq!(s.reset(), Err(TransportError::DeviceError));
            assert_eq!(s.state(), SessionState::Failed);
            assert_eq!(s.owned_tokens(), &[DmaToken(0x1000)]);
        }
        assert_eq!(ctl.reset_calls(), 3, "every attempt reached the device");
    }

    #[test]
    fn an_acknowledged_reset_reclaims_each_buffer_exactly_once() {
        let (mut s, ctl) = bring_up_session(modern(0), 64, 512, false, 8);
        let _ = s.submit_read(0, 1, DmaToken(0x1000), SS, None).unwrap();
        let _ = s.submit_read(1, 1, DmaToken(0x2000), SS, None).unwrap();
        assert_eq!(s.outstanding(), 2);

        assert_eq!(s.reset(), Ok(()));
        assert!(s.owned_tokens().is_empty(), "ledger drained exactly once");

        let mut returned = Vec::new();
        while let Some(c) = s.poll(None) {
            assert_eq!(c.status, ReqStatus::Reset);
            returned.push(c.buffer);
        }
        returned.sort();
        assert_eq!(returned, vec![DmaToken(0x1000), DmaToken(0x2000)]);
        assert_eq!(ctl.reset_calls(), 1);
    }

    #[test]
    fn a_device_that_refuses_the_feature_set_fails_bring_up() {
        let (handle, ctl) = dev(modern(0), 64, 512, false);
        ctl.reject_features();
        assert_eq!(
            VirtioBlkTransport::bring_up(handle, 8).err(),
            Some(BringUpError::Backend(BackendError::FeaturesRejected)),
            "a refused feature set must stop bring-up, not proceed to DRIVER_OK"
        );
    }

    // ── Goal C4: a success status is not proof the payload arrived ─────────

    #[test]
    fn a_status_only_read_completion_is_an_io_error() {
        let (mut s, ctl) = bring_up_session(modern(0), 64, 512, false, 8);
        let id = s.submit_read(0, 1, DmaToken(0x1000), SS, None).unwrap();
        // Device reports success having written only its status byte.
        ctl.complete_oldest(STATUS_OK, 1);
        let c = s.poll(None).unwrap();
        assert_eq!(c.id, id);
        assert_eq!(
            c.status,
            ReqStatus::DeviceError,
            "a short completion must not be reported as Ok"
        );
        // The buffer still comes back exactly once.
        assert!(s.owned_tokens().is_empty());
    }

    #[test]
    fn a_short_read_completion_is_an_io_error() {
        let (mut s, ctl) = bring_up_session(modern(0), 64, 512, false, 8);
        let _ = s.submit_read(0, 1, DmaToken(0x1000), SS, None).unwrap();
        ctl.complete_oldest(STATUS_OK, (SS as u32).div_ceil(2));
        assert_eq!(s.poll(None).unwrap().status, ReqStatus::DeviceError);
    }

    #[test]
    fn an_overlong_read_completion_is_an_io_error() {
        let (mut s, ctl) = bring_up_session(modern(0), 64, 512, false, 8);
        let _ = s.submit_read(0, 1, DmaToken(0x1000), SS, None).unwrap();
        ctl.complete_oldest(STATUS_OK, 4096);
        assert_eq!(s.poll(None).unwrap().status, ReqStatus::DeviceError);
    }

    #[test]
    fn a_full_read_completion_is_still_ok() {
        // The positive control: the exact length the contract expects.
        let (mut s, ctl) = bring_up_session(modern(0), 64, 512, false, 8);
        let _ = s.submit_read(0, 1, DmaToken(0x1000), SS, None).unwrap();
        ctl.complete_oldest(STATUS_OK, SS as u32 + 1);
        assert_eq!(s.poll(None).unwrap().status, ReqStatus::Ok);
    }

    #[test]
    fn a_write_completion_reports_only_its_status_byte() {
        let (mut s, ctl) = bring_up_session(modern(0), 64, 512, false, 8);
        let _ = s.submit_write(0, 1, DmaToken(0x1000), SS, None).unwrap();
        ctl.complete_oldest(STATUS_OK, 1);
        assert_eq!(s.poll(None).unwrap().status, ReqStatus::Ok);
    }

    // ── descriptor exhaustion / reset-generation evidence ───────────────────

    /// A one-sector read request.
    fn raw_req(cookie: u64, lba: u64) -> RawRequest {
        RawRequest {
            op: Op::Read,
            lba,
            sectors: 1,
            buffer: DmaToken(0x1000 + cookie * 0x100),
            buffer_len: SS,
            cookie,
        }
    }

    #[test]
    fn descriptor_exhaustion_refuses_new_work_cleanly_then_recovers() {
        // 16 descriptors hold exactly 5 three-descriptor chains (15 used,
        // one spare). The 6th chain needs 18 and must be refused with
        // RingFull -- an error, not acceptance-into-a-wedge, and never a
        // half-reserved chain.
        let (handle, ctl) = dev(modern(0), 1024, 512, false);
        let mut t = VirtioBlkTransport::bring_up(handle, 16).unwrap();
        for c in 1..=5u64 {
            t.submit(&raw_req(c, c)).unwrap();
        }
        assert_eq!(t.queue.num_free(), 1);
        assert_eq!(t.chains_outstanding(), 5);
        assert_eq!(t.inflight.len(), 5);
        assert_eq!(t.heads.len(), 5);
        assert_eq!(ctl.outstanding_device_buffers(), 5);

        // The 6th request is refused cleanly: identical counts before/after,
        // and no new device traffic (no notify) for the refused request.
        assert_eq!(t.submit(&raw_req(6, 6)), Err(TransportError::RingFull));
        assert_eq!(t.queue.num_free(), 1);
        assert_eq!(t.chains_outstanding(), 5);
        assert_eq!(ctl.outstanding_device_buffers(), 5);

        // Complete + reap all five. Every descriptor and every correlation
        // returns to its starting value...
        for c in 1..=5u64 {
            ctl.complete_oldest(STATUS_OK, SS as u32 + 1);
            let (cookie, status) =
                <VirtioBlkTransport<Handle> as BlockTransport>::poll(&mut t).unwrap();
            assert_eq!(status, DeviceStatus::Ok);
            assert_eq!(cookie, c);
        }
        assert_eq!(t.queue.num_free(), 16);
        assert_eq!(t.chains_outstanding(), 0);
        assert!(t.inflight.is_empty());
        assert!(t.heads.is_empty());
        assert!(
            <VirtioBlkTransport<Handle> as BlockTransport>::poll(&mut t).is_none(),
            "nothing is outstanding after a full reap"
        );

        // ...so the queue accepts new work again.
        assert_eq!(t.submit(&raw_req(9, 9)), Ok(()));
    }

    #[test]
    fn reset_reclaims_every_descriptor_and_advances_the_generation() {
        let (handle, ctl) = dev(modern(0), 1024, 512, false);
        let mut t = VirtioBlkTransport::bring_up(handle, 16).unwrap();
        assert_eq!(t.reset_generation(), 0);
        for c in 1..=3u64 {
            t.submit(&raw_req(c, c)).unwrap();
        }
        assert_eq!(t.queue.num_free(), 7); // 16 - 3*3
        assert_eq!(t.chains_outstanding(), 3);

        // A successful reset must reclaim every descriptor and buffer, then
        // hand the queue to a fresh generation.
        assert_eq!(t.reset(), Ok(()));
        assert_eq!(ctl.reset_calls(), 1);
        assert_eq!(t.reset_generation(), 1);
        assert_eq!(t.queue.num_free(), 16);
        assert_eq!(t.chains_outstanding(), 0);
        assert!(t.inflight.is_empty());
        assert!(t.heads.is_empty());

        // The regenerated queue takes a full batch again (5 chains), and the
        // 6th is refused exactly as before -- the pool really is whole.
        for c in 10..=14u64 {
            t.submit(&raw_req(c, c)).unwrap();
        }
        assert_eq!(t.queue.num_free(), 1);
        assert_eq!(t.chains_outstanding(), 5);
        assert_eq!(t.submit(&raw_req(99, 99)), Err(TransportError::RingFull));
    }

    #[test]
    fn a_failed_reset_does_not_advance_the_generation() {
        let (handle, ctl) = dev(modern(0), 64, 512, false);
        let mut t = VirtioBlkTransport::bring_up(handle, 16).unwrap();
        t.submit(&raw_req(1, 1)).unwrap();
        assert_eq!(t.queue.num_free(), 13);

        // The device never acknowledges: no generation bump, and -- because
        // the device may still be writing through them -- the descriptors
        // stay out of the free pool. Only the cookie<->head correlations are
        // dropped (the transport's half of the quarantine).
        ctl.wedge_reset();
        assert_eq!(t.reset(), Err(TransportError::DeviceError));
        assert_eq!(t.reset_generation(), 0);
        assert_eq!(t.queue.num_free(), 13);
        assert!(t.inflight.is_empty());
        assert!(t.heads.is_empty());
    }

    #[test]
    fn stale_completions_from_an_old_generation_never_deliver_an_old_cookie() {
        let (handle, ctl) = dev(modern(0), 1024, 512, false);
        let mut t = VirtioBlkTransport::bring_up(handle, 16).unwrap();
        for c in [100u64, 200, 300] {
            t.submit(&raw_req(c, c)).unwrap();
        }
        // The device knows exactly which heads belong to generation 0, and
        // its used entries -- if it ever posts them -- are "for" pre-reset
        // requests.
        let stale: Vec<u16> = ctl.0.borrow().notified.clone();
        let old = [100u64, 200, 300];
        assert_eq!(stale.len(), 3);
        assert_eq!(t.reset_generation(), 0);

        assert_eq!(t.reset(), Ok(()));
        assert_eq!(t.reset_generation(), 1);
        // The reset rebuilt the correlation tables: generation 0's cookies
        // are unreachable by construction.
        assert!(t.inflight.is_empty());
        assert!(t.heads.is_empty());

        // A contract-violating device still holds generation-0 used entries
        // and posts them now, while a generation-1 request B is in flight on
        // a head the *new* generation owns. The device has not completed B.
        for h in &stale {
            ctl.inject_stale_used(*h);
        }
        let b = raw_req(999, 9);
        t.submit(&b).unwrap();

        // Drain every stale entry: each must be dropped unless it names a
        // chain this generation currently owns, and no poll result may ever
        // be a pre-reset cookie (those were wiped from the tables above).
        let mut got = Vec::new();
        for _ in 0..4 {
            if let Some((c, _st)) = <VirtioBlkTransport<Handle> as BlockTransport>::poll(&mut t) {
                got.push(c);
            }
        }
        assert!(
            got.iter().all(|c| !old.contains(c)),
            "a completion from an old generation surfaced a pre-reset cookie: {got:?}"
        );
        // B's own completion is still pending: a stale batch must not
        // fabricate one.
        assert!(got.is_empty());

        // Now the device really completes B: its own chain resolves to B's
        // cookie, exactly once, independently of the stale batch above.
        ctl.complete_oldest(STATUS_OK, SS as u32 + 1);
        let (cookie, status) =
            <VirtioBlkTransport<Handle> as BlockTransport>::poll(&mut t).unwrap();
        assert_eq!(cookie, 999);
        assert_eq!(status, DeviceStatus::Ok);
        assert!(t.inflight.is_empty());
        assert!(t.heads.is_empty());
        assert!(
            <VirtioBlkTransport<Handle> as BlockTransport>::poll(&mut t).is_none(),
            "B completed exactly once"
        );
    }

    /// **A limitation, pinned — not a desired behaviour.**
    ///
    /// The test above shows a stale used entry cannot surface a pre-reset
    /// *cookie*. It does not show what happens when the stale entry names a
    /// head index that a *new* chain has since been given, and the answer is
    /// that the driver completes the wrong request. The used ring carries only
    /// `{head, len, status}`, so there is nothing to distinguish the two, and
    /// an acknowledged reset returns every descriptor to the pool.
    ///
    /// This is written down as a test for one reason: the tree models this
    /// device (`inject_stale_used`) and previously had no case that exercised
    /// head reuse, so the invariant read as proven when it was not. A test that
    /// pins the real behaviour forces whoever adds the mitigation to change it
    /// deliberately rather than assume it was never needed.
    ///
    /// It is **not** reachable on a conformant device: virtio requires a reset
    /// to clear the device's used ring. See
    /// `docs/WORKBUDDY_DEVICE_REQUEST_LIFETIME_20260926.md` §7.
    ///
    /// When the mitigation lands (drain the used ring after an acknowledged
    /// reset, before any descriptor is reissued), this test is expected to
    /// fail — and that failure is the point.
    #[test]
    fn a_stale_entry_can_falsely_complete_a_chain_that_reused_its_head() {
        let (handle, ctl) = dev(modern(0), 1024, 512, false);
        let mut t = VirtioBlkTransport::bring_up(handle, 8).unwrap();

        // Generation 0: one chain, and the head the device was told about.
        t.submit(&raw_req(1, 1)).unwrap();
        let gen0_head = ctl.0.borrow().notified[0];

        // The device honours the reset -- so this is not the aliasing hazard
        // being reached through a device that ignores resets; the hazard needs
        // only that the *same head index* comes round again.
        assert_eq!(t.reset(), Ok(()));

        // Generation 1: submit/reap until a chain lands on gen0's head. The
        // free-list order makes this the second push (heads go 0, then 2).
        //
        // Writes throughout, because a write is the severe case: its only
        // device-writable byte is the status, so `len == 1` is exactly what a
        // real completion reports and the stale entry is indistinguishable
        // from a genuine one.
        let mut reused_cookie = None;
        for k in 0..6u64 {
            let cookie = 100 + k;
            let w = RawRequest {
                op: Op::Write,
                lba: 1,
                sectors: 1,
                buffer: DmaToken(0x9000 + k),
                buffer_len: SS,
                cookie,
            };
            t.submit(&w).unwrap();
            let head = *ctl.0.borrow().notified.last().unwrap();
            if head == gen0_head {
                reused_cookie = Some(cookie);
                break;
            }
            ctl.complete_oldest(STATUS_OK, 1);
            let _ = <VirtioBlkTransport<Handle> as BlockTransport>::poll(&mut t);
        }
        let reused_cookie = reused_cookie.expect("the head index was never reused");

        // The device posts a generation-0 entry naming the head this new write
        // now owns. It has not performed that write.
        ctl.inject_stale_used(gen0_head);
        let got = <VirtioBlkTransport<Handle> as BlockTransport>::poll(&mut t);

        // The pinned, undesired behaviour: a false success for a write the
        // device never performed. `Ok` here is a durability claim, which is
        // exactly why this must not be left implicit.
        assert_eq!(
            got,
            Some((reused_cookie, DeviceStatus::Ok)),
            "expected the false completion this test pins; if this now returns \
             None the mitigation has landed -- update this test and the comment \
             in `reset`, and re-check the cookie-reuse case above"
        );
        // The new request is gone from the tables: the driver believes it.
        assert!(t.inflight.is_empty());
        assert!(t.heads.is_empty());
    }

    // ── virtio FLUSH ───────────────────────────────────────────────────────

    /// Bring a transport up directly (no session), so a blocking flush can be
    /// driven from the test thread.
    fn flush_transport(features: u64, queue_size: u16) -> (VirtioBlkTransport<Handle>, DevCtl) {
        let (handle, ctl) = dev(features, 1024, 512, false);
        let t = VirtioBlkTransport::bring_up(handle, queue_size).unwrap();
        (t, ctl)
    }

    fn do_flush(t: &mut VirtioBlkTransport<Handle>) -> Result<(), SyncError> {
        <VirtioBlkTransport<Handle> as BlockTransport>::flush(t)
    }

    #[test]
    fn flush_is_negotiated_when_the_device_offers_it() {
        let (t, ctl) = flush_transport(modern(features::BLK_F_FLUSH), 8);
        assert!(t.flush_available());
        assert_eq!(t.negotiated_features(), VERSION_1 | features::BLK_F_FLUSH);
        // The driver acknowledged the bit to the device, not merely noticed
        // it in its own bookkeeping.
        assert_eq!(
            ctl.driver_features(),
            Some(VERSION_1 | features::BLK_F_FLUSH)
        );
    }

    #[test]
    fn a_device_without_flush_still_brings_up_but_refuses_to_flush() {
        // The load-bearing case. The feature is *wanted*, never *required*:
        // bring-up must succeed, and the flush path must then say so rather
        // than return Ok(()) for a request that was never submitted.
        let (mut t, ctl) = flush_transport(modern(0), 8);
        assert!(!t.flush_available());
        assert_eq!(do_flush(&mut t), Err(SyncError::Unsupported));
        assert!(
            ctl.0.borrow().notified.is_empty(),
            "an unsupported flush must not reach the device at all"
        );
        assert!(ctl.flush_chains().is_empty());
        assert!(ctl.headers().is_empty());
        assert_eq!(t.queue.num_free(), 8, "no descriptors consumed");
    }

    #[test]
    fn flush_encodes_type_4_with_a_two_descriptor_chain_and_no_payload() {
        let (mut t, ctl) = flush_transport(modern(features::BLK_F_FLUSH), 8);
        ctl.auto_complete(STATUS_OK, 1);
        assert_eq!(do_flush(&mut t), Ok(()));

        let hdrs = ctl.headers();
        assert_eq!(hdrs.len(), 1);
        assert_eq!(hdrs[0].req_type, REQ_TYPE_FLUSH);
        assert_eq!(hdrs[0].reserved, 0);
        assert_eq!(hdrs[0].sector, 0, "a flush has no LBA");

        // The chain is header + status: no payload descriptor a device could
        // be handed a bogus buffer through.
        let chains = ctl.flush_chains();
        assert_eq!(chains.len(), 1);
        assert_eq!(chains[0].len(), 2);
        assert_ne!(chains[0][0], chains[0][1]);

        // ...and it was really published, once.
        assert_eq!(ctl.0.borrow().notified.len(), 1);
    }

    #[test]
    fn a_completed_flush_returns_its_descriptors() {
        let (mut t, ctl) = flush_transport(modern(features::BLK_F_FLUSH), 8);
        assert_eq!(t.queue.num_free(), 8);
        ctl.auto_complete(STATUS_OK, 1);
        assert_eq!(do_flush(&mut t), Ok(()));
        assert_eq!(t.queue.num_free(), 8, "the flush chain was reclaimed");
        assert_eq!(t.chains_outstanding(), 0);
        assert_eq!(t.flushes_quarantined(), 0);
        assert!(t.inflight.is_empty());
        assert!(t.heads.is_empty());
    }

    #[test]
    fn a_flush_io_error_is_a_device_error_not_a_silent_success() {
        let (mut t, ctl) = flush_transport(modern(features::BLK_F_FLUSH), 8);
        ctl.auto_complete(STATUS_IOERR, 1);
        assert_eq!(do_flush(&mut t), Err(SyncError::DeviceError));
        assert_eq!(t.queue.num_free(), 8, "the device completed it");
    }

    #[test]
    fn a_status_only_flush_completion_is_not_success() {
        // A success status that did not write the status byte's own length is
        // not proof the device finished the request.
        let (mut t, ctl) = flush_transport(modern(features::BLK_F_FLUSH), 8);
        ctl.auto_complete(STATUS_OK, 0);
        assert_eq!(do_flush(&mut t), Err(SyncError::DeviceError));
    }

    #[test]
    fn a_device_that_refuses_the_flush_request_maps_to_unsupported() {
        // VIRTIO_BLK_S_UNSUPP for a flush: the feature was negotiated but the
        // device still will not do it. Must not be reported as durability.
        let (mut t, ctl) = flush_transport(modern(features::BLK_F_FLUSH), 8);
        ctl.auto_complete(STATUS_UNSUPPORTED, 1);
        assert_eq!(do_flush(&mut t), Err(SyncError::Unsupported));
        assert_eq!(t.queue.num_free(), 8);
    }

    #[test]
    fn flush_is_refused_while_the_transport_still_owns_chains() {
        // Ordering: a flush must not overtake an outstanding write.
        let (mut t, ctl) = flush_transport(modern(features::BLK_F_FLUSH), 8);
        t.submit(&raw_req(1, 1)).unwrap();
        assert_eq!(do_flush(&mut t), Err(SyncError::Busy));
        assert!(ctl.flush_chains().is_empty());
        assert_eq!(
            ctl.0.borrow().notified.len(),
            1,
            "only the read was notified"
        );

        // Once the read is reaped, the flush proceeds.
        ctl.complete_oldest(STATUS_OK, SS as u32 + 1);
        assert!(<VirtioBlkTransport<Handle> as BlockTransport>::poll(&mut t).is_some());
        ctl.auto_complete(STATUS_OK, 1);
        assert_eq!(do_flush(&mut t), Ok(()));
    }

    #[test]
    fn a_timed_out_flush_quarantines_its_chain_instead_of_reclaiming_it() {
        let (mut t, _ctl) = flush_transport(modern(features::BLK_F_FLUSH), 8);
        t.set_flush_spins(1_000);
        assert_eq!(do_flush(&mut t), Err(SyncError::Timeout));
        // The device may still be reading that chain: it must not come back.
        assert_eq!(t.queue.num_free(), 6);
        assert_eq!(t.chains_outstanding(), 1);
        assert_eq!(t.flushes_quarantined(), 1);
    }

    #[test]
    fn a_late_flush_completion_is_reaped_and_reports_nothing() {
        let (mut t, ctl) = flush_transport(modern(features::BLK_F_FLUSH), 8);
        t.set_flush_spins(1_000);
        assert_eq!(do_flush(&mut t), Err(SyncError::Timeout));
        assert_eq!(t.queue.num_free(), 6);

        // The device finally finishes the flush it never answered in time.
        ctl.complete_oldest(STATUS_OK, 1);
        assert!(
            <VirtioBlkTransport<Handle> as BlockTransport>::poll(&mut t).is_none(),
            "a flush has no cookie; a late completion must not fabricate one"
        );
        assert_eq!(t.queue.num_free(), 8, "the descriptors came back");
        assert_eq!(t.flushes_quarantined(), 0);
    }

    #[test]
    fn an_acknowledged_reset_reclaims_a_quarantined_flush_chain() {
        let (mut t, ctl) = flush_transport(modern(features::BLK_F_FLUSH), 8);
        t.set_flush_spins(1_000);
        assert_eq!(do_flush(&mut t), Err(SyncError::Timeout));
        assert_eq!(t.queue.num_free(), 6);

        assert_eq!(t.reset(), Ok(()));
        assert_eq!(ctl.reset_calls(), 1);
        assert_eq!(t.queue.num_free(), 8);
        assert_eq!(t.flushes_quarantined(), 0);
        assert_eq!(t.chains_outstanding(), 0);
    }

    #[test]
    fn a_failed_reset_keeps_a_quarantined_flush_chain_device_owned() {
        let (mut t, ctl) = flush_transport(modern(features::BLK_F_FLUSH), 8);
        t.set_flush_spins(1_000);
        assert_eq!(do_flush(&mut t), Err(SyncError::Timeout));

        ctl.wedge_reset();
        assert_eq!(t.reset(), Err(TransportError::DeviceError));
        assert_eq!(
            t.queue.num_free(),
            6,
            "the device never acknowledged; those descriptors are still its"
        );
        assert_eq!(t.flushes_quarantined(), 1);
    }

    #[test]
    fn a_flush_the_device_answers_immediately_records_one_poll() {
        // The load-bearing measurement behind "is the blocking wait a *busy*
        // wait?": a device that completes on the first poll must record
        // exactly one, not a number near the budget. If this ever reads
        // `FLUSH_SPINS` for a healthy device, the wait has stopped being a
        // poll that succeeds and become a spin that runs to the end.
        let (mut t, ctl) = flush_transport(modern(features::BLK_F_FLUSH), 8);
        assert_eq!(
            t.flush_polls(),
            (0, 0),
            "a transport that has never flushed has waited on nothing"
        );
        ctl.auto_complete(STATUS_OK, 1);
        assert_eq!(do_flush(&mut t), Ok(()));
        assert_eq!(t.flush_polls(), (1, 1));
    }

    #[test]
    fn a_timed_out_flush_records_the_whole_budget() {
        // The other end of the same measurement: a flush that exhausts its
        // budget reports the budget, because that is exactly what it spent.
        // Together with the case above this brackets the wait -- the counter
        // cannot be reporting a constant.
        let (mut t, ctl) = flush_transport(modern(features::BLK_F_FLUSH), 8);
        t.set_flush_spins(1_000);
        ctl.stop_auto_complete();
        assert_eq!(do_flush(&mut t), Err(SyncError::Timeout));
        assert_eq!(t.flush_polls(), (1_000, 1_000));
    }

    #[test]
    fn the_recorded_wait_describes_the_last_call_and_keeps_the_worst() {
        // `last` is per-call, `max` is monotone. A cheap flush after an
        // expensive one must lower the first and not the second -- otherwise
        // the worst wait a device ever imposed would be invisible as soon as
        // anything faster happened afterwards.
        let (mut t, ctl) = flush_transport(modern(features::BLK_F_FLUSH), 8);
        t.set_flush_spins(1_000);

        ctl.auto_complete(STATUS_OK, 1);
        assert_eq!(do_flush(&mut t), Ok(()));
        assert_eq!(t.flush_polls(), (1, 1));

        // A wedged interval: the device stops answering and the wait runs out.
        ctl.stop_auto_complete();
        assert_eq!(do_flush(&mut t), Err(SyncError::Timeout));
        assert_eq!(t.flush_polls(), (1_000, 1_000));

        // The device recovers. The new call waited one poll; the worst is
        // still the 1_000 the wedged one cost.
        ctl.auto_complete(STATUS_OK, 1);
        assert_eq!(do_flush(&mut t), Ok(()));
        assert_eq!(t.flush_polls(), (1, 1_000));

        // The timed-out chain is still quarantined and still device-owned --
        // the accounting above did not quietly reclaim it to make the numbers
        // look tidy.
        assert_eq!(t.flushes_quarantined(), 1);
        assert_eq!(t.chains_outstanding(), 1);
    }

    #[test]
    fn a_flush_refused_before_the_wait_records_no_polls_not_the_previous_wait() {
        // A device with no flush at all: the call never reaches the poll
        // loop, so it must record zero rather than leaving the transport's
        // history standing as if it belonged to this call.
        //
        // This is the **`0` end of a pair**, and on its own it proves less
        // than it looks: `(0, 0)` is also what a counter that never
        // increments reports, so this test cannot distinguish a correct
        // refusal from dead instrumentation. Commenting out the loop's
        // `polls += 1;` leaves this case passing while failing the other
        // four. What makes liveness observable is the pair --
        // `a_flush_the_device_answers_immediately_records_one_poll` pins the
        // non-zero end, so the counter cannot be a constant. Do not cite
        // this case alone as evidence that the counters work.
        let (mut t, _ctl) = flush_transport(modern(0), 8);
        assert_eq!(do_flush(&mut t), Err(SyncError::Unsupported));
        assert_eq!(t.flush_polls(), (0, 0));
    }

    #[test]
    fn a_session_refusal_reports_no_wait_rather_than_the_last_flush_s_wait() {
        // The session's own refusals never touch a transport, so the value it
        // publishes must say "no wait was attempted" -- `None` -- and not
        // re-report the previous flush's one poll. Collapsing the two would
        // make a refused flush indistinguishable from a fast one.
        let (mut s, ctl) = bring_up_session(modern(features::BLK_F_FLUSH), 1024, 512, false, 8);
        ctl.auto_complete(STATUS_OK, 1);

        assert_eq!(s.flush(), Ok(()));
        assert_eq!(
            s.last_flush_polls(),
            Some((1, 1)),
            "the transport's wait is forwarded on the path that reached it"
        );

        // Leave a chain outstanding: the ordering precondition now refuses
        // the flush before it can reach any transport.
        let _id = s
            .submit_read(10, 2, DmaToken(0x2000), 2 * SS, None)
            .unwrap();
        assert_eq!(s.outstanding(), 1);
        assert_eq!(s.flush(), Err(SyncError::Busy));
        assert_eq!(s.last_flush_polls(), None);
    }

    #[test]
    fn repeated_flush_timeouts_are_bounded_and_fail_loudly() {
        // A wedged device must not be able to consume descriptors silently.
        // Each timeout parks exactly one 2-descriptor chain; the ring then
        // refuses further flushes with `Busy` rather than looping.
        let (mut t, _ctl) = flush_transport(modern(features::BLK_F_FLUSH), 16);
        t.set_flush_spins(0);
        for i in 0..8 {
            assert_eq!(
                do_flush(&mut t),
                Err(SyncError::Timeout),
                "flush {i} must report the timeout, never Ok"
            );
        }
        assert_eq!(t.queue.num_free(), 0);
        assert_eq!(t.flushes_quarantined(), 8);
        assert_eq!(t.chains_outstanding(), 8);
        // The 9th is refused at the ring, not silently absorbed -- and as
        // `Exhausted`, not `Busy`: the capacity is gone because the device
        // never proved it released the chains, which is a different condition
        // from "the caller has not drained its own writes" and clears a
        // different way.
        assert_eq!(do_flush(&mut t), Err(SyncError::Exhausted));
        assert_eq!(t.flushes_quarantined(), 8, "nothing new was parked");
    }

    /// **`Busy` and `Exhausted` are not the same refusal.**
    ///
    /// Both mean "nothing was submitted", and before this test they were one
    /// variant. They clear in opposite ways, which is why they must not be
    /// conflated: `Busy` clears by reaping the caller's own outstanding
    /// requests — the caller controls it — while `Exhausted` clears only when
    /// the device proves it released the chains the driver gave up on, which
    /// the caller cannot cause by reaping anything.
    ///
    /// A caller that cannot tell them apart either retries a condition it
    /// cannot change, or abandons a device a reset would have recovered.
    #[test]
    fn an_ordering_refusal_and_an_exhausted_ring_are_distinguishable() {
        let (mut t, ctl) = flush_transport(modern(features::BLK_F_FLUSH), 8);

        // Ordering: the transport owns a chain of its own, so a flush now
        // could not be ordered behind it. The caller can fix this by reaping.
        t.submit(&raw_req(1, 1)).unwrap();
        assert_eq!(do_flush(&mut t), Err(SyncError::Busy));
        ctl.complete_oldest(STATUS_OK, SS as u32 + 1);
        assert!(<VirtioBlkTransport<Handle> as BlockTransport>::poll(&mut t).is_some());
        // ...and now it can: the condition was the caller's to clear.
        ctl.auto_complete(STATUS_OK, 1);
        assert_eq!(do_flush(&mut t), Ok(()));

        // Exhaustion: fill the ring with chains the device never answers. No
        // amount of reaping by the caller brings this capacity back.
        let (mut t, _ctl) = flush_transport(modern(features::BLK_F_FLUSH), 8);
        t.set_flush_spins(0);
        for _ in 0..4 {
            assert_eq!(do_flush(&mut t), Err(SyncError::Timeout));
        }
        assert_eq!(t.queue.num_free(), 0);
        assert_eq!(
            do_flush(&mut t),
            Err(SyncError::Exhausted),
            "a full ring must not be reported as the caller's own ordering violation"
        );
        // Reaping cannot help: there is nothing of the caller's in flight.
        assert!(
            <VirtioBlkTransport<Handle> as BlockTransport>::poll(&mut t).is_none(),
            "no completion is waiting to free the capacity"
        );
        assert_eq!(do_flush(&mut t), Err(SyncError::Exhausted));
    }

    /// **The ordering a double-reclaim would break.**
    ///
    /// Three things happen to one flush chain, in the order most likely to
    /// expose a bug: the driver gives up on it (quarantine), an acknowledged
    /// reset returns it, and only *then* does the device post the used entry
    /// for it. The chain is already ours again by the third step, so a
    /// reclaim driven by that late entry would hand the same two descriptors
    /// back twice and let two live chains share them.
    ///
    /// The two other orderings are covered separately: completion before the
    /// timeout (`a_completed_flush_returns_its_descriptors`) and completion
    /// between the timeout and the reset
    /// (`a_late_flush_completion_is_reaped_and_reports_nothing`). This is the
    /// third, and it is the one where the reclamation has already happened.
    #[test]
    fn a_late_flush_completion_after_an_acknowledged_reset_reclaims_nothing_twice() {
        let (mut t, ctl) = flush_transport(modern(features::BLK_F_FLUSH), 8);
        t.set_flush_spins(1_000);
        assert_eq!(do_flush(&mut t), Err(SyncError::Timeout));
        assert_eq!(t.queue.num_free(), 6);
        assert_eq!(t.flushes_quarantined(), 1);

        // The acknowledged reset *is* the proof the device let go, and it
        // returns the chain itself.
        assert_eq!(t.reset(), Ok(()));
        assert_eq!(t.queue.num_free(), 8);
        assert_eq!(t.flushes_quarantined(), 0);
        assert_eq!(t.chains_outstanding(), 0);

        // The device finally answers the flush it never answered in time. The
        // descriptors it names are already back in the pool; every one of them
        // must reclaim nothing.
        let parts = ctl.flush_chains().remove(0);
        assert_eq!(parts.len(), FLUSH_CHAIN_DESCS);
        for head in parts {
            ctl.inject_stale_used(head);
            assert!(
                <VirtioBlkTransport<Handle> as BlockTransport>::poll(&mut t).is_none(),
                "a flush has no cookie; a late entry must not fabricate one"
            );
        }
        assert_eq!(t.queue.num_free(), 8, "the chain came back exactly once");
        assert_eq!(t.chains_outstanding(), 0);
        assert_eq!(t.flushes_quarantined(), 0);
    }

    /// **The timeout boundary is a boundary, not a neighbourhood.**
    ///
    /// A completion that arrives on the *last* poll the loop is willing to make
    /// is a success; one that arrives a single poll later is a timeout. Both
    /// are driven by construction — the fake device gates the visibility of a
    /// completion it has already produced — so the two differ by exactly one
    /// poll and by nothing else. A `sleep`-based version of this test could not
    /// make that claim: it would be measuring the machine rather than the loop,
    /// and on a loaded host "the same instant" is not reproducible.
    #[test]
    fn a_completion_on_the_last_permitted_poll_succeeds_and_one_poll_later_times_out() {
        const BUDGET: u32 = 64;

        // Visible on poll BUDGET: the last one the loop will make.
        let (mut t, ctl) = flush_transport(modern(features::BLK_F_FLUSH), 8);
        t.set_flush_spins(BUDGET);
        ctl.auto_complete(STATUS_OK, 1);
        ctl.delay_used(BUDGET as usize - 1);
        assert_eq!(
            do_flush(&mut t),
            Ok(()),
            "a completion on the final permitted poll is still a completion"
        );
        assert_eq!(
            t.flush_polls().0,
            BUDGET,
            "and it really did consume the whole budget to get there"
        );
        assert_eq!(t.queue.num_free(), 8, "the chain came back");
        assert_eq!(t.flushes_quarantined(), 0);

        // Visible on poll BUDGET + 1: the loop has already given up.
        let (mut t, ctl) = flush_transport(modern(features::BLK_F_FLUSH), 8);
        t.set_flush_spins(BUDGET);
        ctl.auto_complete(STATUS_OK, 1);
        ctl.delay_used(BUDGET as usize);
        assert_eq!(do_flush(&mut t), Err(SyncError::Timeout));
        assert_eq!(
            t.flush_polls().0,
            BUDGET,
            "the same budget, spent the same way"
        );
        assert_eq!(
            t.flushes_quarantined(),
            1,
            "and the chain is parked rather than reclaimed, because the device \
             may still be writing into it"
        );
        assert_eq!(t.queue.num_free(), 6);
    }

    /// **Mixed read/write/FLUSH traffic: a flush orders against all of it.**
    ///
    /// The ordering precondition is not about writes specifically. It is that
    /// *this transport still owns chains*: a read in flight is enough to make
    /// a flush meaningless, because the device could complete the flush first
    /// and the barrier would then prove nothing about the read.
    ///
    /// This drives a write and a read together, completes the **write** while
    /// the **read is still outstanding**, and checks that each payload buffer
    /// comes home to its own request — then that the flush is accepted only
    /// once nothing is left. What it does *not* establish is anything about
    /// completions arriving out of device order beyond this one step; that is
    /// the stale-generation tests' subject.
    #[test]
    fn a_flush_orders_against_mixed_read_and_write_traffic() {
        let (mut s, ctl) = bring_up_session(modern(features::BLK_F_FLUSH), 1024, 512, false, 8);

        let w = s.submit_write(8, 1, DmaToken(0x2000), SS, None).unwrap();
        let r = s.submit_read(0, 1, DmaToken(0x1000), SS, None).unwrap();
        assert_eq!(s.outstanding(), 2);
        assert_eq!(ctl.outstanding_device_buffers(), 2);
        assert_eq!(s.owned_tokens().len(), 2, "both payload buffers are out");

        // A flush cannot be ordered against either of them yet. The refusal is
        // the session's own, so nothing reaches the device and no descriptor
        // is consumed.
        assert_eq!(s.flush(), Err(SyncError::Busy));
        assert_eq!(s.last_flush_polls(), None);
        assert!(
            ctl.flush_chains().is_empty(),
            "a refused flush must not reach the device"
        );
        assert_eq!(
            ctl.outstanding_device_buffers(),
            2,
            "and it must not have disturbed what was already in flight"
        );

        // The write completes while the read is still outstanding: each
        // request's buffer returns to that request, not to position.
        ctl.complete_oldest(STATUS_OK, 1);
        assert_eq!(s.poll(None).map(|c| c.id), Some(w));
        assert_eq!(s.outstanding(), 1);
        assert_eq!(
            s.owned_tokens(),
            &[DmaToken(0x1000)],
            "the read's buffer is still the session's while the read is in flight"
        );
        assert_eq!(s.flush(), Err(SyncError::Busy), "one chain is still enough");

        ctl.complete_oldest(STATUS_OK, SS as u32 + 1);
        assert_eq!(s.poll(None).map(|c| c.id), Some(r));
        assert_eq!(s.outstanding(), 0);
        assert!(s.owned_tokens().is_empty(), "every buffer came home");

        // Now the barrier means something, and it is the only traffic left.
        ctl.auto_complete(STATUS_OK, 1);
        assert_eq!(s.flush(), Ok(()));
        assert_eq!(ctl.flush_chains().len(), 1);
        assert_eq!(s.last_flush_polls(), Some((1, 1)));
    }

    /// **The chain accounting never over-counts, under any interleaving.**
    ///
    /// A flush chain is [`FLUSH_CHAIN_DESCS`] descriptors, so at every moment
    /// `free + 2 * outstanding == queue size`. That identity is the cheapest
    /// detector of a double reclaim (free would exceed the size) and of a
    /// silent leak (free would fall behind). It is asserted after each step of
    /// the worst sequence this driver has: timeouts that park chains, a late
    /// completion that returns one, and a reset that returns the rest.
    #[test]
    fn flush_chain_accounting_stays_consistent_across_timeout_late_completion_and_reset() {
        const SIZE: usize = 8;
        let (mut t, ctl) = flush_transport(modern(features::BLK_F_FLUSH), SIZE as u16);
        t.set_flush_spins(0);
        let consistent = |t: &VirtioBlkTransport<Handle>| {
            usize::from(t.queue.num_free()) + FLUSH_CHAIN_DESCS * t.chains_outstanding() == SIZE
        };
        assert!(consistent(&t));

        // Park two chains by timing out, and one more that the ring then
        // refuses -- the refusal must consume nothing.
        for _ in 0..2 {
            assert_eq!(do_flush(&mut t), Err(SyncError::Timeout));
            assert!(consistent(&t), "a parked chain is still accounted for");
        }
        assert_eq!(
            t.queue.num_free(),
            (SIZE - 2 * FLUSH_CHAIN_DESCS) as u16,
            "two parked chains are exactly four descriptors"
        );

        // The device answers the *first* of them, late. That chain returns.
        ctl.complete_oldest(STATUS_OK, 1);
        assert!(<VirtioBlkTransport<Handle> as BlockTransport>::poll(&mut t).is_none());
        assert!(consistent(&t));
        assert_eq!(t.flushes_quarantined(), 1);

        // A fresh flush now fits and succeeds: the reclaimed descriptors are
        // genuinely reusable, not merely counted. The spin budget is restored
        // first, since the zero budget that forced the timeouts above would
        // starve this one too.
        t.set_flush_spins(1_000);
        ctl.auto_complete(STATUS_OK, 1);
        assert_eq!(do_flush(&mut t), Ok(()));
        assert!(consistent(&t));
        assert_eq!(
            t.flushes_quarantined(),
            1,
            "the second chain is still parked"
        );

        // The reset returns what is left, exactly once.
        assert_eq!(t.reset(), Ok(()));
        assert!(consistent(&t));
        assert_eq!(t.queue.num_free(), SIZE as u16);
        assert_eq!(t.chains_outstanding(), 0);
        assert_eq!(t.flushes_quarantined(), 0);
    }

    /// **Exhaust the ring, recover it, repeat: the capacity comes back
    /// *exactly*, every time.**
    ///
    /// `repeated_flush_timeouts_are_bounded_and_fail_loudly` already shows a
    /// wedged device cannot consume descriptors without bound — it fills the
    /// ring and then refuses with `Exhausted`. What it cannot show is whether
    /// the capacity comes back *exactly*, because it never recovers. That is
    /// what this does, and it is why this is a repetition rather than a longer
    /// version of that test:
    ///
    /// * a reclaim that returned one descriptor too few would be invisible in
    ///   a single cycle and would starve the ring after enough of them;
    /// * a reclaim that returned one too many would let two live chains share
    ///   descriptors, which is a use-after-free of the descriptor table;
    /// * and both are caught by the same identity,
    ///   `free + FLUSH_CHAIN_DESCS * outstanding == queue size`, asserted after
    ///   every step of every cycle rather than only at the end.
    ///
    /// The reset generation is asserted per cycle, and it is the reason the
    /// repetition is load-bearing rather than merely thorough. The generation is
    /// what makes a post-reset chain distinguishable from a pre-reset one — and
    /// §7 of the lifetime document records that this is exactly the guarantee
    /// which is *weaker* than it looks, because the used-ring entry carries no
    /// generation tag. If the generation stopped advancing, a stale entry from
    /// an earlier cycle would become silently completable and this loop would
    /// stop exercising the guard it exists to exercise.
    #[test]
    fn exhaust_and_recover_repeatedly_leaves_the_flush_ring_exact() {
        const SIZE: usize = 8;
        const CHAINS: usize = SIZE / FLUSH_CHAIN_DESCS;
        const CYCLES: u64 = 32;
        let (mut t, ctl) = flush_transport(modern(features::BLK_F_FLUSH), SIZE as u16);
        t.set_flush_spins(0);

        let identity = |t: &VirtioBlkTransport<Handle>| {
            usize::from(t.queue.num_free()) + FLUSH_CHAIN_DESCS * t.chains_outstanding()
        };
        assert_eq!(identity(&t), SIZE, "the ring starts whole");
        assert_eq!(t.reset_generation(), 0);

        for cycle in 1..=CYCLES {
            // Fill the ring with chains the device never answers.
            for chain in 0..CHAINS {
                assert_eq!(
                    do_flush(&mut t),
                    Err(SyncError::Timeout),
                    "cycle {cycle}, chain {chain}: a wedged device must report the timeout"
                );
                assert_eq!(identity(&t), SIZE, "cycle {cycle}, chain {chain}");
            }
            assert_eq!(t.queue.num_free(), 0, "cycle {cycle}: the ring is full");
            assert_eq!(t.flushes_quarantined(), CHAINS, "cycle {cycle}");
            assert_eq!(t.chains_outstanding(), CHAINS, "cycle {cycle}");

            // The refusal consumes nothing and parks nothing.
            assert_eq!(do_flush(&mut t), Err(SyncError::Exhausted), "cycle {cycle}");
            assert_eq!(identity(&t), SIZE, "cycle {cycle}: a refusal is free");
            assert_eq!(t.flushes_quarantined(), CHAINS, "cycle {cycle}");

            // The acknowledged reset is the proof the device let go, and it
            // returns every chain it was holding.
            assert_eq!(t.reset(), Ok(()), "cycle {cycle}");
            assert_eq!(
                identity(&t),
                SIZE,
                "cycle {cycle}: the reset broke the ring identity"
            );
            assert_eq!(t.queue.num_free(), SIZE as u16, "cycle {cycle}");
            assert_eq!(t.chains_outstanding(), 0, "cycle {cycle}");
            assert_eq!(t.flushes_quarantined(), 0, "cycle {cycle}");
            assert_eq!(t.reset_generation(), cycle, "cycle {cycle}");
        }

        // And the capacity is genuinely reusable, not merely counted: a real
        // flush now fits and completes. The spin budget is restored first, and
        // the device armed to answer, because the zero budget that forced the
        // timeouts above would otherwise starve this one too.
        t.set_flush_spins(1_000);
        ctl.auto_complete(STATUS_OK, 1);
        assert_eq!(do_flush(&mut t), Ok(()));
        assert_eq!(identity(&t), SIZE);
        assert_eq!(t.flushes_quarantined(), 0);
    }
    fn tracking_capacities(t: &VirtioBlkTransport<Handle>) -> (usize, usize, usize) {
        (
            t.inflight.capacity(),
            t.heads.capacity(),
            t.flush_quarantine.capacity(),
        )
    }

    #[test]
    fn bring_up_refuses_all_five_reservations_before_queue_setup() {
        for fail_at in 1..=5 {
            let (handle, ctl) = dev(modern(features::BLK_F_FLUSH), 64, 512, false);
            let mut calls = 0;
            let result = VirtioBlkTransport::bring_up_with_reservation(handle, 8, &mut || {
                calls += 1;
                assert_eq!(ctl.queue_programmed(), None);
                assert_eq!(ctl.outstanding_device_buffers(), 0);
                if calls == fail_at {
                    Err(QueueError::AllocationRefused)
                } else {
                    Ok(())
                }
            });
            assert!(matches!(
                result,
                Err(BringUpError::Queue(QueueError::AllocationRefused))
            ));
            assert_eq!(calls, fail_at);
            assert_eq!(ctl.queue_programmed(), None);
            assert!(ctl.headers().is_empty());
            let (handle, retry_ctl) = dev(modern(features::BLK_F_FLUSH), 64, 512, false);
            let mut retry_calls = 0;
            let t = VirtioBlkTransport::bring_up_with_reservation(handle, 8, &mut || {
                retry_calls += 1;
                assert_eq!(retry_ctl.queue_programmed(), None);
                Ok(())
            })
            .unwrap();
            assert_eq!(retry_calls, 5);
            assert_eq!(retry_ctl.queue_programmed(), Some((0, 8)));
            let (inflight, heads, quarantine) = tracking_capacities(&t);
            assert!(inflight >= 8 && heads >= 8 && quarantine >= 8);
            assert_eq!(t.queue.num_free(), 8);
            assert_eq!(t.chains_outstanding(), 0);
        }
    }

    #[test]
    fn submit_reservation_refusal_has_no_device_or_ownership_effect() {
        let (handle, ctl) = dev(modern(0), 64, 512, false);
        let mut t = VirtioBlkTransport::bring_up(handle, 8).unwrap();
        let capacities = tracking_capacities(&t);
        let mut calls = 0;
        assert_eq!(
            t.submit_with_reservation(&raw_req(1, 0), &mut || {
                calls += 1;
                assert_eq!(ctl.outstanding_device_buffers(), 0);
                assert!(ctl.headers().is_empty());
                Err(QueueError::AllocationRefused)
            }),
            Err(TransportError::DeviceError)
        );
        assert_eq!(calls, 1);
        assert_eq!(t.queue.num_free(), 8);
        assert_eq!(t.queue.avail_idx(), 0);
        assert_eq!(t.chains_outstanding(), 0);
        assert!(t.inflight.is_empty() && t.heads.is_empty());
        assert!(ctl.headers().is_empty());
        assert_eq!(ctl.outstanding_device_buffers(), 0);
        ctl.auto_complete(STATUS_OK, SS as u32 + 1);
        t.submit(&raw_req(1, 0)).unwrap();
        assert_eq!(t.inflight.as_slice(), &[(1, 2)]);
        assert_eq!(t.heads.as_slice(), &[(2, (1, SS as u64 + 1))]);
        assert_eq!(t.queue.avail_idx(), 1);
        assert_eq!(tracking_capacities(&t), capacities);
        assert_eq!(t.poll(), Some((1, DeviceStatus::Ok)));
        assert_eq!(t.queue.num_free(), 8);
        assert!(t.inflight.is_empty() && t.heads.is_empty());
        assert_eq!(tracking_capacities(&t), capacities);
    }

    #[test]
    fn submit_under_capacity_tracking_refuses_before_chain_or_notify() {
        for table in 0..2 {
            let (handle, ctl) = dev(modern(0), 64, 512, false);
            let mut t = VirtioBlkTransport::bring_up(handle, 8).unwrap();
            // Model a broken reservation: the admission path must fail
            // closed even when its expected capacity invariant is absent.
            let saved_inflight = core::mem::take(&mut t.inflight);
            let saved_heads = core::mem::take(&mut t.heads);
            if table == 0 {
                t.heads = saved_heads;
            } else {
                t.inflight = saved_inflight;
            }
            assert_eq!(
                t.submit_with_reservation(&raw_req(1, 0), &mut || panic!(
                    "must refuse before reservation"
                )),
                Err(TransportError::DeviceError)
            );
            assert_eq!(t.queue.num_free(), 8);
            assert_eq!(t.queue.avail_idx(), 0);
            assert_eq!(t.chains_outstanding(), 0);
            assert!(t.inflight.is_empty() && t.heads.is_empty());
            assert_eq!(ctl.outstanding_device_buffers(), 0);
            assert!(ctl.headers().is_empty());
        }
    }

    #[test]
    fn flush_under_capacity_quarantine_refuses_before_chain_or_notify() {
        let (handle, ctl) = dev(modern(features::BLK_F_FLUSH), 64, 512, false);
        let mut t = VirtioBlkTransport::bring_up(handle, 8).unwrap();
        let quarantine = core::mem::take(&mut t.flush_quarantine);
        assert_eq!(
            t.flush_with_reservation(&mut || panic!("must refuse before reservation")),
            Err(SyncError::DeviceError)
        );
        assert_eq!(t.queue.num_free(), 8);
        assert_eq!(t.queue.avail_idx(), 0);
        assert_eq!(t.chains_outstanding(), 0);
        assert_eq!(ctl.outstanding_device_buffers(), 0);
        assert!(ctl.headers().is_empty());
        assert!(ctl.flush_chains().is_empty());
        assert_eq!(t.flush_polls(), (0, 0));
        t.flush_quarantine = quarantine;
        ctl.auto_complete(STATUS_OK, 1);
        assert_eq!(t.flush(), Ok(()));
        assert_eq!(t.queue.num_free(), 8);
    }

    #[test]
    fn flush_refusal_timeout_late_completion_and_reset_keep_capacity() {
        let (handle, ctl) = dev(modern(features::BLK_F_FLUSH), 64, 512, false);
        let mut t = VirtioBlkTransport::bring_up(handle, 8).unwrap();
        t.set_flush_spins(1);
        let capacities = tracking_capacities(&t);
        assert_eq!(
            t.flush_with_reservation(&mut || Err(QueueError::AllocationRefused)),
            Err(SyncError::DeviceError)
        );
        assert_eq!(t.queue.num_free(), 8);
        assert_eq!(t.queue.avail_idx(), 0);
        assert_eq!(t.flushes_quarantined(), 0);
        assert!(ctl.headers().is_empty());
        assert!(ctl.flush_chains().is_empty());
        assert_eq!(ctl.outstanding_device_buffers(), 0);
        assert_eq!(t.flush_polls(), (0, 0));
        let mut calls = 0;
        for owned in 1..=4 {
            assert_eq!(
                t.flush_with_reservation(&mut || {
                    calls += 1;
                    Ok(())
                }),
                Err(SyncError::Timeout)
            );
            assert_eq!(calls, owned);
            assert_eq!(t.flushes_quarantined(), owned);
            assert_eq!(t.chains_outstanding(), owned);
            assert_eq!(t.queue.num_free() as usize, 8 - 2 * owned);
            assert_eq!(tracking_capacities(&t), capacities);
        }
        assert_eq!(
            t.flush_with_reservation(&mut || panic!("full ring must not reserve")),
            Err(SyncError::Exhausted)
        );
        assert_eq!(ctl.outstanding_device_buffers(), 4);
        ctl.wedge_reset();
        assert_eq!(t.reset(), Err(TransportError::DeviceError));
        assert_eq!(t.reset_generation(), 0);
        assert_eq!(t.queue.num_free(), 0);
        assert_eq!(t.chains_outstanding(), 4);
        assert_eq!(t.flushes_quarantined(), 4);
        assert_eq!(tracking_capacities(&t), capacities);
        // Even after a failed reset, an actual completion releases only its
        // own flush chain; it never surfaces a session cookie.
        ctl.complete_oldest(STATUS_OK, 1);
        assert_eq!(t.poll(), None);
        assert_eq!(t.queue.num_free(), 2);
        assert_eq!(t.flushes_quarantined(), 3);
        assert_eq!(t.chains_outstanding(), 3);
        assert_eq!(tracking_capacities(&t), capacities);
        ctl.unwedge_reset();
        assert_eq!(t.reset(), Ok(()));
        assert_eq!(t.reset_generation(), 1);
        assert_eq!(t.queue.num_free(), 8);
        assert_eq!(t.chains_outstanding(), 0);
        assert_eq!(t.flushes_quarantined(), 0);
        assert_eq!(tracking_capacities(&t), capacities);
        ctl.auto_complete(STATUS_OK, 1);
        assert_eq!(t.flush(), Ok(()));
        assert_eq!(t.queue.num_free(), 8);
        assert_eq!(tracking_capacities(&t), capacities);
    }

    #[test]
    fn request_recovery_keeps_device_ownership_until_acknowledged_reset() {
        let (handle, ctl) = dev(modern(0), 64, 512, false);
        let mut t = VirtioBlkTransport::bring_up(handle, 16).unwrap();
        let capacities = tracking_capacities(&t);
        t.submit(&raw_req(1, 0)).unwrap();
        t.submit(&raw_req(2, 1)).unwrap();
        assert_eq!(t.queue.num_free(), 10);
        // Refusal of later memory leaves the existing device ownership
        // intact; neither recovery path needs another reservation.
        assert_eq!(
            t.submit_with_reservation(&raw_req(3, 2), &mut || Err(QueueError::AllocationRefused)),
            Err(TransportError::DeviceError)
        );
        ctl.wedge_reset();
        assert_eq!(t.reset(), Err(TransportError::DeviceError));
        assert_eq!(t.queue.num_free(), 10);
        assert_eq!(t.chains_outstanding(), 2);
        assert!(t.inflight.is_empty() && t.heads.is_empty());
        assert_eq!(t.reset_generation(), 0);
        ctl.complete_oldest(STATUS_OK, SS as u32 + 1);
        assert_eq!(t.poll(), None);
        assert_eq!(t.queue.num_free(), 10);
        assert_eq!(t.chains_outstanding(), 2);
        assert_eq!(tracking_capacities(&t), capacities);
        ctl.unwedge_reset();
        assert_eq!(t.reset(), Ok(()));
        assert_eq!(t.queue.num_free(), 16);
        assert_eq!(t.chains_outstanding(), 0);
        assert_eq!(t.reset_generation(), 1);
        assert_eq!(tracking_capacities(&t), capacities);
        assert_eq!(
            t.submit_with_reservation(&raw_req(3, 2), &mut || Err(QueueError::AllocationRefused)),
            Err(TransportError::DeviceError)
        );
        assert_eq!(t.queue.num_free(), 16);
        assert_eq!(ctl.outstanding_device_buffers(), 0);
        t.submit(&raw_req(3, 2)).unwrap();
        ctl.complete_oldest(STATUS_OK, SS as u32 + 1);
        assert_eq!(t.poll(), Some((3, DeviceStatus::Ok)));
        assert_eq!(t.queue.num_free(), 16);
        assert_eq!(tracking_capacities(&t), capacities);
    }

    #[test]
    fn bounded_tracking_preserves_duplicate_cookie_replacement_behavior() {
        let (handle, ctl) = dev(modern(0), 64, 512, false);
        let mut t = VirtioBlkTransport::bring_up(handle, 8).unwrap();
        let capacities = tracking_capacities(&t);
        t.submit(&raw_req(7, 0)).unwrap();
        t.submit(&raw_req(7, 1)).unwrap();
        assert_eq!(t.inflight.as_slice(), &[(7, 5)]);
        assert_eq!(t.heads.len(), 2);
        ctl.complete_oldest(STATUS_OK, SS as u32 + 1);
        assert_eq!(t.poll(), Some((7, DeviceStatus::Ok)));
        assert!(t.inflight.is_empty());
        assert_eq!(t.heads.len(), 1);
        ctl.complete_oldest(STATUS_OK, SS as u32 + 1);
        assert_eq!(t.poll(), Some((7, DeviceStatus::Ok)));
        assert!(t.heads.is_empty());
        assert_eq!(t.queue.num_free(), 8);
        assert_eq!(tracking_capacities(&t), capacities);
    }

    #[test]
    fn bring_up_refusal_precedes_all_feature_selector_feature_and_status_writes() {
        let offered = modern(features::BLK_F_FLUSH | features::BLK_F_BLK_SIZE);
        for fail_at in 1..=5 {
            let (handle, ctl) = dev(offered, 64, 512, false);
            let mut calls = 0;
            let result = VirtioBlkTransport::bring_up_with_reservation(handle, 8, &mut || {
                calls += 1;
                assert!(ctl.bring_up_writes().is_empty());
                assert_eq!(ctl.driver_features(), None);
                assert_eq!(ctl.queue_programmed(), None);
                if calls == fail_at {
                    Err(QueueError::AllocationRefused)
                } else {
                    Ok(())
                }
            });
            assert!(matches!(
                result,
                Err(BringUpError::Queue(QueueError::AllocationRefused))
            ));
            assert_eq!(calls, fail_at);
            assert!(ctl.bring_up_writes().is_empty());
            assert_eq!(ctl.driver_features(), None);
            assert_eq!(ctl.queue_programmed(), None);
            assert_eq!(ctl.outstanding_device_buffers(), 0);
            assert!(ctl.headers().is_empty());
            assert_eq!(ctl.reset_calls(), 0);
        }
        // Positive control: all five admissions happen before the first
        // selector write, then features/status precede queue setup as before.
        let (handle, ctl) = dev(offered, 64, 512, false);
        let mut calls = 0;
        let t = VirtioBlkTransport::bring_up_with_reservation(handle, 8, &mut || {
            calls += 1;
            assert!(ctl.bring_up_writes().is_empty());
            assert_eq!(ctl.driver_features(), None);
            assert_eq!(ctl.queue_programmed(), None);
            Ok(())
        })
        .unwrap();
        assert_eq!(calls, 5);
        assert_eq!(
            ctl.bring_up_writes(),
            [
                BringUpWrite::FeatureSelect(0),
                BringUpWrite::FeatureSelect(1),
                BringUpWrite::DriverFeatures(offered),
                BringUpWrite::FeaturesOk,
                BringUpWrite::Queue(0, 8),
            ]
        );
        assert_eq!(ctl.driver_features(), Some(offered));
        assert_eq!(ctl.queue_programmed(), Some((0, 8)));
        assert_eq!(t.negotiated_features(), offered);
        assert_eq!(t.queue.num_free(), 8);
        assert_eq!(t.chains_outstanding(), 0);
    }

    #[test]
    fn poll_stops_after_one_queue_of_stale_entries_and_keeps_the_request_owned() {
        let (handle, ctl) = dev(modern(0), 64, 512, false);
        let mut t = VirtioBlkTransport::bring_up(handle, 8).unwrap();
        let req = raw_req(42, 0);
        t.submit(&req).unwrap();
        // Head 7 is in range but was never submitted. A finite stream makes
        // the old unbounded drain fail an assertion rather than hang the test.
        for _ in 0..8 {
            ctl.inject_stale_used(7);
        }
        ctl.complete_oldest(STATUS_OK, SS as u32 + 1);
        assert_eq!(t.poll(), None);
        assert_eq!(ctl.0.borrow().used.len(), 1);
        assert_eq!(t.chains_outstanding(), 1);
        assert_eq!(t.inflight.len(), 1);
        assert_eq!(t.heads.len(), 1);
        // Yielding did not reclaim or lose the request or its valid completion.
        assert_eq!(t.poll(), Some((42, DeviceStatus::Ok)));
        assert_eq!(t.chains_outstanding(), 0);
        assert!(t.inflight.is_empty());
        assert!(t.heads.is_empty());
        assert_eq!(t.poll(), None);
    }

    #[test]
    fn poll_counts_quarantined_flushes_toward_the_same_entry_budget() {
        let (handle, ctl) = dev(modern(features::BLK_F_FLUSH), 64, 512, false);
        let mut t = VirtioBlkTransport::bring_up(handle, 8).unwrap();
        t.flush_spins = 0;
        assert_eq!(t.flush(), Err(SyncError::Timeout));
        assert_eq!(t.flushes_quarantined(), 1);
        t.submit(&raw_req(44, 0)).unwrap();
        // The late flush consumes entry 1; seven stale entries fill the rest.
        ctl.complete_oldest(STATUS_OK, 1);
        for _ in 0..7 {
            ctl.inject_stale_used(7);
        }
        ctl.complete_oldest(STATUS_OK, SS as u32 + 1);
        assert_eq!(t.poll(), None);
        assert_eq!(t.flushes_quarantined(), 0);
        assert_eq!(t.chains_outstanding(), 1);
        assert_eq!(ctl.0.borrow().used.len(), 1);
        assert_eq!(t.poll(), Some((44, DeviceStatus::Ok)));
        assert_eq!(t.chains_outstanding(), 0);
    }

}
