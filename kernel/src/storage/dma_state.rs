//! Pure lifecycle state machine for the DMA payload frame pool.
//!
//! `kernel/src/storage/dma.rs` wraps this with actual physical allocation.
//! Because this file has no `crate::` dependencies, `xtask` can compile and
//! unit-test the exact same logic off-target.
//!
//! ## Ownership model
//!
//! A frame walks the states [`FrameState`] names, and only along authorized
//! transitions:
//!
//! ```text
//! Free -> Reserved -> Submitted(request id) -> Completed -> Free
//!            |               |
//!            |               +-> Quarantined (timeout/cancel: device
//!            |                   ownership unproven) --acknowledged
//!            |                   reset--> Free
//!            +-> Free (submission rejected before publish)
//! ```
//!
//! A frame is identified by three things, and release/payload access must
//! bind all of them: the frame's **address**, the **generation** issued at
//! reservation, and the **port** the pool serves. A completion is bound to
//! the **request id** the session issued, not to an address: [`DmaPoolState::
//! mark_completed`] transitions exactly the frame whose submitted request
//! matches, and [`DmaPoolState::release`] succeeds only for a frame that is
//! Completed under the caller's handle, generation, port *and* request id.
//!
//! This closes the C5-review defect: at `0c88e4e` the pool tracked only a
//! `free` boolean, so a handle could be released while its request was still
//! submitted -- the classic premature DMA release -- and the frame became
//! immediately reusable while the device might still target it.
//!
//! Timeout or cancellation alone never proves the device is done: those
//! move the frame to [`FrameState::Quarantined`], and only a successfully
//! acknowledged reset reclaims it ([`DmaPoolState::reclaim_after_reset`]).

#![allow(dead_code)]

extern crate alloc;

use alloc::vec::Vec;

/// Size of one payload frame. A single 4 KiB page is the hard ceiling on any
/// one block request's payload.
pub const FRAME_BYTES: usize = 4096;

/// Generation 0 is reserved and is never issued as a live handle.
const FIRST_GENERATION: u64 = 1;

/// Lifecycle of one frame. Serialized in the kernel by the single-adapter
/// polling model; the state machine itself is pure and dependency-free.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameState {
    /// Owned by the pool, allocatable.
    Free,
    /// Checked out, not yet published to the device. Payload staging
    /// (poison, write staging) is allowed here.
    Reserved,
    /// Published; the device may read or write it at any time. No CPU
    /// payload access, no release.
    Submitted,
    /// The session reaped the completion for this frame's request. Payload
    /// reaping is allowed; release with the bound request id is allowed.
    Completed,
    /// Timeout or cancellation: the device's ownership is unproven. Only an
    /// acknowledged successful reset may reclaim it.
    Quarantined,
}

/// Opaque handle to one checked-out DMA frame.
///
/// Authority = address + generation + port. The port is baked in at
/// allocation; a handle issued by one port is meaningless to another.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BufferHandle {
    addr: u64,
    gen: u64,
    port: u64,
}

impl BufferHandle {
    /// Physical address of the frame this handle currently owns.
    pub fn addr(&self) -> u64 {
        self.addr
    }

    /// Port identity this handle was issued under.
    pub fn port(&self) -> u64 {
        self.port
    }

    /// Generation encoded in this handle. Test-only; outside tests the
    /// handle is meant to be opaque.
    #[cfg(test)]
    pub fn generation(&self) -> u64 {
        self.gen
    }

    /// Build a forged handle for adversarial tests. Not available to kernel
    /// callers.
    #[cfg(test)]
    pub fn new_for_test(addr: u64, gen: u64, port: u64) -> Self {
        Self { addr, gen, port }
    }
}

/// Why a handle or transition was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PoolError {
    /// The address does not belong to this pool (fabricated handle).
    InvalidAddress,
    /// The handle was issued for a different port.
    WrongPort,
    /// The frame exists but the handle's generation does not match the
    /// current allocation.
    StaleGeneration,
    /// The frame is already free; the same handle was released twice.
    DoubleFree,
    /// Release attempted while the frame is still Reserved or Submitted:
    /// a premature release (the C5-review defect).
    InFlight,
    /// Payload access attempted on a frame the device currently owns.
    DeviceOwned,
    /// Access or release attempted on a quarantined frame.
    Quarantined,
    /// Payload access was attempted on a frame that is currently free.
    AccessToFreeFrame,
    /// The requested access length exceeds a single frame.
    LenExceedsFrame,
    /// `mark_submitted` called on a frame that is not Reserved, or `abort`
    /// on a frame that is no longer Reserved.
    NotReserved,
    /// A completion or quarantine names a request this pool never submitted.
    UnknownRequest,
    /// Release without the completion binding: the frame is Completed under
    /// a different request id than the caller presented.
    NotCompleted,
}

struct Frame {
    addr: u64,
    gen: u64,
    state: FrameState,
    /// Request id while Submitted/Completed/Quarantined.
    req: Option<u64>,
}

/// In-memory state for a fixed set of pinned DMA frames serving one port.
pub struct DmaPoolState {
    port: u64,
    frames: Vec<Frame>,
    next_gen: u64,
}

impl DmaPoolState {
    /// Build a pool that owns exactly the supplied physical addresses, on
    /// the default port 0 (single-port tests and the pure state machine).
    pub fn new(addresses: Vec<u64>) -> Option<Self> {
        Self::with_port(0, addresses)
    }

    /// Build a pool bound to `port`; refuse if lifecycle records cannot be
    /// reserved. Consuming the supplied vector never frees physical frames.
    pub fn with_port(port: u64, addresses: Vec<u64>) -> Option<Self> {
        let mut addresses = addresses.into_iter();
        Self::from_allocator(port, addresses.len(), || addresses.next())
    }

    /// Reserve every record before asking the allocator for any pinned frame.
    /// If the allocator later refuses, earlier physical allocations remain
    /// pinned, matching the kernel pool's boot-lifetime ownership policy.
    pub fn from_allocator(
        port: u64,
        count: usize,
        mut allocate: impl FnMut() -> Option<u64>,
    ) -> Option<Self> {
        let mut frames = Vec::new();
        frames.try_reserve_exact(count).ok()?;
        for _ in 0..count {
            frames.push(Frame {
                addr: allocate()?,
                gen: FIRST_GENERATION,
                state: FrameState::Free,
                req: None,
            });
        }
        Some(Self {
            port,
            frames,
            next_gen: FIRST_GENERATION + 1,
        })
    }

    /// Port identity this pool serves.
    pub fn port(&self) -> u64 {
        self.port
    }

    /// Total frames owned by the pool.
    pub fn capacity(&self) -> usize {
        self.frames.len()
    }

    /// Frames currently allocatable.
    pub fn available(&self) -> usize {
        self.frames
            .iter()
            .filter(|f| f.state == FrameState::Free)
            .count()
    }

    /// Frames checked out in any form (Reserved, Submitted, Completed,
    /// Quarantined).
    pub fn in_flight(&self) -> usize {
        self.capacity() - self.available()
    }

    /// Check out one free frame: `Free -> Reserved`, issuing a fresh
    /// generation. The returned handle carries this pool's port identity.
    pub fn alloc(&mut self) -> Option<BufferHandle> {
        if self.next_gen == u64::MAX {
            // Refuse to allocate a generation that cannot be distinguished
            // from the reserved invalid value.
            return None;
        }
        let frame = self
            .frames
            .iter_mut()
            .find(|f| f.state == FrameState::Free)?;
        frame.state = FrameState::Reserved;
        frame.req = None;
        frame.gen = self.next_gen;
        self.next_gen = self.next_gen.wrapping_add(1);
        if self.next_gen == 0 {
            // Skip the reserved generation.
            self.next_gen = FIRST_GENERATION;
        }
        Some(BufferHandle {
            addr: frame.addr,
            gen: frame.gen,
            port: self.port,
        })
    }

    /// Return a Reserved frame to the pool because the session refused the
    /// submission before it was published. `Reserved -> Free` only.
    pub fn abort(&mut self, handle: BufferHandle) -> Result<(), PoolError> {
        let frame = self.find_mut(&handle)?;
        if frame.state != FrameState::Reserved {
            return Err(PoolError::NotReserved);
        }
        frame.state = FrameState::Free;
        frame.req = None;
        Ok(())
    }

    /// Publish a Reserved frame to the device: `Reserved -> Submitted`,
    /// binding the session's request id.
    pub fn mark_submitted(&mut self, handle: BufferHandle, req: u64) -> Result<(), PoolError> {
        let frame = self.find_mut(&handle)?;
        if frame.state != FrameState::Reserved {
            return Err(PoolError::NotReserved);
        }
        frame.state = FrameState::Submitted;
        frame.req = Some(req);
        Ok(())
    }

    /// Bind a completion to its submitted request: `Submitted -> Completed`
    /// for exactly the frame whose request id matches. Returns the current
    /// handle so the caller never has to synthesize authority from the
    /// completion's raw address.
    pub fn mark_completed(&mut self, req: u64) -> Result<BufferHandle, PoolError> {
        // Duplicate completions are rejected, not idempotent: exactly one
        // completion may reclaim a frame.
        if self
            .frames
            .iter()
            .any(|f| f.req == Some(req) && f.state == FrameState::Completed)
        {
            return Err(PoolError::UnknownRequest);
        }
        let frame = self
            .frames
            .iter_mut()
            .find(|f| f.req == Some(req) && f.state == FrameState::Submitted)
            .ok_or(PoolError::UnknownRequest)?;
        frame.state = FrameState::Completed;
        Ok(BufferHandle {
            addr: frame.addr,
            gen: frame.gen,
            port: self.port,
        })
    }

    /// Quarantine a submitted request whose device ownership is unproven
    /// (timeout, cancellation, wedged ring). `Submitted -> Quarantined`.
    pub fn quarantine(&mut self, req: u64) -> Result<(), PoolError> {
        let frame = self
            .frames
            .iter_mut()
            .find(|f| f.req == Some(req) && f.state == FrameState::Submitted)
            .ok_or(PoolError::UnknownRequest)?;
        frame.state = FrameState::Quarantined;
        Ok(())
    }

    /// Reset recovery. On an **acknowledged successful** reset the device
    /// has provably let go of every buffer: Submitted and Quarantined frames
    /// return to Free and their generations are bumped so stale handles die.
    /// A **failed** reset recycles nothing.
    pub fn reclaim_after_reset(&mut self, ok: bool) -> usize {
        if !ok {
            return 0;
        }
        let mut n = 0;
        for f in self.frames.iter_mut() {
            if matches!(f.state, FrameState::Submitted | FrameState::Quarantined) {
                f.state = FrameState::Free;
                f.req = None;
                // Fresh generation: any handle referencing the old allocation
                // is stale from this moment.
                f.gen = self.next_gen;
                self.next_gen = self.next_gen.wrapping_add(1);
                if self.next_gen == 0 {
                    self.next_gen = FIRST_GENERATION;
                }
                n += 1;
            }
        }
        n
    }

    /// Release a Completed frame to the pool.
    ///
    /// Every axis of authority is checked: the handle must come from this
    /// port, carry the frame's current generation, and the caller must
    /// present the request id the frame was completed under. A premature
    /// release (frame still Reserved/Submitted) fails with
    /// [`PoolError::InFlight`] and the frame stays unavailable.
    pub fn release(&mut self, handle: BufferHandle, req: u64) -> Result<(), PoolError> {
        if handle.port != self.port {
            return Err(PoolError::WrongPort);
        }
        let frame = self
            .frames
            .iter_mut()
            .find(|f| f.addr == handle.addr)
            .ok_or(PoolError::InvalidAddress)?;
        if frame.gen != handle.gen {
            return Err(PoolError::StaleGeneration);
        }
        match frame.state {
            FrameState::Reserved | FrameState::Submitted => Err(PoolError::InFlight),
            FrameState::Quarantined => Err(PoolError::Quarantined),
            FrameState::Free => Err(PoolError::DoubleFree),
            FrameState::Completed => {
                if frame.req != Some(req) {
                    return Err(PoolError::NotCompleted);
                }
                frame.state = FrameState::Free;
                frame.req = None;
                Ok(())
            }
        }
    }

    /// Validate payload access through `handle` and return the frame's index.
    ///
    /// Allowed only while Reserved (staging before publish) or Completed
    /// (reaping after the session reaped the completion). A Submitted frame
    /// is device-owned; a Quarantined frame has unproven ownership; a Free
    /// frame is not checked out at all. `len` is bounded by the frame size.
    pub fn validate_access(&self, handle: BufferHandle, len: usize) -> Result<usize, PoolError> {
        if len > FRAME_BYTES {
            return Err(PoolError::LenExceedsFrame);
        }
        if handle.port != self.port {
            return Err(PoolError::WrongPort);
        }
        let (idx, frame) = self
            .frames
            .iter()
            .enumerate()
            .find(|(_, f)| f.addr == handle.addr)
            .ok_or(PoolError::InvalidAddress)?;
        if frame.gen != handle.gen {
            return Err(PoolError::StaleGeneration);
        }
        match frame.state {
            FrameState::Reserved | FrameState::Completed => Ok(idx),
            FrameState::Submitted => Err(PoolError::DeviceOwned),
            FrameState::Quarantined => Err(PoolError::Quarantined),
            FrameState::Free => Err(PoolError::AccessToFreeFrame),
        }
    }

    /// Current state of the frame at `addr`, for diagnostics and tests.
    pub fn state_of(&self, addr: u64) -> Option<FrameState> {
        self.frames.iter().find(|f| f.addr == addr).map(|f| f.state)
    }

    fn find_mut(&mut self, handle: &BufferHandle) -> Result<&mut Frame, PoolError> {
        if handle.port != self.port {
            return Err(PoolError::WrongPort);
        }
        let frame = self
            .frames
            .iter_mut()
            .find(|f| f.addr == handle.addr)
            .ok_or(PoolError::InvalidAddress)?;
        if frame.gen != handle.gen {
            return Err(PoolError::StaleGeneration);
        }
        Ok(frame)
    }
}

#[cfg(test)]
impl DmaPoolState {
    /// Force the next issued generation. Exposed only for adversarial tests
    /// that need to exercise the rollover guard.
    pub fn force_next_gen(&mut self, gen: u64) {
        self.next_gen = gen;
    }
}
