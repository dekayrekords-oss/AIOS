//! Kind 3: zero-copy frame pool (`docs/ROBOTICS_BUS_SPEC.md` §4.3).
//!
//! A pool region holds fixed-size frames and publisher-owned per-buffer
//! metadata.  A separate reliable Kind 2 region carries 16-byte descriptors,
//! and a tail region records which descriptor the single consumer has
//! released.  The frame payload is never copied by either side: a writer fills
//! it through [`FrameWrite::payload_mut`], and a reader uses
//! [`FrameRead::payload`] in place.
//!
//! Reclamation is deliberately publisher-owned.  `refs` counts descriptors in
//! the published ring window, not consumers.  A reader keeps its descriptor in
//! that window until its [`FrameRead`] is released, so the publisher cannot
//! recycle the frame while the reader can reach it.  A consumer therefore
//! cannot leak an atomic reference that the publisher waits on; a crashed
//! consumer leaves a reliable ring full until its private ring is reclaimed by
//! the registry, as §4.2 specifies.

use core::sync::atomic::{fence, AtomicU32, Ordering};

use crate::header::{
    Error, Kind, Layout, Region, SampleInfo, SampleWrite, SlotRead, State, TailRegion, WaitResult,
    FLAG_LOSSY, POOL_GENERATION_OFFSET, POOL_META_BYTES, POOL_META_OFFSET, POOL_REFS_OFFSET,
    POOL_STATE_FREE, POOL_STATE_OFFSET, POOL_STATE_PUBLISHED, POOL_STATE_WRITING, SAMPLE_HEADER,
};
use crate::platform;

/// Descriptors are exactly 16 bytes: index, generation, length, flags.
pub const DESCRIPTOR_BYTES: usize = 16;
/// A descriptor occupies the payload of one ordinary 32-byte sample header.
pub const DESCRIPTOR_SLOT_SIZE: usize = SAMPLE_HEADER + DESCRIPTOR_BYTES;
/// Generation zero is reserved so a cleared slot cannot look valid.
pub const MIN_GENERATION: u32 = 1;

/// The 16-byte descriptor payload (§4.3).  `flags` is reserved and must be 0.
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Descriptor {
    pub index: u32,
    pub generation: u32,
    pub len: u32,
    pub flags: u32,
}

const _: () = assert!(core::mem::size_of::<Descriptor>() == DESCRIPTOR_BYTES);

impl Descriptor {
    pub(crate) fn to_bytes(self) -> [u8; DESCRIPTOR_BYTES] {
        let mut out = [0u8; DESCRIPTOR_BYTES];
        out[0..4].copy_from_slice(&self.index.to_le_bytes());
        out[4..8].copy_from_slice(&self.generation.to_le_bytes());
        out[8..12].copy_from_slice(&self.len.to_le_bytes());
        out[12..16].copy_from_slice(&self.flags.to_le_bytes());
        out
    }

    fn from_bytes(bytes: &[u8]) -> Result<Self, Error> {
        if bytes.len() != DESCRIPTOR_BYTES {
            return Err(Error::Corrupt);
        }
        let descriptor = Descriptor {
            index: u32::from_le_bytes(bytes[0..4].try_into().unwrap()),
            generation: u32::from_le_bytes(bytes[4..8].try_into().unwrap()),
            len: u32::from_le_bytes(bytes[8..12].try_into().unwrap()),
            flags: u32::from_le_bytes(bytes[12..16].try_into().unwrap()),
        };
        if descriptor.flags != 0 || descriptor.generation < MIN_GENERATION {
            return Err(Error::Corrupt);
        }
        Ok(descriptor)
    }
}

/// A descriptor together with its ordinary sample-header metadata.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FrameInfo {
    pub sample: SampleInfo,
    pub index: u32,
    pub generation: u32,
}

/// A checkout that has made the §7 age decision.  Stale frames are released
/// without exposing their payload, so the caller must choose its fallback.
pub enum CheckedFrame<'a> {
    Fresh(FrameRead<'a>),
    Stale { info: FrameInfo, age_ns: u64 },
}

/// Kind 3 publisher.  The descriptor ring must be reliable: overwriting a
/// descriptor while a reader can still hold it would permit premature frame
/// reuse.  Lossy frame delivery needs a separate per-subscriber protocol.
pub struct Publisher {
    pool: Region,
    descriptors: Region,
    tail: TailRegion,
    /// Descriptors whose reference counts have already been retired.
    reclaimed_tail: u64,
}

impl Publisher {
    /// Take exclusive ownership of the three views.
    ///
    /// # Safety
    ///
    /// No other live publisher or writer may access these mappings.  `Region`
    /// and `TailRegion` are copyable views, so constructing a second publisher
    /// over the same bytes would violate the single-writer precondition and
    /// could alias a live [`FrameWrite`].
    pub unsafe fn new(pool: Region, descriptors: Region, tail: TailRegion) -> Result<Self, Error> {
        if pool.layout().kind != Kind::Pool {
            return Err(Error::KindMismatch);
        }
        if descriptors.layout().kind != Kind::Ring {
            return Err(Error::KindMismatch);
        }
        if descriptors.layout().flags & FLAG_LOSSY != 0
            || descriptors.layout().slot_size as usize != DESCRIPTOR_SLOT_SIZE
        {
            return Err(Error::Corrupt);
        }
        if descriptors.layout().schema_id != pool.layout().schema_id
            || descriptors.layout().schema_version != pool.layout().schema_version
        {
            return Err(Error::SchemaMismatch);
        }
        let mut publisher = Publisher {
            pool,
            descriptors,
            tail,
            reclaimed_tail: tail.tail(),
        };
        // A previous writer may have died after reserving a frame but before
        // publishing its descriptor.  Rebuild metadata against the only
        // authority readers can observe: the published descriptor window.
        // This is O(pool size * in-flight descriptors), runs only at open, and
        // keeps the allocation-free acquire path incremental.
        publisher.reconcile()?;
        Ok(publisher)
    }

    pub fn pool(&self) -> &Region {
        &self.pool
    }

    pub fn descriptors(&self) -> &Region {
        &self.descriptors
    }

    /// Read-only diagnostics; callers cannot advance the consumer tail while
    /// a frame lease is live.
    pub fn tail(&self) -> u64 {
        self.tail.tail()
    }

    pub fn layout(&self) -> Layout {
        self.pool.layout()
    }

    pub fn frame_capacity(&self) -> usize {
        self.pool.layout().payload_capacity()
    }

    pub fn descriptor_capacity(&self) -> u64 {
        self.descriptors.layout().slot_count as u64
    }

    #[inline]
    fn meta(&self, index: u32) -> *mut u8 {
        debug_assert!(index < self.pool.layout().slot_count);
        unsafe {
            self.pool
                .base()
                .add(POOL_META_OFFSET + index as usize * POOL_META_BYTES)
        }
    }

    #[inline]
    fn atomic_u32(&self, index: u32, offset: usize) -> &AtomicU32 {
        // Safety: layout validation proves the metadata table is mapped and
        // naturally aligned; `meta` bounds-checks the index in debug builds and
        // every caller derives it from a validated descriptor or slot scan.
        unsafe { &*(self.meta(index).add(offset) as *const AtomicU32) }
    }

    fn refs(&self, index: u32) -> u32 {
        self.atomic_u32(index, POOL_REFS_OFFSET)
            .load(Ordering::Acquire)
    }

    fn generation(&self, index: u32) -> u32 {
        self.atomic_u32(index, POOL_GENERATION_OFFSET)
            .load(Ordering::Acquire)
    }

    fn state(&self, index: u32) -> u32 {
        self.atomic_u32(index, POOL_STATE_OFFSET)
            .load(Ordering::Acquire)
    }

    fn set_refs(&self, index: u32, refs: u32) {
        self.atomic_u32(index, POOL_REFS_OFFSET)
            .store(refs, Ordering::Release);
    }

    fn set_state(&self, index: u32, state: u32) {
        self.atomic_u32(index, POOL_STATE_OFFSET)
            .store(state, Ordering::Release);
    }

    fn read_descriptor(&self, seq: u64) -> Result<Descriptor, Error> {
        if seq == 0 {
            return Err(Error::Corrupt);
        }
        let capacity = self.descriptor_capacity();
        let index = ((seq - 1) & (capacity - 1)) as u32;
        let mut bytes = [0u8; DESCRIPTOR_BYTES];
        match self.descriptors.read_slot(index, &mut bytes)? {
            SlotRead::Empty => Err(Error::Corrupt),
            SlotRead::Torn => Err(Error::Corrupt),
            SlotRead::Sample(info) if info.seq == seq && info.len == DESCRIPTOR_BYTES => {
                Descriptor::from_bytes(&bytes)
            }
            SlotRead::Sample(_) => Err(Error::Corrupt),
        }
    }

    fn validate_descriptor(
        &self,
        seq: u64,
        descriptor: Descriptor,
        min_exclusive: u64,
        max_inclusive: u64,
    ) -> Result<(), Error> {
        if descriptor.index >= self.pool.layout().slot_count
            || descriptor.len > self.frame_capacity() as u32
        {
            return Err(Error::Corrupt);
        }
        if seq <= min_exclusive || seq > max_inclusive {
            return Err(Error::Corrupt);
        }
        if self.generation(descriptor.index) != descriptor.generation {
            return Err(Error::Corrupt);
        }
        Ok(())
    }

    /// Rebuild metadata after (re)opening a publisher.  No allocation is used;
    /// this deliberately runs only at open, not on the publish path.
    fn reconcile(&mut self) -> Result<(), Error> {
        let capacity = self.descriptor_capacity();
        let head = self.descriptors.head();
        let tail = self.tail.tail();
        if tail > head || head - tail > capacity {
            return Err(Error::Corrupt);
        }
        let in_flight = head - tail;
        for index in 0..self.pool.layout().slot_count {
            let mut count = 0u32;
            for offset in 1..=in_flight {
                let seq = tail + offset;
                let descriptor = self.read_descriptor(seq)?;
                self.validate_descriptor(seq, descriptor, tail, head)?;
                if descriptor.index == index {
                    count = count.checked_add(1).ok_or(Error::Corrupt)?;
                }
            }
            if count == 0 {
                // Also recovers a WRITING reservation left by a dead writer.
                self.set_state(index, POOL_STATE_FREE);
                self.set_refs(index, 0);
            } else {
                self.set_state(index, POOL_STATE_PUBLISHED);
                self.set_refs(index, count);
            }
        }
        self.reclaimed_tail = tail;
        Ok(())
    }

    /// Retire descriptors released since the last call and recycle frames no
    /// published descriptor can reach.  The tail advances only after a reader
    /// has finished with its frame, so the release-to-reclaim ordering makes
    /// reuse safe without a lock or a consumer-owned reference.
    pub fn reclaim(&mut self) -> Result<(), Error> {
        if self.pool.state() == State::Closed as u32
            || self.descriptors.state() == State::Closed as u32
        {
            return Err(Error::Closed);
        }
        let capacity = self.descriptor_capacity();
        let head = self.descriptors.head();
        let tail = self.tail.tail();
        if tail > head || head - tail > capacity || tail < self.reclaimed_tail {
            return Err(Error::Corrupt);
        }
        let start_tail = self.reclaimed_tail;
        let retired = tail - start_tail;
        for offset in 1..=retired {
            let seq = start_tail + offset;
            let descriptor = self.read_descriptor(seq)?;
            self.validate_descriptor(seq, descriptor, start_tail, tail)?;
            let refs = self.refs(descriptor.index);
            if refs == 0 {
                return Err(Error::Corrupt);
            }
            let refs = refs - 1;
            self.set_refs(descriptor.index, refs);
            if refs == 0 {
                self.set_state(descriptor.index, POOL_STATE_FREE);
            }
            self.reclaimed_tail = seq;
        }
        Ok(())
    }

    /// Reserve a free frame.  No frame bytes are copied until the caller fills
    /// the returned mutable view.  The reservation cannot be published twice.
    pub fn acquire(&mut self) -> Result<FrameWrite<'_>, Error> {
        self.reclaim()?;
        let mut plan = ReservationPlan::new(self.pool)?;
        while plan.step()? {}
        let (index, generation) = (plan.index, plan.generation);
        fence(Ordering::Release);
        Ok(FrameWrite {
            publisher: self,
            index,
            generation,
        })
    }

    /// Mark both regions closed.  Already-published descriptors and frames
    /// stay readable; no new frame can be acquired.
    pub fn close(&mut self) {
        self.descriptors.close();
        self.pool.close();
    }

    pub fn is_closed(&self) -> bool {
        self.pool.state() == State::Closed as u32
            || self.descriptors.state() == State::Closed as u32
    }
}

impl Drop for Publisher {
    fn drop(&mut self) {
        self.close();
    }
}

/// Production reservation plan used by the host writer-death model.
pub(crate) struct ReservationPlan {
    pool: Region,
    pub(crate) index: u32,
    pub(crate) generation: u32,
    next: u8,
}

impl ReservationPlan {
    pub(crate) fn new(pool: Region) -> Result<Self, Error> {
        for index in 0..pool.layout().slot_count {
            let state = unsafe {
                &*(pool
                    .base()
                    .add(POOL_META_OFFSET + index as usize * POOL_META_BYTES + POOL_STATE_OFFSET)
                    as *const AtomicU32)
            }
            .load(Ordering::Acquire);
            if state != POOL_STATE_FREE {
                continue;
            }
            let generation = unsafe {
                &*(pool.base().add(
                    POOL_META_OFFSET + index as usize * POOL_META_BYTES + POOL_GENERATION_OFFSET,
                ) as *const AtomicU32)
            }
            .load(Ordering::Acquire)
            .wrapping_add(1);
            return Ok(ReservationPlan {
                pool,
                index,
                generation: if generation == 0 { 1 } else { generation },
                next: 0,
            });
        }
        Err(Error::Full)
    }

    pub(crate) fn step(&mut self) -> Result<bool, Error> {
        let meta = unsafe {
            self.pool
                .base()
                .add(POOL_META_OFFSET + self.index as usize * POOL_META_BYTES)
        };
        unsafe {
            match self.next {
                0 => {
                    (&*(meta.add(POOL_STATE_OFFSET) as *const AtomicU32))
                        .compare_exchange(
                            POOL_STATE_FREE,
                            POOL_STATE_WRITING,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        )
                        .map_err(|_| Error::Corrupt)?;
                }
                1 => (&*(meta.add(POOL_GENERATION_OFFSET) as *const AtomicU32))
                    .store(self.generation, Ordering::Release),
                2 => {
                    (&*(meta.add(POOL_REFS_OFFSET) as *const AtomicU32))
                        .store(1, Ordering::Release);
                    self.next = 3;
                    return Ok(false);
                }
                _ => return Ok(false),
            }
        }
        self.next += 1;
        Ok(true)
    }
}

/// One checked frame-byte store, shared by the public writer and host models.
///
/// # Safety
///
/// `pool` must be a live, valid pool mapping.  The caller must own the exclusive
/// writer reservation for `index` and `generation`.
pub(crate) unsafe fn write_frame_byte(
    pool: Region,
    index: u32,
    generation: u32,
    offset: usize,
    byte: u8,
) -> Result<(), Error> {
    if index >= pool.layout().slot_count || offset >= pool.layout().payload_capacity() {
        return Err(Error::PayloadTooLarge);
    }
    let meta = unsafe {
        pool.base()
            .add(POOL_META_OFFSET + index as usize * POOL_META_BYTES)
    };
    let current_generation = unsafe {
        (&*(meta.add(POOL_GENERATION_OFFSET) as *const AtomicU32)).load(Ordering::Acquire)
    };
    let state =
        unsafe { (&*(meta.add(POOL_STATE_OFFSET) as *const AtomicU32)).load(Ordering::Acquire) };
    if current_generation != generation || state != POOL_STATE_WRITING {
        return Err(Error::Corrupt);
    }
    let slot = pool.sample(index);
    if slot.is_null() {
        return Err(Error::Corrupt);
    }
    unsafe { core::ptr::write_volatile(slot.add(offset), byte) };
    Ok(())
}

/// A reserved frame filled directly in shared memory.
pub struct FrameWrite<'a> {
    publisher: &'a mut Publisher,
    index: u32,
    generation: u32,
}

impl<'a> FrameWrite<'a> {
    pub fn index(&self) -> u32 {
        self.index
    }

    pub fn generation(&self) -> u32 {
        self.generation
    }

    pub fn capacity(&self) -> usize {
        self.publisher.frame_capacity()
    }

    /// The frame bytes in the shared mapping.  This pointer is also the pointer
    /// a subscriber receives: publishing copies only the 16-byte descriptor.
    pub fn payload_mut(&mut self) -> &mut [u8] {
        let base = self.publisher.pool.sample(self.index);
        // Safety: the frame is reserved WRITING, its generation is not in any
        // published descriptor, and the mutable borrow prevents another writer
        // operation on this publisher until this lease is published or dropped.
        unsafe { core::slice::from_raw_parts_mut(base, self.publisher.frame_capacity()) }
    }

    /// Convenience for callers that already have bytes; the hand-off to the
    /// subscriber remains zero-copy.
    pub fn write(&mut self, payload: &[u8]) -> Result<(), Error> {
        if payload.len() > self.capacity() {
            return Err(Error::PayloadTooLarge);
        }
        self.payload_mut()[..payload.len()].copy_from_slice(payload);
        Ok(())
    }

    /// Checked single-byte writer used by the host small-step models.
    pub fn write_byte(&mut self, index: usize, byte: u8) -> Result<(), Error> {
        // Safety: this lease owns the WRITING reservation and matching generation.
        unsafe {
            write_frame_byte(
                self.publisher.pool,
                self.index,
                self.generation,
                index,
                byte,
            )
        }
    }

    /// Publish a descriptor for the first `len` bytes of this frame.
    pub fn publish(self, len: usize, stamp_ns: u64, trace_id: u64) -> Result<FrameInfo, Error> {
        let descriptor = Descriptor {
            index: self.index,
            generation: self.generation,
            len: len as u32,
            flags: 0,
        };
        let bytes = descriptor.to_bytes();
        let mut plan = PublishPlan::new(
            self.publisher.pool,
            self.publisher.descriptors,
            self.publisher.tail,
            self.index,
            self.generation,
            len,
            stamp_ns,
            trace_id,
            &bytes,
        )?;
        while plan.step()? {}
        Ok(plan.info())
    }
}

/// Production descriptor-publication plan.  The host model executes these
/// exact stores, including all 16 individual descriptor-byte stores.
pub(crate) struct PublishPlan<'a> {
    pool: Region,
    descriptors: Region,
    tail: TailRegion,
    index: u32,
    generation: u32,
    len: usize,
    stamp_ns: u64,
    trace_id: u64,
    seq: u64,
    sample: SampleWrite<'a>,
    next: u8,
}

impl<'a> PublishPlan<'a> {
    #[allow(clippy::too_many_arguments)] // one explicit wire-level publish spec
    pub(crate) fn new(
        pool: Region,
        descriptors: Region,
        tail: TailRegion,
        index: u32,
        generation: u32,
        len: usize,
        stamp_ns: u64,
        trace_id: u64,
        descriptor_bytes: &'a [u8],
    ) -> Result<Self, Error> {
        if len > pool.layout().payload_capacity() {
            return Err(Error::PayloadTooLarge);
        }
        let capacity = descriptors.layout().slot_count as u64;
        let head = descriptors.head();
        if tail.tail() > head || head.wrapping_sub(tail.tail()) >= capacity {
            return Err(Error::Full);
        }
        let seq = head.wrapping_add(1);
        let sample = SampleWrite::new(
            descriptors,
            (head & (capacity - 1)) as u32,
            seq,
            stamp_ns,
            0,
            trace_id,
            descriptor_bytes,
        )?;
        Ok(PublishPlan {
            pool,
            descriptors,
            tail,
            index,
            generation,
            len,
            stamp_ns,
            trace_id,
            seq,
            sample,
            next: 0,
        })
    }

    pub(crate) fn step(&mut self) -> Result<bool, Error> {
        match self.next {
            0 => {
                if self.sample.step()? {
                    return Ok(true);
                }
                self.next = 1;
                Ok(true)
            }
            1 => {
                // Metadata is complete before the head makes the descriptor
                // reachable, so death after publication still passes the
                // subscriber's PUBLISHED-state check.
                let meta = unsafe {
                    self.pool
                        .base()
                        .add(POOL_META_OFFSET + self.index as usize * POOL_META_BYTES)
                };
                unsafe { &*(meta.add(POOL_STATE_OFFSET) as *const AtomicU32) }
                    .store(POOL_STATE_PUBLISHED, Ordering::Release);
                self.next = 2;
                Ok(true)
            }
            2 => {
                let meta = unsafe {
                    self.pool
                        .base()
                        .add(POOL_META_OFFSET + self.index as usize * POOL_META_BYTES)
                };
                unsafe { &*(meta.add(POOL_REFS_OFFSET) as *const AtomicU32) }
                    .store(1, Ordering::Release);
                self.next = 3;
                Ok(true)
            }
            3 => {
                // Release publishes the filled frame, descriptor and metadata.
                self.descriptors.set_head(self.seq);
                self.next = 4;
                Ok(true)
            }
            4 => {
                self.descriptors.bump_notify();
                self.next = 5;
                Ok(true)
            }
            5 => {
                if self.tail.subscriber_waiters() != 0 {
                    platform::wake_word(self.descriptors.notify_addr(), u64::MAX);
                }
                self.next = 6;
                Ok(false)
            }
            _ => Ok(false),
        }
    }

    #[cfg(test)]
    pub(crate) fn sample_complete(&self) -> bool {
        self.next >= 1
    }

    pub(crate) fn info(&self) -> FrameInfo {
        FrameInfo {
            sample: SampleInfo {
                seq: self.seq,
                stamp_ns: self.stamp_ns,
                len: self.len,
                flags: 0,
                trace_id: self.trace_id,
            },
            index: self.index,
            generation: self.generation,
        }
    }
}

impl Drop for FrameWrite<'_> {
    fn drop(&mut self) {
        // An abandoned reservation has no descriptor and is safe to recycle.
        // `reclaim` will clear it on the next acquire or publisher restart.
        if self.publisher.state(self.index) == POOL_STATE_WRITING {
            self.publisher.set_refs(self.index, 0);
            self.publisher.set_state(self.index, POOL_STATE_FREE);
        }
    }
}

/// Kind 3 reader.  Its pool and descriptor mappings are read-only; only the
/// separate tail mapping is read-write.
pub struct Subscriber {
    pool: Region,
    descriptors: Region,
    tail: TailRegion,
}

impl Subscriber {
    /// Take exclusive ownership of the consumer tail.
    ///
    /// # Safety
    ///
    /// No other live subscriber may advance this tail.  A second subscriber
    /// over the same copyable views could release a descriptor while a
    /// [`FrameRead`] still borrows its frame.
    pub unsafe fn new(pool: Region, descriptors: Region, tail: TailRegion) -> Result<Self, Error> {
        if pool.layout().kind != Kind::Pool {
            return Err(Error::KindMismatch);
        }
        if descriptors.layout().kind != Kind::Ring {
            return Err(Error::KindMismatch);
        }
        if descriptors.layout().flags & FLAG_LOSSY != 0
            || descriptors.layout().slot_size as usize != DESCRIPTOR_SLOT_SIZE
        {
            return Err(Error::Corrupt);
        }
        if descriptors.layout().schema_id != pool.layout().schema_id
            || descriptors.layout().schema_version != pool.layout().schema_version
        {
            return Err(Error::SchemaMismatch);
        }
        // Exclusive ownership has transferred to this consumer; a count left
        // by a killed predecessor must not force spurious wake syscalls.
        tail.reset_subscriber_waiters();
        Ok(Subscriber {
            pool,
            descriptors,
            tail,
        })
    }

    pub fn pool(&self) -> &Region {
        &self.pool
    }

    pub fn descriptors(&self) -> &Region {
        &self.descriptors
    }

    /// Read-only diagnostics; callers cannot advance the consumer tail while
    /// a frame lease is live.
    pub fn tail(&self) -> u64 {
        self.tail.tail()
    }

    pub fn subscriber_waiters(&self) -> u32 {
        self.tail.subscriber_waiters()
    }

    pub fn layout(&self) -> Layout {
        self.pool.layout()
    }

    fn meta_atomic(&self, index: u32, offset: usize) -> &AtomicU32 {
        debug_assert!(index < self.pool.layout().slot_count);
        unsafe {
            &*(self
                .pool
                .base()
                .add(POOL_META_OFFSET + index as usize * POOL_META_BYTES + offset)
                as *const AtomicU32)
        }
    }

    /// Check out the next descriptor without copying its frame.  The returned
    /// lease keeps the descriptor unreclaimed until it is released or dropped.
    pub fn checkout(&mut self) -> Result<Option<FrameRead<'_>>, Error> {
        let capacity = self.descriptors.layout().slot_count as u64;
        let head = self.descriptors.head();
        let tail = self.tail.tail();
        if tail > head || head.wrapping_sub(tail) > capacity {
            return Err(Error::Corrupt);
        }
        if head == tail {
            return Ok(None);
        }
        let expected = tail.wrapping_add(1);
        let index = (tail & (capacity - 1)) as u32;
        let mut bytes = [0u8; DESCRIPTOR_BYTES];
        let mut sample = match self.descriptors.read_slot(index, &mut bytes)? {
            SlotRead::Empty => return Err(Error::Corrupt),
            SlotRead::Torn => return Err(Error::Corrupt),
            SlotRead::Sample(sample) => sample,
        };
        if sample.seq != expected || sample.flags != 0 || sample.len != DESCRIPTOR_BYTES {
            return Err(Error::Corrupt);
        }
        let descriptor = Descriptor::from_bytes(&bytes)?;
        if descriptor.index >= self.pool.layout().slot_count
            || descriptor.len > self.pool.layout().payload_capacity() as u32
        {
            return Err(Error::Corrupt);
        }
        // `read_slot` reports the 16-byte descriptor payload length; the
        // caller-visible frame length is carried inside the descriptor.
        sample.len = descriptor.len as usize;
        let generation = self
            .meta_atomic(descriptor.index, POOL_GENERATION_OFFSET)
            .load(Ordering::Acquire);
        let refs = self
            .meta_atomic(descriptor.index, POOL_REFS_OFFSET)
            .load(Ordering::Acquire);
        let state = self
            .meta_atomic(descriptor.index, POOL_STATE_OFFSET)
            .load(Ordering::Acquire);
        if generation != descriptor.generation || refs == 0 || state != POOL_STATE_PUBLISHED {
            return Err(Error::Corrupt);
        }
        // A second generation load closes the validation window.  The reliable
        // descriptor ring prevents reuse while this lease exists, but retaining
        // the check makes hostile/corrupt metadata fail closed (§7).
        let generation_after = self
            .meta_atomic(descriptor.index, POOL_GENERATION_OFFSET)
            .load(Ordering::Acquire);
        if generation_after != descriptor.generation {
            return Err(Error::Corrupt);
        }
        Ok(Some(FrameRead {
            subscriber: self,
            info: FrameInfo {
                sample,
                index: descriptor.index,
                generation: descriptor.generation,
            },
            released: core::cell::Cell::new(false),
        }))
    }

    /// Check out a frame and make the required freshness decision.  A stale
    /// frame is released immediately and its payload is not exposed.
    pub fn checkout_at(&mut self, now_ns: u64) -> Result<Option<CheckedFrame<'_>>, Error> {
        let max_age = self.pool.layout().max_age_ns;
        let Some(frame) = self.checkout()? else {
            return Ok(None);
        };
        let age_ns = frame.age_ns(now_ns);
        if max_age != 0 && age_ns > max_age {
            let info = frame.info;
            frame.checked_release()?;
            Ok(Some(CheckedFrame::Stale { info, age_ns }))
        } else {
            Ok(Some(CheckedFrame::Fresh(frame)))
        }
    }

    /// Copy a frame into caller memory and release its descriptor.  Provided
    /// for callers that cannot retain a shared-memory view; `checkout` is the
    /// allocation-free zero-copy path.  Callers that need the §7 age decision
    /// should use [`checkout_at`](Self::checkout_at).
    pub fn read(&mut self, out: &mut [u8]) -> Result<Option<FrameInfo>, Error> {
        let frame = self.checkout()?;
        let Some(frame) = frame else {
            return Ok(None);
        };
        let info = frame.info;
        let len = info.sample.len;
        if len > out.len() {
            // A failed copy must not consume the descriptor.  Deliberately leak
            // this lease rather than letting `Drop` release it; the caller can
            // retry with a large enough buffer or use `checkout` directly.
            core::mem::forget(frame);
            return Err(Error::BufferTooSmall);
        }
        out[..len].copy_from_slice(frame.payload());
        frame.checked_release()?;
        Ok(Some(info))
    }

    /// Sleep until a descriptor is available.  As with Kind 1/2, the data
    /// mappings are read-only, so the publisher wakes unconditionally.
    pub fn wait_for_data(&self, deadline_ms: u64) -> WaitResult {
        let notify = self.descriptors.notify();
        let head = self.descriptors.head();
        let tail = self.tail.tail();
        if head != tail {
            return WaitResult::Changed;
        }
        self.tail.add_subscriber_waiter();
        if self.descriptors.notify() != notify || self.descriptors.head() != head {
            self.tail.remove_subscriber_waiter();
            return WaitResult::Changed;
        }
        let result = platform::wait_word(self.descriptors.notify_addr(), notify, deadline_ms);
        self.tail.remove_subscriber_waiter();
        result
    }

    pub fn wait_for_data_timeout(&self, timeout_ms: u64) -> WaitResult {
        self.wait_for_data(platform::deadline_from_timeout(timeout_ms))
    }
}

/// A checked-out frame.  The payload points into the read-only pool mapping;
/// its descriptor remains live until `release` advances the tail.
pub struct FrameRead<'a> {
    subscriber: &'a mut Subscriber,
    info: FrameInfo,
    released: core::cell::Cell<bool>,
}

impl FrameRead<'_> {
    pub fn info(&self) -> FrameInfo {
        self.info
    }

    pub fn index(&self) -> u32 {
        self.info.index
    }

    pub fn generation(&self) -> u32 {
        self.info.generation
    }

    pub fn age_ns(&self, now_ns: u64) -> u64 {
        now_ns.saturating_sub(self.info.sample.stamp_ns)
    }

    pub fn is_stale(&self, now_ns: u64) -> bool {
        let max_age = self.subscriber.pool.layout().max_age_ns;
        max_age != 0 && self.age_ns(now_ns) > max_age
    }

    /// Re-read generation/reference metadata after the caller has finished
    /// reading the payload.  This is the §4.3 post-read validation; release
    /// performs it automatically.
    pub fn validate(&self) -> Result<(), Error> {
        fence(Ordering::Acquire);
        let generation = self
            .subscriber
            .meta_atomic(self.info.index, POOL_GENERATION_OFFSET)
            .load(Ordering::Acquire);
        let refs = self
            .subscriber
            .meta_atomic(self.info.index, POOL_REFS_OFFSET)
            .load(Ordering::Acquire);
        let state = self
            .subscriber
            .meta_atomic(self.info.index, POOL_STATE_OFFSET)
            .load(Ordering::Acquire);
        if generation != self.info.generation || refs == 0 || state != POOL_STATE_PUBLISHED {
            return Err(Error::Corrupt);
        }
        Ok(())
    }

    /// The frame bytes in place.  No payload bytes are copied.
    pub fn payload(&self) -> &[u8] {
        let base = self.subscriber.pool.sample(self.info.index);
        // Safety: checkout validated index, length and generation while the
        // descriptor was live.  This lease has not advanced the tail, so the
        // publisher cannot retire the descriptor or regenerate the frame.
        unsafe { core::slice::from_raw_parts(base, self.info.sample.len) }
    }

    /// Finish using the frame and make its descriptor eligible for reclaim.
    /// Dropping the lease does the same thing after post-read validation.
    pub fn release(self) {
        let _ = self.checked_release();
    }

    /// Release after validating the generation again.  On corruption the
    /// descriptor stays live (fail closed) rather than permitting reuse.
    pub fn checked_release(self) -> Result<(), Error> {
        if self.released.get() {
            return Ok(());
        }
        if let Err(error) = self.validate() {
            self.released.set(true);
            return Err(error);
        }
        self.release_impl();
        Ok(())
    }

    fn release_impl(&self) {
        if self.released.replace(true) {
            return;
        }
        self.subscriber.tail.set_tail(self.info.sample.seq);
        self.subscriber.tail.bump_notify();
        if self.subscriber.tail.waiters() != 0 {
            platform::wake_word(self.subscriber.tail.notify_addr(), u64::MAX);
        }
    }
}

impl Drop for FrameRead<'_> {
    fn drop(&mut self) {
        if !self.released.get() && self.validate().is_ok() {
            self.release_impl();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::header::{self, Config};
    use crate::test_support::Aligned;

    const FRAME: usize = 64;
    const COUNT: u32 = 4;

    struct Pool {
        // Publishers must drop (and close through their raw views) before the
        // backing allocations disappear.
        publisher: Publisher,
        subscriber: Subscriber,
        _pool_buf: Box<Aligned<16384>>,
        _descriptor_buf: Box<Aligned<8192>>,
        _tail_buf: Box<Aligned<4096>>,
    }

    fn make() -> Pool {
        make_with_config(Config::pool(0xC3, 1, FRAME as u32, COUNT))
    }

    fn make_with_config(pool_config: Config) -> Pool {
        let descriptor_config =
            Config::ring(0xC3, 1, DESCRIPTOR_SLOT_SIZE as u32, 8).single_writer();
        let mut pool_buf = Aligned::<16384>::new();
        let mut descriptor_buf = Aligned::<8192>::new();
        let mut tail_buf = Aligned::<4096>::new();
        let pool =
            unsafe { header::Region::init(pool_buf.0.as_mut_ptr(), 16384, pool_config) }.unwrap();
        let descriptors =
            unsafe { header::Region::init(descriptor_buf.0.as_mut_ptr(), 8192, descriptor_config) }
                .unwrap();
        let tail = unsafe { TailRegion::init(tail_buf.0.as_mut_ptr(), 4096) }.unwrap();
        let publisher = unsafe { Publisher::new(pool, descriptors, tail) }.unwrap();
        let subscriber = unsafe { Subscriber::new(pool, descriptors, tail) }.unwrap();
        Pool {
            publisher,
            subscriber,
            _pool_buf: pool_buf,
            _descriptor_buf: descriptor_buf,
            _tail_buf: tail_buf,
        }
    }

    fn meta_ptr(region: &Region, index: u32) -> *mut u8 {
        unsafe {
            region
                .base()
                .add(POOL_META_OFFSET + index as usize * POOL_META_BYTES)
        }
    }

    #[test]
    fn descriptor_is_exactly_sixteen_bytes() {
        assert_eq!(core::mem::size_of::<Descriptor>(), 16);
        assert_eq!(core::mem::offset_of!(Descriptor, index), 0);
        assert_eq!(core::mem::offset_of!(Descriptor, generation), 4);
        assert_eq!(core::mem::offset_of!(Descriptor, len), 8);
        assert_eq!(core::mem::offset_of!(Descriptor, flags), 12);
    }

    #[test]
    fn handoff_uses_the_same_frame_pointer_and_only_a_descriptor() {
        let mut pool = make();
        let mut frame = pool.publisher.acquire().unwrap();
        frame.write(b"camera-frame").unwrap();
        let writer_ptr = frame.payload_mut().as_ptr();
        let info = frame.publish(12, 123, 456).unwrap();
        let slot = pool.publisher.descriptors().sample(0);
        let len = unsafe { core::ptr::read_volatile(slot.add(0x10) as *const u32) } as usize;
        assert_eq!(len, DESCRIPTOR_BYTES);
        let read = pool.subscriber.checkout().unwrap().unwrap();
        assert_eq!(read.info(), info);
        assert_eq!(read.payload().as_ptr(), writer_ptr);
        assert_eq!(read.payload(), b"camera-frame");
        read.release();
    }

    #[test]
    fn frames_are_not_reused_until_the_reader_releases() {
        let mut pool = make();
        let mut first = pool.publisher.acquire().unwrap();
        let first_index = first.index();
        first.write(b"first").unwrap();
        let first_info = first.publish(5, 1, 0).unwrap();
        let read = pool.subscriber.checkout().unwrap().unwrap();
        assert_eq!(read.index(), first_index);
        // Four pool frames and eight descriptors: reserve every other frame,
        // but the first must stay live while its reader lease exists.
        for n in 0..3u64 {
            let mut frame = pool.publisher.acquire().unwrap();
            assert_ne!(frame.index(), first_index);
            frame.write(&[n as u8]).unwrap();
            frame.publish(1, n + 2, 0).unwrap();
        }
        assert!(matches!(pool.publisher.acquire(), Err(Error::Full)));
        assert_eq!(read.generation(), first_info.generation);
        read.release();
        let recycled = pool.publisher.acquire().unwrap();
        assert_eq!(recycled.index(), first_index);
        assert_eq!(recycled.generation(), first_info.generation.wrapping_add(1));
    }

    #[test]
    fn abandoning_a_write_lease_reclaims_its_reservation() {
        let mut pool = make();
        let frame = pool.publisher.acquire().unwrap();
        let index = frame.index();
        drop(frame);
        let next = pool.publisher.acquire().unwrap();
        assert_eq!(next.index(), index);
        assert!(pool.subscriber.checkout().unwrap().is_none());
    }

    #[test]
    fn copy_read_releases_and_reports_metadata() {
        let mut pool = make();
        let mut frame = pool.publisher.acquire().unwrap();
        frame.write(b"abc").unwrap();
        let published = frame.publish(3, 9, 10).unwrap();
        let mut out = [0u8; 8];
        assert_eq!(pool.subscriber.read(&mut out).unwrap(), Some(published));
        assert_eq!(&out[..3], b"abc");
        assert!(pool.subscriber.checkout().unwrap().is_none());
    }

    #[test]
    fn a_short_copy_buffer_does_not_release_the_descriptor() {
        let mut pool = make();
        let mut frame = pool.publisher.acquire().unwrap();
        frame.write(b"abcd").unwrap();
        frame.publish(4, 0, 0).unwrap();
        let mut short = [0u8; 3];
        assert_eq!(
            pool.subscriber.read(&mut short).unwrap_err(),
            Error::BufferTooSmall
        );
        assert_eq!(pool.subscriber.tail(), 0);
        assert!(pool.subscriber.checkout().unwrap().is_some());
    }

    #[test]
    fn a_dead_writer_before_head_publication_invents_no_frame() {
        let mut pool = make();
        let mut frame = pool.publisher.acquire().unwrap();
        frame.write(b"partial").unwrap();
        // Simulate process death after the fill but before descriptor/head
        // publication: no FrameWrite cleanup runs.
        core::mem::forget(frame);
        assert!(pool.subscriber.checkout().unwrap().is_none());
    }

    #[test]
    fn a_dead_writer_after_head_publication_leaves_a_whole_frame() {
        let mut pool = make();
        let mut frame = pool.publisher.acquire().unwrap();
        frame.write(b"complete").unwrap();
        let info = frame.publish(8, 5, 6).unwrap();
        let read = pool.subscriber.checkout().unwrap().unwrap();
        assert_eq!(read.info(), info);
        assert_eq!(read.payload(), b"complete");
    }

    #[test]
    fn an_oversized_frame_is_refused_without_publication() {
        let mut pool = make();
        let mut frame = pool.publisher.acquire().unwrap();
        assert_eq!(
            frame.write(&[0u8; FRAME + 1]).unwrap_err(),
            Error::PayloadTooLarge
        );
        assert_eq!(
            frame.publish(FRAME + 1, 0, 0).unwrap_err(),
            Error::PayloadTooLarge
        );
        assert!(pool.subscriber.checkout().unwrap().is_none());
    }

    #[test]
    fn a_forged_descriptor_is_refused() {
        let mut pool = make();
        let mut frame = pool.publisher.acquire().unwrap();
        frame.write(b"x").unwrap();
        frame.publish(1, 0, 0).unwrap();
        let slot = pool.publisher.descriptors().sample(0);
        unsafe { core::ptr::write_volatile(slot.add(32) as *mut u32, 99) };
        assert!(matches!(pool.subscriber.checkout(), Err(Error::Corrupt)));
    }

    #[test]
    fn host_wait_restores_the_subscriber_waiter_count() {
        let pool = make();
        assert_eq!(
            pool.subscriber.wait_for_data_timeout(1),
            WaitResult::Changed
        );
        assert_eq!(pool.subscriber.subscriber_waiters(), 0);
    }

    #[test]
    fn dropping_a_reader_lease_releases_it_once() {
        let mut pool = make();
        let mut frame = pool.publisher.acquire().unwrap();
        frame.write(b"x").unwrap();
        frame.publish(1, 0, 0).unwrap();
        let read = pool.subscriber.checkout().unwrap().unwrap();
        drop(read);
        assert_eq!(pool.subscriber.tail(), 1);
        assert_eq!(pool.subscriber.tail.notify(), 1);
    }

    #[test]
    fn stale_checkout_releases_without_exposing_the_frame() {
        let mut pool =
            make_with_config(Config::pool(0xC3, 1, FRAME as u32, COUNT).with_max_age_ns(10));
        let mut frame = pool.publisher.acquire().unwrap();
        frame.write(b"old").unwrap();
        let published = frame.publish(3, 100, 0).unwrap();
        match pool.subscriber.checkout_at(200).unwrap() {
            Some(CheckedFrame::Stale { info, age_ns }) => {
                assert_eq!(info, published);
                assert_eq!(age_ns, 100);
            }
            _ => panic!("expected stale frame"),
        }
        assert_eq!(pool.subscriber.tail(), 1);
        assert!(pool.subscriber.checkout().unwrap().is_none());
    }

    #[test]
    fn post_read_generation_validation_fails_closed() {
        let mut pool = make();
        let mut frame = pool.publisher.acquire().unwrap();
        frame.write(b"x").unwrap();
        let published = frame.publish(1, 0, 0).unwrap();
        let meta = meta_ptr(pool.subscriber.pool(), published.index);
        let read = pool.subscriber.checkout().unwrap().unwrap();
        unsafe {
            core::ptr::write_volatile(
                meta.add(POOL_GENERATION_OFFSET) as *mut u32,
                published.generation.wrapping_add(1),
            )
        };
        assert_eq!(read.validate(), Err(Error::Corrupt));
        assert_eq!(read.checked_release(), Err(Error::Corrupt));
        assert_eq!(pool.subscriber.tail(), 0);
    }

    #[test]
    fn descriptor_header_length_and_buffer_state_are_validated() {
        let mut pool = make();
        let mut frame = pool.publisher.acquire().unwrap();
        frame.write(b"x").unwrap();
        let published = frame.publish(1, 0, 0).unwrap();
        let slot = pool.publisher.descriptors().sample(0);
        unsafe { core::ptr::write_volatile(slot.add(0x10) as *mut u32, 8) };
        assert!(matches!(pool.subscriber.checkout(), Err(Error::Corrupt)));
        unsafe { core::ptr::write_volatile(slot.add(0x10) as *mut u32, DESCRIPTOR_BYTES as u32) };
        let meta = meta_ptr(pool.subscriber.pool(), published.index);
        unsafe {
            core::ptr::write_volatile(meta.add(POOL_STATE_OFFSET) as *mut u32, POOL_STATE_FREE)
        };
        assert!(matches!(pool.subscriber.checkout(), Err(Error::Corrupt)));
    }

    #[test]
    fn consumer_death_leaves_no_consumer_owned_reference() {
        let mut pool = make();
        for n in 0..COUNT {
            let mut frame = pool.publisher.acquire().unwrap();
            frame.write(&[n as u8]).unwrap();
            frame.publish(1, 0, 0).unwrap();
        }
        let read = pool.subscriber.checkout().unwrap().unwrap();
        let index = read.index();
        assert_eq!(pool.publisher.refs(index), 1);
        core::mem::forget(read); // process death: no lease Drop runs
        assert_eq!(pool.subscriber.tail(), 0);
        assert_eq!(pool.publisher.refs(index), 1);
        assert!(matches!(pool.publisher.acquire(), Err(Error::Full)));
    }

    #[test]
    fn writer_restart_recovers_an_abandoned_reservation() {
        let pool = make();
        let Pool {
            mut publisher,
            mut subscriber,
            _pool_buf,
            _descriptor_buf,
            _tail_buf,
        } = pool;
        let mut frame = publisher.acquire().unwrap();
        let index = frame.index();
        frame.write(b"partial").unwrap();
        core::mem::forget(frame); // process death: no reservation cleanup
        core::mem::forget(publisher);
        let mut restarted = unsafe {
            Publisher::new(
                *subscriber.pool(),
                *subscriber.descriptors(),
                // The tail view is intentionally private; recover it from the
                // subscriber's mapping base for this host-only fixture.
                TailRegion::attach(subscriber.tail.base(), 4096).unwrap(),
            )
        }
        .unwrap();
        let frame = restarted.acquire().unwrap();
        assert_eq!(frame.index(), index);
        assert!(subscriber.checkout().unwrap().is_none());
    }

    #[test]
    fn writer_restart_with_in_flight_descriptors_preserves_live_frames_and_recovers_writing() {
        let pool = make();
        let Pool {
            mut publisher,
            mut subscriber,
            _pool_buf,
            _descriptor_buf,
            _tail_buf,
        } = pool;
        // Publish frame 0 so `head = 1, tail = 0` (`head > tail`).
        let mut live = publisher.acquire().unwrap();
        let live_index = live.index();
        live.write(b"live-frame").unwrap();
        let live_info = live.publish(10, 100, 7).unwrap();

        // Reserve frame 1 and simulate writer crash before publishing its descriptor.
        let mut abandoned = publisher.acquire().unwrap();
        let abandoned_index = abandoned.index();
        assert_ne!(abandoned_index, live_index);
        abandoned.write(b"abandoned").unwrap();
        core::mem::forget(abandoned);
        core::mem::forget(publisher);

        let tail_view = unsafe { TailRegion::attach(subscriber.tail.base(), 4096) }.unwrap();
        let mut restarted =
            unsafe { Publisher::new(*subscriber.pool(), *subscriber.descriptors(), tail_view) }
                .unwrap();
        assert_eq!(restarted.refs(live_index), 1);
        assert_eq!(restarted.state(live_index), POOL_STATE_PUBLISHED);
        assert_eq!(restarted.refs(abandoned_index), 0);
        assert_eq!(restarted.state(abandoned_index), POOL_STATE_FREE);

        // Next acquisition must skip `live_index` (still unread) and reuse `abandoned_index`.
        let next = restarted.acquire().unwrap();
        assert_eq!(next.index(), abandoned_index);
        drop(next);

        // Subscriber can still check out and release the in-flight frame.
        let read = subscriber.checkout().unwrap().unwrap();
        assert_eq!(read.info(), live_info);
        assert_eq!(read.payload(), b"live-frame");
        read.checked_release().unwrap();

        // Now `reclaim` frees `live_index`.
        restarted.reclaim().unwrap();
        assert_eq!(restarted.refs(live_index), 0);
        assert_eq!(restarted.state(live_index), POOL_STATE_FREE);
    }

    #[test]
    fn reconcile_and_reclaim_reject_mismatched_generation_and_handle_u64_max_boundary() {
        let pool = make();
        let Pool {
            publisher,
            subscriber,
            _pool_buf,
            _descriptor_buf,
            _tail_buf,
        } = pool;
        let tail_view = unsafe { TailRegion::attach(subscriber.tail.base(), 4096) }.unwrap();

        // When head == tail == u64::MAX, neither reconcile nor reclaim may wrap into 0..=u64::MAX.
        subscriber.descriptors().set_head(u64::MAX);
        tail_view.set_tail(u64::MAX);
        core::mem::forget(publisher);
        let mut at_max =
            unsafe { Publisher::new(*subscriber.pool(), *subscriber.descriptors(), tail_view) }
                .unwrap();
        at_max.reclaim().unwrap();
        core::mem::forget(at_max);

        // Reset counters and publish one frame, then corrupt its pool generation before restart.
        subscriber.descriptors().set_head(0);
        tail_view.set_tail(0);
        let mut publisher =
            unsafe { Publisher::new(*subscriber.pool(), *subscriber.descriptors(), tail_view) }
                .unwrap();
        let mut frame = publisher.acquire().unwrap();
        frame.write(b"ok").unwrap();
        let info = frame.publish(2, 10, 1).unwrap();
        let meta = meta_ptr(subscriber.pool(), info.index);
        unsafe {
            core::ptr::write_volatile(
                meta.add(POOL_GENERATION_OFFSET) as *mut u32,
                info.generation.wrapping_add(1),
            );
        }
        core::mem::forget(publisher);
        assert!(matches!(
            unsafe { Publisher::new(*subscriber.pool(), *subscriber.descriptors(), tail_view) },
            Err(Error::Corrupt)
        ));
    }

    #[test]
    fn reclaim_updates_reclaimed_tail_incrementally_on_partial_failure() {
        let mut pool = make();
        let mut f1 = pool.publisher.acquire().unwrap();
        let idx1 = f1.index();
        f1.write(b"one").unwrap();
        f1.publish(3, 1, 1).unwrap();

        let mut f2 = pool.publisher.acquire().unwrap();
        let idx2 = f2.index();
        f2.write(b"two").unwrap();
        let info2 = f2.publish(3, 2, 2).unwrap();

        // Subscriber consumes and releases both descriptors (tail = 2).
        pool.subscriber.checkout().unwrap().unwrap().release();
        pool.subscriber.checkout().unwrap().unwrap().release();
        assert_eq!(pool.subscriber.tail(), 2);

        // Corrupt frame 2's generation in metadata after release so retiring seq 1 succeeds
        // and retiring seq 2 fails with Corrupt.
        let meta2 = meta_ptr(pool.publisher.pool(), idx2);
        unsafe {
            core::ptr::write_volatile(
                meta2.add(POOL_GENERATION_OFFSET) as *mut u32,
                info2.generation.wrapping_add(9),
            );
        }
        assert_eq!(pool.publisher.reclaim(), Err(Error::Corrupt));
        // Seq 1 was retired and must not be double-decremented if reclaim is retried.
        assert_eq!(pool.publisher.reclaimed_tail, 1);
        assert_eq!(pool.publisher.refs(idx1), 0);
        assert_eq!(pool.publisher.state(idx1), POOL_STATE_FREE);

        // Restore frame 2's generation; a retry of reclaim now retires seq 2 cleanly.
        unsafe {
            core::ptr::write_volatile(
                meta2.add(POOL_GENERATION_OFFSET) as *mut u32,
                info2.generation,
            );
        }
        pool.publisher.reclaim().unwrap();
        assert_eq!(pool.publisher.reclaimed_tail, 2);
        assert_eq!(pool.publisher.refs(idx2), 0);
        assert_eq!(pool.publisher.state(idx2), POOL_STATE_FREE);
    }

    #[test]
    fn close_refuses_new_frames_but_keeps_published_data() {
        let mut pool = make();
        let mut frame = pool.publisher.acquire().unwrap();
        frame.write(b"last").unwrap();
        frame.publish(4, 0, 0).unwrap();
        pool.publisher.close();
        assert!(pool.publisher.is_closed());
        assert!(matches!(pool.publisher.acquire(), Err(Error::Closed)));
        assert_eq!(
            pool.subscriber.checkout().unwrap().unwrap().payload(),
            b"last"
        );
    }
}
