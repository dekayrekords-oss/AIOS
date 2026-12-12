//! DMA frame pool for block payloads.
//!
//! The session speaks in physical-address [`DmaToken`]s; this pool decides
//! what a token *means* and, more importantly, what authorizes access and
//! release. A frame is handed out as an opaque [`BufferHandle`] binding the
//! physical address, the allocation generation, **and this pool's port
//! identity** — the address alone authorizes nothing.
//!
//! ## Lifetime rule
//!
//! `Free -> Reserved -> Submitted -> Completed -> Free`, with `Quarantined`
//! for frames whose device ownership is unproven (see
//! [`super::dma_state::FrameState`]). A frame returns to the pool only via
//! [`DmaPool::release`], and only for a frame the pool itself marked
//! Completed under the request id the caller presents. A request that times
//! out or is cancelled is quarantined instead — recycling it then is the
//! classic DMA use-after-free — and only a successfully acknowledged reset
//! reclaims it ([`DmaPool::reclaim_after_reset`]).

use aios_storage_block::session::DmaToken;

use super::dma_state::{BufferHandle, DmaPoolState, PoolError};

/// Size of one payload frame: a single 4 KiB page from `alloc_frame_range(1)`.
pub const FRAME_BYTES: u64 = super::dma_state::FRAME_BYTES as u64;

/// Times [`DmaPool::release_or_log`] found the frame it had just marked
/// Completed could not be released. 0 outside `dma.refusals_injectable`, which
/// moves it once on purpose; any other nonzero value is a stuck-Completed frame
/// (leaked out of the pool) with the reason logged.
static RELEASE_FAILURES: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
const RELEASE_FAILURE_LOG_LIMIT: u32 = 8;

pub fn dma_release_failures() -> u32 {
    RELEASE_FAILURES.load(core::sync::atomic::Ordering::Relaxed)
}

fn note_release_failure(e: PoolError) {
    let n = RELEASE_FAILURES.fetch_add(1, core::sync::atomic::Ordering::Relaxed) + 1;
    if n <= RELEASE_FAILURE_LOG_LIMIT {
        crate::kprintln!(
            "storage: DMA frame release after completion refused: {:?} (count={n})",
            e
        );
    }
}

/// Times [`DmaPool::quarantine_or_log`] found a request it could not put in
/// quarantine. 0 outside `dma.refusals_injectable`, which moves it once on
/// purpose; any other nonzero value means a frame the device may still own is
/// booked as `Submitted`, which is the state a later `mark_completed` binds
/// from -- so the refusal is a reuse hazard, not a reporting detail. The reason
/// is logged per refusal.
static QUARANTINE_FAILURES: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

/// Times [`DmaPool::abort_or_log`] could not take back a frame the session
/// never published. A refusal strands it outside the pool for the life of the
/// port.
static ABORT_FAILURES: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

/// [`DmaPool::quarantine_or_log`]'s refusal tally.
pub fn dma_quarantine_failures() -> u32 {
    QUARANTINE_FAILURES.load(core::sync::atomic::Ordering::Relaxed)
}

/// [`DmaPool::abort_or_log`]'s refusal tally.
pub fn dma_abort_failures() -> u32 {
    ABORT_FAILURES.load(core::sync::atomic::Ordering::Relaxed)
}

/// Every DMA-lifecycle cleanup refusal so far. Should stay 0.
///
/// This is the accessor a test or a status line reads; the per-class accessors
/// above are what a failure names.
pub fn dma_cleanup_failures() -> u32 {
    dma_release_failures() + dma_abort_failures() + dma_quarantine_failures()
}

fn note_quarantine_failure(e: PoolError) {
    let n = QUARANTINE_FAILURES.fetch_add(1, core::sync::atomic::Ordering::Relaxed) + 1;
    if n <= RELEASE_FAILURE_LOG_LIMIT {
        crate::kprintln!(
            "storage: DMA quarantine of an unowned request refused: {:?} (count={n})",
            e
        );
    }
}

fn note_abort_failure(e: PoolError) {
    let n = ABORT_FAILURES.fetch_add(1, core::sync::atomic::Ordering::Relaxed) + 1;
    if n <= RELEASE_FAILURE_LOG_LIMIT {
        crate::kprintln!(
            "storage: DMA abort of an unpublished frame refused: {:?} (count={n})",
            e
        );
    }
}

/// Payload frames for block requests, allocated once and recycled by handle.
pub struct DmaPool {
    state: DmaPoolState,
}

impl DmaPool {
    /// Allocate `count` single-page frames from the physical allocator for
    /// the port identified by `port_id` (e.g. the PCI segment of the device).
    ///
    /// Returns `None` if the allocator cannot satisfy the request; frames
    /// already taken stay allocated (they are pinned for the machine's life
    /// either way, so there is nothing to unwind).
    pub fn with_port(port_id: u64, count: usize) -> Option<Self> {
        let mut addresses = alloc::vec::Vec::with_capacity(count);
        for _ in 0..count {
            let f = crate::mm::alloc_frame_range(1)?;
            addresses.push(f.start);
        }
        Some(Self {
            state: DmaPoolState::with_port(port_id, addresses),
        })
    }

    /// Take one frame: `Free -> Reserved`.
    pub fn alloc(&mut self) -> Option<BufferHandle> {
        self.state.alloc()
    }

    /// Abort a reservation the session refused before publication:
    /// `Reserved -> Free`.
    pub fn abort(&mut self, handle: BufferHandle) -> Result<(), PoolError> {
        self.state.abort(handle)
    }

    /// Publish a Reserved frame to the device, binding the session's request
    /// id: `Reserved -> Submitted`.
    pub fn mark_submitted(&mut self, handle: BufferHandle, req: u64) -> Result<(), PoolError> {
        self.state.mark_submitted(handle, req)
    }

    /// Bind a completion to its submitted request: `Submitted -> Completed`.
    /// Returns the frame's current handle — the caller never synthesizes
    /// authority from the completion's raw address.
    pub fn mark_completed(&mut self, req: u64) -> Result<BufferHandle, PoolError> {
        self.state.mark_completed(req)
    }

    /// Quarantine a submitted request whose device ownership is unproven:
    /// `Submitted -> Quarantined`.
    pub fn quarantine(&mut self, req: u64) -> Result<(), PoolError> {
        self.state.quarantine(req)
    }

    /// Reset recovery: on an acknowledged successful reset, reclaim every
    /// Submitted/Quarantined frame (bumping generations so stale handles
    /// die). A failed reset recycles nothing. Returns the reclaim count.
    pub fn reclaim_after_reset(&mut self, ok: bool) -> usize {
        self.state.reclaim_after_reset(ok)
    }

    /// Release a Completed frame to the pool.
    ///
    /// `handle` must be the frame's current handle (port + generation) and
    /// `req` must be the request id the frame was completed under. A
    /// premature release — frame still Reserved or Submitted — fails with
    /// [`PoolError::InFlight`] and the frame stays unavailable.
    pub fn release(&mut self, handle: BufferHandle, req: u64) -> Result<(), PoolError> {
        self.state.release(handle, req)
    }

    /// [`release`](Self::release), but for a caller on an error/cleanup path
    /// that cannot itself propagate a failure (`adapter.rs`'s DeviceError and
    /// Reset arms release a frame it just marked Completed — the two calls
    /// are adjacent, so a failure here is unexpected, not routine). A bare
    /// `let _ =` on that release used to leave a stuck-Completed frame with
    /// no trace; this counts it and logs the first few.
    pub fn release_or_log(&mut self, handle: BufferHandle, req: u64) {
        if let Err(e) = self.release(handle, req) {
            note_release_failure(e);
        }
    }

    /// Quarantine `req`, and report it when the pool declines to.
    ///
    /// Register 1.30: the timeout, cancellation and spun-out paths all used to
    /// discard this `Result`. The call is the right one on every one of them;
    /// what was missing was the case where the pool refuses it, because the
    /// frame then stays `Submitted` with a device that may still write it, and
    /// a later `mark_completed` binds that same frame to a new request.
    pub fn quarantine_or_log(&mut self, req: u64) {
        if let Err(e) = self.quarantine(req) {
            note_quarantine_failure(e);
        }
    }

    /// Give an unpublished frame back to the pool, and report a refusal.
    ///
    /// Register 1.30: same shape as [`Self::quarantine_or_log`], for the paths
    /// where the session rejected the request before publication and the frame
    /// never reached the device.
    pub fn abort_or_log(&mut self, handle: BufferHandle) {
        if let Err(e) = self.abort(handle) {
            note_abort_failure(e);
        }
    }

    /// Convert a handle into the raw address token the transport needs.
    pub fn token(&self, handle: BufferHandle) -> DmaToken {
        DmaToken(handle.addr())
    }

    /// Bytes of a frame, for copying a completed read out.
    ///
    /// # Safety
    ///
    /// `handle` must be the frame's current handle and the frame must be
    /// Completed — the session reaped the completion, so the device has
    /// released the buffer and this is the only live reference. `len` is
    /// bounded by the frame size.
    pub unsafe fn bytes(&self, handle: BufferHandle, len: usize) -> Result<&[u8], PoolError> {
        self.state.validate_access(handle, len)?;
        Ok(core::slice::from_raw_parts(handle.addr() as *const u8, len))
    }

    /// Mutable bytes of a frame, for staging before submission.
    ///
    /// # Safety
    ///
    /// `handle` must be the frame's current handle and the frame must be
    /// Reserved — not yet published, so the device does not own it and this
    /// is the only live reference. `len` is bounded by the frame size.
    pub unsafe fn bytes_mut(
        &mut self,
        handle: BufferHandle,
        len: usize,
    ) -> Result<&mut [u8], PoolError> {
        self.state.validate_access(handle, len)?;
        Ok(core::slice::from_raw_parts_mut(
            handle.addr() as *mut u8,
            len,
        ))
    }

    /// Bytes in each frame. The hard ceiling on any one request's payload:
    /// a descriptor longer than this hands the device permission to write
    /// past the frame.
    pub fn frame_bytes(&self) -> u64 {
        FRAME_BYTES
    }

    /// Frames currently allocatable.
    pub fn available(&self) -> usize {
        self.state.available()
    }

    /// Frames this pool owns in total.
    pub fn capacity(&self) -> usize {
        self.state.capacity()
    }
}
