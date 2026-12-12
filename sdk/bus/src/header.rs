//! Wire format of an AIOS bus region (`docs/ROBOTICS_BUS_SPEC.md` §4).
//!
//! A region is one 4 KiB header page followed by `slot_count` fixed-size
//! slots (Kind 3 first reserves a metadata record per frame).  Every integer
//! is little-endian, fixed width and naturally aligned;
//! there are no pointers, only offsets from the region base, so a region can
//! be backed by anything (a `SYS_SHM_*` mapping today, a hypervisor window
//! later).
//!
//! This module is deliberately syscall-free.  The publisher and subscriber
//! types in [`crate::latest`] and [`crate::ring`] operate on a [`Region`]
//! built here, and the host tests exercise exactly the bytes a guest would
//! see.

use core::sync::atomic::{fence, AtomicU32, AtomicU64, Ordering};

/// `magic` at offset 0x00.
pub const MAGIC: [u8; 8] = *b"AIOSBUS\0";
/// Wire-format major version this crate writes.
pub const ABI_MAJOR: u16 = 0;
/// Wire-format minor version this crate writes.
pub const ABI_MINOR: u16 = 0;
/// The header is one page.
pub const HEADER_PAGE: usize = 4096;
/// Every sample starts with this 32-byte header.
pub const SAMPLE_HEADER: usize = 32;
/// Kind 1 always has exactly four rotating buffers.
pub const LATEST_BUFFERS: u32 = 4;

/// Kind-specific control block.  Each hot field starts its own 64-byte line.
pub const CONTROL_OFFSET: usize = 0x80;
/// Kind 1: `AtomicU32` index of the newest complete sample.
pub const LATEST_INDEX_OFFSET: usize = CONTROL_OFFSET;
/// Kind 2: `AtomicU64` monotonic publish counter.
pub const RING_HEAD_OFFSET: usize = CONTROL_OFFSET;

/// Kind 3: publisher-owned per-buffer metadata immediately after the header.
pub const POOL_META_OFFSET: usize = HEADER_PAGE;
/// One cache-line-sized metadata record per frame.
pub const POOL_META_BYTES: usize = 64;
/// Kind 3 metadata: generation of the frame currently in this buffer.
pub const POOL_GENERATION_OFFSET: usize = 0x00;
/// Kind 3 metadata: published descriptors that still name this buffer.
pub const POOL_REFS_OFFSET: usize = 0x04;
/// Kind 3 metadata: free, reserved by the writer, or published.
pub const POOL_STATE_OFFSET: usize = 0x08;
pub const POOL_STATE_FREE: u32 = 0;
pub const POOL_STATE_WRITING: u32 = 1;
pub const POOL_STATE_PUBLISHED: u32 = 2;

/// Conventional size of the separate Kind 2 tail region.  The original
/// `bus_pub`/`bus_sub` fields occupy the first 16 bytes; the crate appends a
/// subscriber-owned waiter count for the zero-syscall no-sleeper path.
pub const TAIL_REGION_BYTES: usize = 4096;
/// Tail region: `AtomicU64` monotonic consume counter.
pub const TAIL_OFFSET: usize = 0x00;
/// Tail region: `AtomicU32` wait/wake word, bumped on every consume.
pub const TAIL_NOTIFY_OFFSET: usize = 0x08;
/// Tail region: `AtomicU32` number of producers parked waiting for space.
///
/// `bus_pub`/`bus_sub` use only offsets 0x00 and 0x08, so this is a
/// backwards-compatible extension of the same one-page region.
pub const TAIL_WAITERS_OFFSET: usize = 0x0C;
/// Tail region: subscribers parked waiting for a descriptor/sample.  Unlike
/// the header's advisory count, the subscriber owns this word in its RW tail.
pub const TAIL_SUBSCRIBER_WAITERS_OFFSET: usize = 0x10;
/// Smallest tail region this crate will attach to.
pub const TAIL_MIN_BYTES: usize = 0x14;

/// Current kernel cap (`shared_channel::MAX_SHM_PAGES` = 1024 pages).  A
/// header that claims more than this is refused before any slot is touched.
pub const MAX_REGION_BYTES: usize = 1024 * 4096;

/// `flags` bit 0: the topic has a single writer.
pub const FLAG_SINGLE_WRITER: u32 = 1 << 0;
/// `flags` bit 1: a full Kind 2 ring overwrites its oldest sample.
pub const FLAG_LOSSY: u32 = 1 << 1;
/// The only flag bits this ABI defines.
pub const FLAGS_MASK: u32 = FLAG_SINGLE_WRITER | FLAG_LOSSY;

// Region-header field offsets (`ROBOTICS_BUS_SPEC.md` §4).
pub const OFF_MAGIC: usize = 0x00;
pub const OFF_ABI_MAJOR: usize = 0x08;
pub const OFF_ABI_MINOR: usize = 0x0A;
pub const OFF_KIND: usize = 0x0C;
pub const OFF_SCHEMA_ID: usize = 0x10;
pub const OFF_SCHEMA_VERSION: usize = 0x18;
pub const OFF_SLOT_SIZE: usize = 0x1C;
pub const OFF_SLOT_COUNT: usize = 0x20;
pub const OFF_FLAGS: usize = 0x24;
pub const OFF_DATA_OFFSET: usize = 0x28;
pub const OFF_WRITER_ID: usize = 0x30;
pub const OFF_WRITER_EPOCH: usize = 0x38;
pub const OFF_STATE: usize = 0x40;
pub const OFF_NOTIFY: usize = 0x44;
pub const OFF_WAITERS: usize = 0x48;
pub const OFF_RESERVED: usize = 0x4C;
pub const OFF_PERIOD_NS: usize = 0x50;
pub const OFF_MAX_AGE_NS: usize = 0x58;

/// The header as a Rust type.  It is never dereferenced in place: the
/// accessors below read and write individual fields at the offsets above, so
/// the struct is the documented layout and the tests pin it down.
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RegionHeader {
    pub magic: [u8; 8],
    pub abi_major: u16,
    pub abi_minor: u16,
    pub kind: u32,
    pub schema_id: u64,
    pub schema_version: u32,
    pub slot_size: u32,
    pub slot_count: u32,
    pub flags: u32,
    pub data_offset: u64,
    pub writer_id: u64,
    pub writer_epoch: u64,
    pub state: u32,
    pub notify: u32,
    pub waiters: u32,
    pub reserved: u32,
    pub period_ns: u64,
    pub max_age_ns: u64,
}

// `ROBOTICS_BUS_SPEC.md` §4: the defined header fields end at 0x60; the
// kind-specific control block begins at 0x80.
const _: () = assert!(core::mem::size_of::<RegionHeader>() == 0x60);

/// Every sample begins with this 32-byte header (§4).
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SampleHeader {
    pub seq: u64,
    pub stamp_ns: u64,
    pub len: u32,
    pub flags: u32,
    pub trace_id: u64,
}

const _: () = assert!(core::mem::size_of::<SampleHeader>() == SAMPLE_HEADER);

/// Region kinds defined by the spec: latest-value, ring and frame pool.
#[repr(u32)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    Latest = 1,
    Ring = 2,
    Pool = 3,
}

impl Kind {
    pub const fn from_raw(raw: u32) -> Option<Kind> {
        match raw {
            1 => Some(Kind::Latest),
            2 => Some(Kind::Ring),
            3 => Some(Kind::Pool),
            _ => None,
        }
    }
}

/// `state` values (§4).
#[repr(u32)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum State {
    Initialising = 0,
    Live = 1,
    Closed = 2,
}

/// Outcome of `SYS_WAIT`, mirroring `userlib::WAIT_*`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WaitResult {
    Woken,
    Changed,
    Deadline,
    Cancelled,
    Failed,
}

/// What the caller asked `Region::init` to create.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Config {
    pub kind: Kind,
    pub schema_id: u64,
    pub schema_version: u32,
    pub slot_size: u32,
    pub slot_count: u32,
    pub flags: u32,
    pub period_ns: u64,
    pub max_age_ns: u64,
    pub writer_id: u64,
    pub writer_epoch: u64,
}

impl Config {
    /// A Kind 1 topic.  `slot_size` includes the 32-byte sample header and is
    /// forced to four buffers, as the spec requires.
    pub const fn latest(schema_id: u64, schema_version: u32, slot_size: u32) -> Self {
        Config {
            kind: Kind::Latest,
            schema_id,
            schema_version,
            slot_size,
            slot_count: LATEST_BUFFERS,
            flags: 0,
            period_ns: 0,
            max_age_ns: 0,
            writer_id: 0,
            writer_epoch: 1,
        }
    }

    /// A Kind 2 single-producer/single-consumer ring.
    pub const fn ring(
        schema_id: u64,
        schema_version: u32,
        slot_size: u32,
        slot_count: u32,
    ) -> Self {
        Config {
            kind: Kind::Ring,
            schema_id,
            schema_version,
            slot_size,
            slot_count,
            flags: 0,
            period_ns: 0,
            max_age_ns: 0,
            writer_id: 0,
            writer_epoch: 1,
        }
    }

    /// A Kind 3 frame pool.  `slot_size` is the raw frame capacity (there is
    /// no sample header in a frame); descriptors live in a separate Kind 2
    /// region.  `slot_count` need not be a power of two.
    pub const fn pool(
        schema_id: u64,
        schema_version: u32,
        frame_size: u32,
        slot_count: u32,
    ) -> Self {
        Config {
            kind: Kind::Pool,
            schema_id,
            schema_version,
            slot_size: frame_size,
            slot_count,
            flags: FLAG_SINGLE_WRITER,
            period_ns: 0,
            max_age_ns: 0,
            writer_id: 0,
            writer_epoch: 1,
        }
    }

    pub const fn with_flags(mut self, flags: u32) -> Self {
        self.flags = flags;
        self
    }

    pub const fn single_writer(mut self) -> Self {
        self.flags |= FLAG_SINGLE_WRITER;
        self
    }

    pub const fn lossy(mut self) -> Self {
        self.flags |= FLAG_LOSSY;
        self
    }

    pub const fn with_period_ns(mut self, period_ns: u64) -> Self {
        self.period_ns = period_ns;
        self
    }

    pub const fn with_max_age_ns(mut self, max_age_ns: u64) -> Self {
        self.max_age_ns = max_age_ns;
        self
    }

    pub const fn with_writer(mut self, writer_id: u64, writer_epoch: u64) -> Self {
        self.writer_id = writer_id;
        self.writer_epoch = writer_epoch;
        self
    }

    /// Bytes the region needs: one header page plus every slot.  Kind 3 also
    /// reserves a cache-line metadata record per frame before its page-aligned
    /// frame data.
    pub fn required_bytes(&self) -> Result<usize, Error> {
        let data_offset = match self.kind {
            Kind::Pool => pool_data_offset(self.slot_count)?,
            Kind::Latest | Kind::Ring => HEADER_PAGE,
        };
        let slots = (self.slot_count as usize)
            .checked_mul(self.slot_size as usize)
            .ok_or(Error::LayoutOverflow)?;
        slots.checked_add(data_offset).ok_or(Error::LayoutOverflow)
    }
}

fn pool_data_offset(slot_count: u32) -> Result<usize, Error> {
    let metadata = (slot_count as usize)
        .checked_mul(POOL_META_BYTES)
        .ok_or(Error::LayoutOverflow)?;
    let end = metadata
        .checked_add(POOL_META_OFFSET)
        .ok_or(Error::LayoutOverflow)?;
    end.checked_add(HEADER_PAGE - 1)
        .map(|n| n / HEADER_PAGE * HEADER_PAGE)
        .ok_or(Error::LayoutOverflow)
}

/// The validated, immutable part of a region header.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Layout {
    pub kind: Kind,
    pub schema_id: u64,
    pub schema_version: u32,
    pub slot_size: u32,
    pub slot_count: u32,
    pub flags: u32,
    pub data_offset: usize,
    pub period_ns: u64,
    pub max_age_ns: u64,
    pub writer_id: u64,
    pub writer_epoch: u64,
}

impl Layout {
    /// Bytes per slot, including the sample header.
    pub const fn slot_bytes(&self) -> usize {
        self.slot_size as usize
    }

    /// Payload bytes available in one slot.  Pool slots are raw frames;
    /// latest/ring slots begin with a 32-byte sample header.
    pub const fn payload_capacity(&self) -> usize {
        match self.kind {
            Kind::Pool => self.slot_size as usize,
            Kind::Latest | Kind::Ring => self.slot_size as usize - SAMPLE_HEADER,
        }
    }

    /// True when a full Kind 2 ring overwrites its oldest sample.
    pub const fn is_lossy(&self) -> bool {
        self.flags & FLAG_LOSSY != 0
    }

    /// Offset one past the last slot.
    pub fn data_end(&self) -> usize {
        self.data_offset + self.slot_count as usize * self.slot_size as usize
    }
}

/// Everything that can go wrong before a caller has data in hand.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    /// A null region base was supplied.
    NullBase,
    /// The base is not 8-byte aligned, so atomics in the header would be
    /// misaligned.
    Unaligned,
    /// The mapping is shorter than the header page (or the tail minimum).
    RegionTooSmall,
    /// The header claims more than the kernel's current shared-region cap.
    RegionTooLarge,
    /// `magic` is not `AIOSBUS\0`.
    BadMagic,
    /// The region was written for a newer major ABI.
    AbiMismatch,
    /// The region is a different kind than the reader expects.
    KindMismatch,
    /// `kind` is not one the spec defines.
    UnknownKind,
    /// A region kind is not supported by this operation.
    UnsupportedKind,
    /// `state` is outside 0..=2.
    BadState,
    /// `flags` has bits outside the defined mask.
    BadFlags,
    /// `slot_size` is smaller than the sample header or not 8-byte aligned.
    BadSlotSize,
    /// Kind 1 requires four slots, Kind 2 a power of two, Kind 3 at least one.
    BadSlotCount,
    /// `data_offset` is not page aligned or points into the header.
    BadDataOffset,
    /// A size computation overflowed.
    LayoutOverflow,
    /// The publisher is still initialising the header.
    NotReady,
    /// The region has been closed by its writer.
    Closed,
    /// The topic's schema id or major version is not the expected one.
    SchemaMismatch,
    /// A sample is larger than the slot's payload capacity.
    PayloadTooLarge,
    /// The caller's output buffer cannot hold the sample.
    BufferTooSmall,
    /// A reliable ring has no free slot.
    Full,
    /// A header or slot field is inconsistent with the region.
    Corrupt,
    /// The writer kept overwriting the slot across every retry.
    RetryExhausted,
    /// A topic name is empty, too long, or has a malformed segment.
    InvalidName,
    /// A `SYS_SHM_*` call failed.
    Syscall,
}

#[inline]
unsafe fn read_u16(base: *const u8, off: usize) -> u16 {
    u16::from_le(unsafe { core::ptr::read_volatile(base.add(off) as *const u16) })
}

#[inline]
unsafe fn read_u32(base: *const u8, off: usize) -> u32 {
    u32::from_le(unsafe { core::ptr::read_volatile(base.add(off) as *const u32) })
}

#[inline]
unsafe fn read_u64(base: *const u8, off: usize) -> u64 {
    u64::from_le(unsafe { core::ptr::read_volatile(base.add(off) as *const u64) })
}

#[inline]
unsafe fn write_u16(base: *mut u8, off: usize, value: u16) {
    unsafe { core::ptr::write_volatile(base.add(off) as *mut u16, value.to_le()) }
}

#[inline]
unsafe fn write_u32(base: *mut u8, off: usize, value: u32) {
    unsafe { core::ptr::write_volatile(base.add(off) as *mut u32, value.to_le()) }
}

#[inline]
unsafe fn write_u64(base: *mut u8, off: usize, value: u64) {
    unsafe { core::ptr::write_volatile(base.add(off) as *mut u64, value.to_le()) }
}

#[inline]
unsafe fn slot_seq_atomic<'a>(slot: *const u8) -> &'a AtomicU64 {
    // Safety: `check_base` requires 8-byte alignment for the region base,
    // `data_offset` is page-aligned, and `slot_size` is validated to be a
    // multiple of 8, so offset 0x00 of every slot is 8-byte aligned.
    unsafe { &*(slot as *const AtomicU64) }
}

/// A sample as read out of a slot.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SampleInfo {
    pub seq: u64,
    pub stamp_ns: u64,
    pub len: usize,
    pub flags: u32,
    pub trace_id: u64,
}

/// Internal result of one slot read; `Torn` means the writer changed `seq`
/// while the copy was in flight and the caller should retry.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SlotRead {
    Empty,
    Torn,
    Sample(SampleInfo),
}

/// One production sample-header/payload store at a time.  The normal writer
/// loops over this plan; the host model uses the same stores to place a writer
/// death or reader between every byte.
pub(crate) struct SampleWrite<'a> {
    region: Region,
    index: u32,
    seq: u64,
    stamp_ns: u64,
    flags: u32,
    trace_id: u64,
    payload: &'a [u8],
    next: usize,
}

impl<'a> SampleWrite<'a> {
    pub(crate) fn new(
        region: Region,
        index: u32,
        seq: u64,
        stamp_ns: u64,
        flags: u32,
        trace_id: u64,
        payload: &'a [u8],
    ) -> Result<Self, Error> {
        if region.layout().kind == Kind::Pool {
            return Err(Error::UnsupportedKind);
        }
        if index >= region.layout().slot_count {
            return Err(Error::Corrupt);
        }
        if payload.len() > region.layout().payload_capacity() {
            return Err(Error::PayloadTooLarge);
        }
        Ok(SampleWrite {
            region,
            index,
            seq,
            stamp_ns,
            flags,
            trace_id,
            payload,
            next: 0,
        })
    }

    /// Execute one store.  Returns false when the sample is complete.
    pub(crate) fn step(&mut self) -> Result<bool, Error> {
        let slot = self.region.sample(self.index);
        unsafe {
            match self.next {
                0 => {
                    // Tombstone `seq = 0` before touching any header or payload
                    // byte in a reused slot so concurrent readers observe an
                    // empty/in-progress slot instead of matching the new `seq`
                    // against stale payload bytes.
                    slot_seq_atomic(slot).store(0, Ordering::Release);
                    fence(Ordering::Release);
                }
                1 => write_u64(slot, 0x08, self.stamp_ns),
                2 => write_u32(slot, 0x10, self.payload.len() as u32),
                3 => write_u32(slot, 0x14, self.flags),
                4 => write_u64(slot, 0x18, self.trace_id),
                offset if offset < 5 + self.payload.len() => {
                    let payload_index = offset - 5;
                    core::ptr::write_volatile(
                        slot.add(SAMPLE_HEADER + payload_index),
                        self.payload[payload_index],
                    );
                }
                _ => {
                    // Release: all header and payload stores are visible before
                    // the sequence number publishes the slot.
                    slot_seq_atomic(slot).store(self.seq, Ordering::Release);
                }
            }
        }
        self.next += 1;
        Ok(self.next < 6 + self.payload.len())
    }
}

/// One production slot-read load/copy at a time.  `read_slot` loops over this
/// plan; models can interleave a reader between any two loads.
pub(crate) struct SampleRead<'a> {
    region: Region,
    index: u32,
    out: &'a mut [u8],
    next: usize,
    payload_index: usize,
    seq: u64,
    stamp_ns: u64,
    len: usize,
    flags: u32,
    trace_id: u64,
}

impl<'a> SampleRead<'a> {
    pub(crate) fn new(region: Region, index: u32, out: &'a mut [u8]) -> Result<Self, Error> {
        if region.layout().kind == Kind::Pool {
            return Err(Error::UnsupportedKind);
        }
        if index >= region.layout().slot_count {
            return Err(Error::Corrupt);
        }
        Ok(SampleRead {
            region,
            index,
            out,
            next: 0,
            payload_index: 0,
            seq: 0,
            stamp_ns: 0,
            len: 0,
            flags: 0,
            trace_id: 0,
        })
    }

    /// Execute one load or one payload-byte copy.  `Some` is the terminal
    /// result; `None` means the caller should step again.
    pub(crate) fn step(&mut self) -> Result<Option<SlotRead>, Error> {
        let slot = self.region.sample(self.index);
        unsafe {
            match self.next {
                0 => {
                    self.seq = slot_seq_atomic(slot).load(Ordering::Acquire);
                    self.next = 1;
                    if self.seq == 0 {
                        return Ok(Some(SlotRead::Empty));
                    }
                }
                1 => {
                    self.stamp_ns = read_u64(slot, 0x08);
                    self.next = 2;
                }
                2 => {
                    self.len = read_u32(slot, 0x10) as usize;
                    self.next = 3;
                }
                3 => {
                    self.flags = read_u32(slot, 0x14);
                    self.next = 4;
                }
                4 => {
                    self.trace_id = read_u64(slot, 0x18);
                    self.next = 5;
                }
                5 => {
                    if self.len > self.region.layout().payload_capacity() {
                        self.next = 8;
                    } else if self.len > self.out.len() {
                        return Err(Error::BufferTooSmall);
                    } else if self.len == 0 {
                        self.next = 7;
                    } else {
                        self.next = 6;
                    }
                }
                6 => {
                    *self.out.get_mut(self.payload_index).ok_or(Error::Corrupt)? =
                        core::ptr::read_volatile(slot.add(SAMPLE_HEADER + self.payload_index));
                    self.payload_index += 1;
                    if self.payload_index == self.len {
                        self.next = 7;
                    }
                }
                7 | 8 => {
                    fence(Ordering::Acquire);
                    let seq2 = slot_seq_atomic(slot).load(Ordering::Acquire);
                    if self.next == 8 {
                        return if self.seq != seq2 {
                            Ok(Some(SlotRead::Torn))
                        } else {
                            Err(Error::Corrupt)
                        };
                    }
                    self.next = 9;
                    return Ok(Some(if self.seq != seq2 {
                        SlotRead::Torn
                    } else {
                        SlotRead::Sample(SampleInfo {
                            seq: self.seq,
                            stamp_ns: self.stamp_ns,
                            len: self.len,
                            flags: self.flags,
                            trace_id: self.trace_id,
                        })
                    }));
                }
                _ => return Err(Error::Corrupt),
            }
        }
        Ok(None)
    }
}

fn check_base(base: *mut u8, len: usize, minimum: usize) -> Result<(), Error> {
    if base.is_null() {
        return Err(Error::NullBase);
    }
    if !(base as usize).is_multiple_of(8) {
        return Err(Error::Unaligned);
    }
    if len < minimum {
        return Err(Error::RegionTooSmall);
    }
    Ok(())
}

fn validate_config(config: Config, len: usize) -> Result<Layout, Error> {
    match config.kind {
        Kind::Pool if config.slot_size == 0 || !config.slot_size.is_multiple_of(8) => {
            return Err(Error::BadSlotSize);
        }
        Kind::Latest | Kind::Ring
            if config.slot_size < SAMPLE_HEADER as u32 || !config.slot_size.is_multiple_of(8) =>
        {
            return Err(Error::BadSlotSize);
        }
        _ => {}
    }
    match config.kind {
        Kind::Latest if config.slot_count != LATEST_BUFFERS => {
            return Err(Error::BadSlotCount);
        }
        Kind::Ring if !config.slot_count.is_power_of_two() => {
            return Err(Error::BadSlotCount);
        }
        Kind::Pool if config.slot_count == 0 => return Err(Error::BadSlotCount),
        _ => {}
    }
    if config.flags & !FLAGS_MASK != 0 {
        return Err(Error::BadFlags);
    }
    let bytes = config.required_bytes()?;
    if bytes > len {
        return Err(Error::RegionTooSmall);
    }
    if bytes > MAX_REGION_BYTES {
        return Err(Error::RegionTooLarge);
    }
    let data_offset = match config.kind {
        Kind::Pool => pool_data_offset(config.slot_count)?,
        Kind::Latest | Kind::Ring => HEADER_PAGE,
    };
    Ok(Layout {
        kind: config.kind,
        schema_id: config.schema_id,
        schema_version: config.schema_version,
        slot_size: config.slot_size,
        slot_count: config.slot_count,
        flags: config.flags,
        data_offset,
        period_ns: config.period_ns,
        max_age_ns: config.max_age_ns,
        writer_id: config.writer_id,
        writer_epoch: config.writer_epoch,
    })
}

fn read_layout(base: *const u8, len: usize, expected: Kind) -> Result<Layout, Error> {
    if len < HEADER_PAGE {
        return Err(Error::RegionTooSmall);
    }
    if len > MAX_REGION_BYTES {
        return Err(Error::RegionTooLarge);
    }
    let magic = unsafe { core::ptr::read_volatile(base as *const [u8; 8]) };
    if magic != MAGIC {
        return Err(Error::BadMagic);
    }
    let abi_major = unsafe { read_u16(base, OFF_ABI_MAJOR) };
    if abi_major > ABI_MAJOR {
        return Err(Error::AbiMismatch);
    }
    let kind_raw = unsafe { read_u32(base, OFF_KIND) };
    let kind = Kind::from_raw(kind_raw).ok_or(Error::UnknownKind)?;
    if kind != expected {
        return Err(Error::KindMismatch);
    }
    let slot_size = unsafe { read_u32(base, OFF_SLOT_SIZE) };
    match kind {
        Kind::Pool if slot_size == 0 || !slot_size.is_multiple_of(8) => {
            return Err(Error::BadSlotSize);
        }
        Kind::Latest | Kind::Ring
            if slot_size < SAMPLE_HEADER as u32 || !slot_size.is_multiple_of(8) =>
        {
            return Err(Error::BadSlotSize);
        }
        _ => {}
    }
    let slot_count = unsafe { read_u32(base, OFF_SLOT_COUNT) };
    match kind {
        Kind::Latest if slot_count != LATEST_BUFFERS => return Err(Error::BadSlotCount),
        Kind::Ring if !slot_count.is_power_of_two() => return Err(Error::BadSlotCount),
        Kind::Pool if slot_count == 0 => return Err(Error::BadSlotCount),
        _ => {}
    }
    let flags = unsafe { read_u32(base, OFF_FLAGS) };
    if flags & !FLAGS_MASK != 0 {
        return Err(Error::BadFlags);
    }
    if unsafe { read_u32(base, OFF_RESERVED) } != 0 {
        return Err(Error::Corrupt);
    }
    let data_offset = unsafe { read_u64(base, OFF_DATA_OFFSET) };
    if data_offset < HEADER_PAGE as u64 || !data_offset.is_multiple_of(HEADER_PAGE as u64) {
        return Err(Error::BadDataOffset);
    }
    let data_offset = usize::try_from(data_offset).map_err(|_| Error::LayoutOverflow)?;
    if kind == Kind::Pool && data_offset != pool_data_offset(slot_count)? {
        return Err(Error::BadDataOffset);
    }
    let end = (slot_count as usize)
        .checked_mul(slot_size as usize)
        .and_then(|n| n.checked_add(data_offset))
        .ok_or(Error::LayoutOverflow)?;
    if end > len {
        return Err(Error::RegionTooSmall);
    }
    Ok(Layout {
        kind,
        schema_id: unsafe { read_u64(base, OFF_SCHEMA_ID) },
        schema_version: unsafe { read_u32(base, OFF_SCHEMA_VERSION) },
        slot_size,
        slot_count,
        flags,
        data_offset,
        period_ns: unsafe { read_u64(base, OFF_PERIOD_NS) },
        max_age_ns: unsafe { read_u64(base, OFF_MAX_AGE_NS) },
        writer_id: unsafe { read_u64(base, OFF_WRITER_ID) },
        writer_epoch: unsafe { read_u64(base, OFF_WRITER_EPOCH) },
    })
}

/// The number of bytes the header declares, without attaching to the region.
///
/// This parses publisher-declared geometry; callers must compare it with the
/// kernel-authoritative mapped length from `SYS_SHM_INFO` before attaching.
///
/// # Safety
///
/// `base` must point at a readable header page that stays mapped.
pub unsafe fn declared_region_len(base: *const u8) -> Result<usize, Error> {
    if base.is_null() {
        return Err(Error::NullBase);
    }
    if !(base as usize).is_multiple_of(8) {
        return Err(Error::Unaligned);
    }
    let state = unsafe { (&*(base.add(OFF_STATE) as *const AtomicU32)).load(Ordering::Acquire) };
    if state == State::Initialising as u32 {
        return Err(Error::NotReady);
    }
    if state > State::Closed as u32 {
        return Err(Error::BadState);
    }
    let magic = unsafe { core::ptr::read_volatile(base as *const [u8; 8]) };
    if magic != MAGIC {
        return Err(Error::BadMagic);
    }
    let kind_raw = unsafe { read_u32(base, OFF_KIND) };
    let kind = Kind::from_raw(kind_raw).ok_or(Error::UnknownKind)?;
    let slot_size = unsafe { read_u32(base, OFF_SLOT_SIZE) };
    match kind {
        Kind::Pool if slot_size == 0 || !slot_size.is_multiple_of(8) => {
            return Err(Error::BadSlotSize);
        }
        Kind::Latest | Kind::Ring
            if slot_size < SAMPLE_HEADER as u32 || !slot_size.is_multiple_of(8) =>
        {
            return Err(Error::BadSlotSize);
        }
        _ => {}
    }
    let slot_count = unsafe { read_u32(base, OFF_SLOT_COUNT) };
    match kind {
        Kind::Latest if slot_count != LATEST_BUFFERS => return Err(Error::BadSlotCount),
        Kind::Ring if !slot_count.is_power_of_two() => return Err(Error::BadSlotCount),
        Kind::Pool if slot_count == 0 => return Err(Error::BadSlotCount),
        _ => {}
    }
    let data_offset = unsafe { read_u64(base, OFF_DATA_OFFSET) };
    if data_offset < HEADER_PAGE as u64 || !data_offset.is_multiple_of(HEADER_PAGE as u64) {
        return Err(Error::BadDataOffset);
    }
    let data_offset = usize::try_from(data_offset).map_err(|_| Error::LayoutOverflow)?;
    if kind == Kind::Pool && data_offset != pool_data_offset(slot_count)? {
        return Err(Error::BadDataOffset);
    }
    let end = (slot_count as usize)
        .checked_mul(slot_size as usize)
        .and_then(|n| n.checked_add(data_offset))
        .ok_or(Error::LayoutOverflow)?;
    if end > MAX_REGION_BYTES {
        return Err(Error::RegionTooLarge);
    }
    Ok(end)
}

/// A mapped bus region: raw base, validated length and immutable layout.
///
/// `Region` does not own the mapping.  The caller keeps the mapping alive for
/// at least as long as the region (the syscall-backed types in
/// [`crate::sys`] pair the two).  It is `Copy` because it is only a view.
#[derive(Clone, Copy, Debug)]
pub struct Region {
    base: *mut u8,
    len: usize,
    layout: Layout,
}

impl Region {
    /// Initialise a zero-filled region and publish `state = live`.
    ///
    /// # Safety
    ///
    /// `base` must point at `len` writable bytes owned by the caller, at
    /// least [`HEADER_PAGE`] and 8-byte aligned.  No other thread may touch
    /// the region until this returns.
    pub unsafe fn init(base: *mut u8, len: usize, config: Config) -> Result<Region, Error> {
        check_base(base, len, HEADER_PAGE)?;
        let layout = validate_config(config, len)?;
        // The kernel's SYS_SHM_CREATE zero-fills, but a caller may hand us a
        // reused buffer.  Clearing the header page makes a stale topic
        // impossible to mistake for a new one; slot contents are gated by
        // their seq word.
        unsafe { core::ptr::write_bytes(base, 0, HEADER_PAGE) };
        unsafe {
            core::ptr::copy_nonoverlapping(MAGIC.as_ptr(), base, MAGIC.len());
            write_u16(base, OFF_ABI_MAJOR, ABI_MAJOR);
            write_u16(base, OFF_ABI_MINOR, ABI_MINOR);
            write_u32(base, OFF_KIND, config.kind as u32);
            write_u64(base, OFF_SCHEMA_ID, config.schema_id);
            write_u32(base, OFF_SCHEMA_VERSION, config.schema_version);
            write_u32(base, OFF_SLOT_SIZE, config.slot_size);
            write_u32(base, OFF_SLOT_COUNT, config.slot_count);
            write_u32(base, OFF_FLAGS, config.flags);
            write_u64(base, OFF_DATA_OFFSET, layout.data_offset as u64);
            write_u64(base, OFF_WRITER_ID, config.writer_id);
            write_u64(base, OFF_WRITER_EPOCH, config.writer_epoch);
            write_u32(base, OFF_RESERVED, 0);
            write_u64(base, OFF_PERIOD_NS, config.period_ns);
            write_u64(base, OFF_MAX_AGE_NS, config.max_age_ns);
            write_u32(base, OFF_STATE, State::Initialising as u32);
            write_u32(base, OFF_NOTIFY, 0);
            write_u32(base, OFF_WAITERS, 0);
        }
        if config.kind == Kind::Pool {
            let metadata_bytes = config.slot_count as usize * POOL_META_BYTES;
            unsafe { core::ptr::write_bytes(base.add(POOL_META_OFFSET), 0, metadata_bytes) };
            for index in 0..config.slot_count {
                let meta = unsafe { base.add(POOL_META_OFFSET + index as usize * POOL_META_BYTES) };
                unsafe {
                    write_u32(meta, POOL_GENERATION_OFFSET, 1);
                    write_u32(meta, POOL_REFS_OFFSET, 0);
                    write_u32(meta, POOL_STATE_OFFSET, POOL_STATE_FREE);
                }
            }
        }
        // Everything above must be visible before the first `state = live`.
        fence(Ordering::Release);
        unsafe {
            (&*(base.add(OFF_STATE) as *const AtomicU32))
                .store(State::Live as u32, Ordering::Release);
        }
        Ok(Region { base, len, layout })
    }

    /// Attach to a region somebody else initialised.
    ///
    /// `len` is the number of mapped bytes the caller can prove.  When the
    /// region is still initialising (`state = 0`) and the header is not yet
    /// complete, this returns [`Error::NotReady`] so a caller can retry.
    ///
    /// # Safety
    ///
    /// `base` must point at at least `len` readable bytes, 8-byte aligned,
    /// and stay mapped for the region's lifetime.
    pub unsafe fn attach(base: *mut u8, len: usize, expected: Kind) -> Result<Region, Error> {
        check_base(base, len, HEADER_PAGE)?;
        let state =
            unsafe { (&*(base.add(OFF_STATE) as *const AtomicU32)).load(Ordering::Acquire) };
        if state == State::Initialising as u32 {
            return Err(Error::NotReady);
        }
        if state > State::Closed as u32 {
            return Err(Error::BadState);
        }
        let layout = read_layout(base, len, expected)?;
        Ok(Region { base, len, layout })
    }

    /// The validated header fields.
    pub const fn layout(&self) -> Layout {
        self.layout
    }

    /// Region base address.
    pub const fn base(&self) -> *mut u8 {
        self.base
    }

    /// Bytes the caller proved are mapped.
    pub const fn len(&self) -> usize {
        self.len
    }

    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    fn atomic_u32(&self, off: usize) -> &AtomicU32 {
        // Safety: `init`/`attach` require an 8-byte-aligned base and at least
        // HEADER_PAGE bytes, and every offset used here is within the header.
        unsafe { &*(self.base.add(off) as *const AtomicU32) }
    }

    #[inline]
    fn atomic_u64(&self, off: usize) -> &AtomicU64 {
        unsafe { &*(self.base.add(off) as *const AtomicU64) }
    }

    /// Current `state` word (0 initialising, 1 live, 2 closed).
    pub fn state(&self) -> u32 {
        self.atomic_u32(OFF_STATE).load(Ordering::Acquire)
    }

    pub fn is_live(&self) -> bool {
        self.state() == State::Live as u32
    }

    pub(crate) fn set_state(&self, state: State) {
        self.atomic_u32(OFF_STATE)
            .store(state as u32, Ordering::Release);
    }

    /// Address of the wait/wake word in the region header.
    pub fn notify_addr(&self) -> u64 {
        self.base as u64 + OFF_NOTIFY as u64
    }

    pub fn notify(&self) -> u32 {
        self.atomic_u32(OFF_NOTIFY).load(Ordering::Acquire)
    }

    /// Increment `notify`; returns the new value.
    pub(crate) fn bump_notify(&self) -> u32 {
        self.atomic_u32(OFF_NOTIFY)
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1)
    }

    /// The header's advisory `waiters` word.
    ///
    /// Subscribers are granted `READ` only (§7), so they cannot maintain this
    /// count.  The syscall-backed Kind 1 path therefore does not use it: a
    /// publish always wakes, and `SYS_WAIT`'s compare-and-park makes that
    /// race-free.  The word is still exposed for a future kernel-maintained
    /// count and for diagnostics.
    pub fn waiters(&self) -> u32 {
        self.atomic_u32(OFF_WAITERS).load(Ordering::Acquire)
    }

    /// Kind 1: index of the newest complete sample.
    pub fn latest_index(&self) -> u32 {
        self.atomic_u32(LATEST_INDEX_OFFSET).load(Ordering::Acquire)
    }

    /// Publish a new `latest` index; release so the slot writes are visible.
    pub(crate) fn set_latest_index(&self, index: u32) {
        self.atomic_u32(LATEST_INDEX_OFFSET)
            .store(index, Ordering::Release);
    }

    /// Kind 2: monotonic publish counter.
    pub fn head(&self) -> u64 {
        self.atomic_u64(RING_HEAD_OFFSET).load(Ordering::Acquire)
    }

    pub(crate) fn set_head(&self, head: u64) {
        self.atomic_u64(RING_HEAD_OFFSET)
            .store(head, Ordering::Release);
    }

    /// Address of slot `index`, or null when `index` is outside the validated
    /// layout.  Returning null keeps this safe accessor from manufacturing an
    /// out-of-bounds pointer in release builds.
    pub fn sample(&self, index: u32) -> *mut u8 {
        if index >= self.layout.slot_count {
            return core::ptr::null_mut();
        }
        unsafe {
            self.base
                .add(self.layout.data_offset + index as usize * self.layout.slot_size as usize)
        }
    }

    /// `seq` of slot `index` (0 when it has never been written or is invalid).
    pub fn sample_seq(&self, index: u32) -> u64 {
        let slot = self.sample(index);
        if slot.is_null() {
            return 0;
        }
        unsafe { slot_seq_atomic(slot).load(Ordering::Acquire) }
    }

    /// Write one complete sample into `index`.
    ///
    /// # Safety
    ///
    /// The region must be mapped read-write and the caller must hold exclusive
    /// writer access to slot `index`.
    pub unsafe fn write_sample(
        &self,
        index: u32,
        seq: u64,
        stamp_ns: u64,
        flags: u32,
        trace_id: u64,
        payload: &[u8],
    ) -> Result<(), Error> {
        if self.layout().kind == Kind::Pool {
            return Err(Error::UnsupportedKind);
        }
        let mut plan = SampleWrite::new(*self, index, seq, stamp_ns, flags, trace_id, payload)?;
        while plan.step()? {}
        Ok(())
    }

    /// Read one slot, copying at most `out.len()` payload bytes.
    ///
    /// `Torn` means the writer changed `seq` mid-copy; the caller decides
    /// whether to retry (Kind 1) or resynchronise (Kind 2).
    pub(crate) fn read_slot(&self, index: u32, out: &mut [u8]) -> Result<SlotRead, Error> {
        let mut plan = SampleRead::new(*self, index, out)?;
        loop {
            if let Some(result) = plan.step()? {
                fence(Ordering::Acquire);
                return Ok(result);
            }
        }
    }

    /// Mark the region closed and wake anyone sleeping on it.
    ///
    /// The wake is unconditional: `waiters` is advisory and is always zero on
    /// a subscriber mapping, which has `READ` only.
    pub(crate) fn close(&self) {
        self.set_state(State::Closed);
        self.bump_notify();
        crate::platform::wake_word(self.notify_addr(), u64::MAX);
    }
}

/// The separate Kind 2 tail region: `tail` at 0x00, `notify` at 0x08,
/// producer `waiters` at 0x0C, subscriber `waiters` at 0x10.
///
/// Both sides map it read-write because each owns different words: the
/// subscriber writes `tail` and `notify`, the publisher writes `waiters`
/// (producers parked for space).  A subscriber never gets write access to
/// payload memory, which is what §4.2 requires.
#[derive(Clone, Copy, Debug)]
pub struct TailRegion {
    base: *mut u8,
    len: usize,
}

impl TailRegion {
    /// Initialise a tail region (normally `SYS_SHM_CREATE` has already
    /// zero-filled it; this makes host buffers deterministic too).
    ///
    /// # Safety
    ///
    /// Same contract as [`Region::init`], with a 16-byte minimum.
    pub unsafe fn init(base: *mut u8, len: usize) -> Result<TailRegion, Error> {
        check_base(base, len, TAIL_MIN_BYTES)?;
        let region = TailRegion { base, len };
        // Atomic stores, not a bulk zero: a subscriber can be reading the
        // consume counter while a publisher restarts, so each live word is
        // reset with one release store instead of a `write_bytes` a reader
        // could observe half-way.
        region.atomic_u64(TAIL_OFFSET).store(0, Ordering::Release);
        region
            .atomic_u32(TAIL_NOTIFY_OFFSET)
            .store(0, Ordering::Release);
        region
            .atomic_u32(TAIL_WAITERS_OFFSET)
            .store(0, Ordering::Release);
        region
            .atomic_u32(TAIL_SUBSCRIBER_WAITERS_OFFSET)
            .store(0, Ordering::Release);
        Ok(region)
    }

    /// Attach to a tail region somebody else created.  The publisher needs
    /// write access because it owns the `waiters` word; the subscriber needs
    /// write access for `tail`/`notify`.
    ///
    /// # Safety
    ///
    /// Same contract as [`Region::attach`], with a 16-byte minimum.
    pub unsafe fn attach(base: *mut u8, len: usize) -> Result<TailRegion, Error> {
        check_base(base, len, TAIL_MIN_BYTES)?;
        Ok(TailRegion { base, len })
    }

    #[inline]
    fn atomic_u32(&self, off: usize) -> &AtomicU32 {
        unsafe { &*(self.base.add(off) as *const AtomicU32) }
    }

    #[inline]
    fn atomic_u64(&self, off: usize) -> &AtomicU64 {
        unsafe { &*(self.base.add(off) as *const AtomicU64) }
    }

    pub const fn base(&self) -> *mut u8 {
        self.base
    }

    pub const fn len(&self) -> usize {
        self.len
    }

    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn tail(&self) -> u64 {
        self.atomic_u64(TAIL_OFFSET).load(Ordering::Acquire)
    }

    pub(crate) fn set_tail(&self, tail: u64) {
        self.atomic_u64(TAIL_OFFSET).store(tail, Ordering::Release);
    }

    pub fn notify_addr(&self) -> u64 {
        self.base as u64 + TAIL_NOTIFY_OFFSET as u64
    }

    pub fn notify(&self) -> u32 {
        self.atomic_u32(TAIL_NOTIFY_OFFSET).load(Ordering::Acquire)
    }

    pub(crate) fn bump_notify(&self) -> u32 {
        self.atomic_u32(TAIL_NOTIFY_OFFSET)
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1)
    }

    pub fn waiters(&self) -> u32 {
        self.atomic_u32(TAIL_WAITERS_OFFSET).load(Ordering::Acquire)
    }

    pub(crate) fn add_waiter(&self) {
        self.atomic_u32(TAIL_WAITERS_OFFSET)
            .fetch_add(1, Ordering::AcqRel);
    }

    pub(crate) fn remove_waiter(&self) {
        self.atomic_u32(TAIL_WAITERS_OFFSET)
            .fetch_sub(1, Ordering::AcqRel);
    }

    pub fn subscriber_waiters(&self) -> u32 {
        self.atomic_u32(TAIL_SUBSCRIBER_WAITERS_OFFSET)
            .load(Ordering::Acquire)
    }

    pub(crate) fn add_subscriber_waiter(&self) {
        self.atomic_u32(TAIL_SUBSCRIBER_WAITERS_OFFSET)
            .fetch_add(1, Ordering::AcqRel);
    }

    pub(crate) fn remove_subscriber_waiter(&self) {
        self.atomic_u32(TAIL_SUBSCRIBER_WAITERS_OFFSET)
            .fetch_sub(1, Ordering::AcqRel);
    }

    /// Clear a count left by a dead consumer after exclusive tail ownership has
    /// transferred to its replacement.
    pub(crate) fn reset_subscriber_waiters(&self) {
        self.atomic_u32(TAIL_SUBSCRIBER_WAITERS_OFFSET)
            .store(0, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::Aligned;

    fn base<const N: usize>(buf: &mut Aligned<N>) -> *mut u8 {
        buf.0.as_mut_ptr()
    }

    #[test]
    fn region_header_layout_matches_spec() {
        assert_eq!(core::mem::size_of::<RegionHeader>(), 0x60);
        assert_eq!(core::mem::offset_of!(RegionHeader, magic), OFF_MAGIC);
        assert_eq!(
            core::mem::offset_of!(RegionHeader, abi_major),
            OFF_ABI_MAJOR
        );
        assert_eq!(
            core::mem::offset_of!(RegionHeader, abi_minor),
            OFF_ABI_MINOR
        );
        assert_eq!(core::mem::offset_of!(RegionHeader, kind), OFF_KIND);
        assert_eq!(
            core::mem::offset_of!(RegionHeader, schema_id),
            OFF_SCHEMA_ID
        );
        assert_eq!(
            core::mem::offset_of!(RegionHeader, schema_version),
            OFF_SCHEMA_VERSION
        );
        assert_eq!(
            core::mem::offset_of!(RegionHeader, slot_size),
            OFF_SLOT_SIZE
        );
        assert_eq!(
            core::mem::offset_of!(RegionHeader, slot_count),
            OFF_SLOT_COUNT
        );
        assert_eq!(core::mem::offset_of!(RegionHeader, flags), OFF_FLAGS);
        assert_eq!(
            core::mem::offset_of!(RegionHeader, data_offset),
            OFF_DATA_OFFSET
        );
        assert_eq!(
            core::mem::offset_of!(RegionHeader, writer_id),
            OFF_WRITER_ID
        );
        assert_eq!(
            core::mem::offset_of!(RegionHeader, writer_epoch),
            OFF_WRITER_EPOCH
        );
        assert_eq!(core::mem::offset_of!(RegionHeader, state), OFF_STATE);
        assert_eq!(core::mem::offset_of!(RegionHeader, notify), OFF_NOTIFY);
        assert_eq!(core::mem::offset_of!(RegionHeader, waiters), OFF_WAITERS);
        assert_eq!(core::mem::offset_of!(RegionHeader, reserved), OFF_RESERVED);
        assert_eq!(
            core::mem::offset_of!(RegionHeader, period_ns),
            OFF_PERIOD_NS
        );
        assert_eq!(
            core::mem::offset_of!(RegionHeader, max_age_ns),
            OFF_MAX_AGE_NS
        );
    }

    #[test]
    fn sample_header_layout_matches_spec() {
        assert_eq!(core::mem::size_of::<SampleHeader>(), SAMPLE_HEADER);
        assert_eq!(core::mem::offset_of!(SampleHeader, seq), 0x00);
        assert_eq!(core::mem::offset_of!(SampleHeader, stamp_ns), 0x08);
        assert_eq!(core::mem::offset_of!(SampleHeader, len), 0x10);
        assert_eq!(core::mem::offset_of!(SampleHeader, flags), 0x14);
        assert_eq!(core::mem::offset_of!(SampleHeader, trace_id), 0x18);
    }

    #[test]
    fn init_writes_every_field_at_its_spec_offset() {
        let mut buf = Aligned::<8192>::new();
        let config = Config::latest(0x1122_3344_5566_7788, 7, 64)
            .with_flags(FLAG_SINGLE_WRITER)
            .with_period_ns(1_000_000)
            .with_max_age_ns(50_000_000)
            .with_writer(42, 9);
        let region = unsafe { Region::init(base(&mut buf), 8192, config) }.unwrap();
        assert_eq!(
            region.layout(),
            Layout {
                kind: Kind::Latest,
                schema_id: 0x1122_3344_5566_7788,
                schema_version: 7,
                slot_size: 64,
                slot_count: 4,
                flags: FLAG_SINGLE_WRITER,
                data_offset: HEADER_PAGE,
                period_ns: 1_000_000,
                max_age_ns: 50_000_000,
                writer_id: 42,
                writer_epoch: 9,
            }
        );
        let bytes = &buf.0;
        assert_eq!(&bytes[OFF_MAGIC..OFF_MAGIC + 8], b"AIOSBUS\0");
        assert_eq!(
            u16::from_le_bytes(bytes[OFF_ABI_MAJOR..OFF_ABI_MAJOR + 2].try_into().unwrap()),
            ABI_MAJOR
        );
        assert_eq!(
            u16::from_le_bytes(bytes[OFF_ABI_MINOR..OFF_ABI_MINOR + 2].try_into().unwrap()),
            ABI_MINOR
        );
        assert_eq!(
            u32::from_le_bytes(bytes[OFF_KIND..OFF_KIND + 4].try_into().unwrap()),
            1
        );
        assert_eq!(
            u64::from_le_bytes(bytes[OFF_SCHEMA_ID..OFF_SCHEMA_ID + 8].try_into().unwrap()),
            0x1122_3344_5566_7788
        );
        assert_eq!(
            u32::from_le_bytes(bytes[OFF_SLOT_SIZE..OFF_SLOT_SIZE + 4].try_into().unwrap()),
            64
        );
        assert_eq!(
            u32::from_le_bytes(
                bytes[OFF_SLOT_COUNT..OFF_SLOT_COUNT + 4]
                    .try_into()
                    .unwrap()
            ),
            4
        );
        assert_eq!(
            u64::from_le_bytes(
                bytes[OFF_DATA_OFFSET..OFF_DATA_OFFSET + 8]
                    .try_into()
                    .unwrap()
            ),
            4096
        );
        assert_eq!(
            u32::from_le_bytes(bytes[OFF_STATE..OFF_STATE + 4].try_into().unwrap()),
            State::Live as u32
        );
        assert_eq!(
            u32::from_le_bytes(bytes[OFF_NOTIFY..OFF_NOTIFY + 4].try_into().unwrap()),
            0
        );
        assert_eq!(
            u32::from_le_bytes(bytes[OFF_RESERVED..OFF_RESERVED + 4].try_into().unwrap()),
            0
        );
        assert_eq!(
            u64::from_le_bytes(bytes[OFF_PERIOD_NS..OFF_PERIOD_NS + 8].try_into().unwrap()),
            1_000_000
        );
        assert_eq!(
            u64::from_le_bytes(
                bytes[OFF_MAX_AGE_NS..OFF_MAX_AGE_NS + 8]
                    .try_into()
                    .unwrap()
            ),
            50_000_000
        );
    }

    #[test]
    fn declared_region_len_is_the_header_geometry() {
        let mut buf = Aligned::<8192>::new();
        unsafe { Region::init(base(&mut buf), 8192, Config::ring(1, 1, 64, 8)) }.unwrap();
        let len = unsafe { declared_region_len(buf.0.as_ptr()) }.unwrap();
        assert_eq!(len, HEADER_PAGE + 8 * 64);
    }

    #[test]
    fn declared_region_len_is_not_ready_on_a_blank_page() {
        let buf = Aligned::<8192>::new();
        let err = unsafe { declared_region_len(buf.0.as_ptr()) }.unwrap_err();
        assert_eq!(err, Error::NotReady);
    }

    #[test]
    fn attach_rejects_a_foreign_magic() {
        let mut buf = Aligned::<8192>::new();
        unsafe { Region::init(base(&mut buf), 8192, Config::latest(1, 1, 64)) }.unwrap();
        buf.0[OFF_MAGIC] = b'X';
        let err = unsafe { Region::attach(base(&mut buf), 8192, Kind::Latest) }.unwrap_err();
        assert_eq!(err, Error::BadMagic);
    }

    #[test]
    fn attach_rejects_a_short_region() {
        let mut buf = Aligned::<8192>::new();
        let err = unsafe { Region::attach(base(&mut buf), 4095, Kind::Latest) }.unwrap_err();
        assert_eq!(err, Error::RegionTooSmall);
    }

    #[test]
    fn attach_rejects_the_wrong_kind() {
        let mut buf = Aligned::<8192>::new();
        unsafe { Region::init(base(&mut buf), 8192, Config::latest(1, 1, 64)) }.unwrap();
        let err = unsafe { Region::attach(base(&mut buf), 8192, Kind::Ring) }.unwrap_err();
        assert_eq!(err, Error::KindMismatch);
    }

    #[test]
    fn attach_rejects_an_unaligned_base() {
        let mut buf = Aligned::<8192>::new();
        let err =
            unsafe { Region::attach(buf.0.as_mut_ptr().add(1), 8192, Kind::Latest) }.unwrap_err();
        assert_eq!(err, Error::Unaligned);
    }

    #[test]
    fn init_rejects_kind1_without_four_buffers() {
        let mut buf = Aligned::<8192>::new();
        let mut config = Config::latest(1, 1, 64);
        config.slot_count = 2;
        let err = unsafe { Region::init(base(&mut buf), 8192, config) }.unwrap_err();
        assert_eq!(err, Error::BadSlotCount);
    }

    #[test]
    fn init_rejects_a_non_power_of_two_ring() {
        let mut buf = Aligned::<8192>::new();
        let err =
            unsafe { Region::init(base(&mut buf), 8192, Config::ring(1, 1, 64, 3)) }.unwrap_err();
        assert_eq!(err, Error::BadSlotCount);
    }

    #[test]
    fn init_rejects_a_slot_smaller_than_the_sample_header() {
        let mut buf = Aligned::<8192>::new();
        let err =
            unsafe { Region::init(base(&mut buf), 8192, Config::latest(1, 1, 16)) }.unwrap_err();
        assert_eq!(err, Error::BadSlotSize);
    }

    #[test]
    fn init_rejects_unknown_flag_bits() {
        let mut buf = Aligned::<8192>::new();
        let config = Config::latest(1, 1, 64).with_flags(0x80);
        let err = unsafe { Region::init(base(&mut buf), 8192, config) }.unwrap_err();
        assert_eq!(err, Error::BadFlags);
    }

    #[test]
    fn init_rejects_a_region_too_small_for_its_slots() {
        let mut buf = Aligned::<8192>::new();
        let err =
            unsafe { Region::init(base(&mut buf), 4096, Config::latest(1, 1, 64)) }.unwrap_err();
        assert_eq!(err, Error::RegionTooSmall);
    }

    #[test]
    fn attach_reports_not_ready_while_the_header_is_blank() {
        let mut buf = Aligned::<8192>::new();
        // A zero-filled page is exactly what a subscriber can see before the
        // publisher has written the magic; state is 0, so it must be NotReady,
        // not a hard BadMagic.
        let err = unsafe { Region::attach(base(&mut buf), 8192, Kind::Latest) }.unwrap_err();
        assert_eq!(err, Error::NotReady);
    }

    #[test]
    fn attach_and_declared_len_refuse_initialising_region_even_with_valid_geometry() {
        let mut buf = Aligned::<8192>::new();
        let config = Config::latest(0x1234, 1, 64).with_max_age_ns(50_000_000);
        let region = unsafe { Region::init(base(&mut buf), 8192, config) }.unwrap();
        // Simulate a publisher that has written `MAGIC..DATA_OFFSET` while
        // `OFF_STATE` is still `State::Initialising` (0).
        region.set_state(State::Initialising);
        assert_eq!(
            unsafe { declared_region_len(buf.0.as_ptr()) }.unwrap_err(),
            Error::NotReady
        );
        assert_eq!(
            unsafe { Region::attach(base(&mut buf), 8192, Kind::Latest) }.unwrap_err(),
            Error::NotReady
        );
    }

    #[test]
    fn sample_write_tombstones_seq_until_final_release_store() {
        let mut buf = Aligned::<8192>::new();
        let region =
            unsafe { Region::init(base(&mut buf), 8192, Config::latest(1, 1, 64)) }.unwrap();
        unsafe { region.write_sample(0, 1, 100, 0, 1, &[0xAA, 0xBB]) }.unwrap();
        assert_eq!(region.sample_seq(0), 1);

        let mut plan = SampleWrite::new(region, 0, 2, 200, 0, 2, &[0xCC, 0xDD]).unwrap();
        // Step 0 must immediately zero `seq` before modifying header/payload.
        assert!(plan.step().unwrap());
        assert_eq!(region.sample_seq(0), 0);
        let mut out = [0u8; 8];
        assert_eq!(region.read_slot(0, &mut out).unwrap(), SlotRead::Empty);

        // Steps 1..=6 write header fields and payload bytes while `seq` stays 0.
        for _ in 1..=6 {
            assert!(plan.step().unwrap());
            assert_eq!(region.sample_seq(0), 0);
        }
        // Final step publishes `seq = 2`.
        assert!(!plan.step().unwrap());
        assert_eq!(region.sample_seq(0), 2);
        match region.read_slot(0, &mut out).unwrap() {
            SlotRead::Sample(info) => {
                assert_eq!(info.seq, 2);
                assert_eq!(&out[..info.len], &[0xCC, 0xDD]);
            }
            other => panic!("expected complete sample, got {other:?}"),
        }
    }

    #[test]
    fn close_marks_the_region_closed() {
        let mut buf = Aligned::<8192>::new();
        let region =
            unsafe { Region::init(base(&mut buf), 8192, Config::latest(1, 1, 64)) }.unwrap();
        assert!(region.is_live());
        region.close();
        assert_eq!(region.state(), State::Closed as u32);
    }

    #[test]
    fn pool_geometry_reserves_metadata_before_page_aligned_frames() {
        let config = Config::pool(1, 1, 64, 4);
        assert_eq!(config.required_bytes().unwrap(), 8192 + 4 * 64);
        let mut buf = Aligned::<16384>::new();
        let region = unsafe { Region::init(base(&mut buf), 16384, config) }.unwrap();
        assert_eq!(region.layout().kind, Kind::Pool);
        assert_eq!(region.layout().data_offset, 8192);
        assert_eq!(region.layout().payload_capacity(), 64);
        assert_eq!(
            region.sample(3) as usize,
            base(&mut buf) as usize + 8192 + 3 * 64
        );
        for index in 0..4 {
            let meta = unsafe { base(&mut buf).add(POOL_META_OFFSET + index * POOL_META_BYTES) };
            assert_eq!(unsafe { read_u32(meta, POOL_GENERATION_OFFSET) }, 1);
            assert_eq!(unsafe { read_u32(meta, POOL_REFS_OFFSET) }, 0);
            assert_eq!(
                unsafe { read_u32(meta, POOL_STATE_OFFSET) },
                POOL_STATE_FREE
            );
        }
        let attached = unsafe { Region::attach(base(&mut buf), 16384, Kind::Pool) }.unwrap();
        assert_eq!(attached.layout(), region.layout());
    }

    #[test]
    fn pool_declared_length_includes_metadata_and_frames() {
        let mut buf = Aligned::<16384>::new();
        unsafe { Region::init(base(&mut buf), 16384, Config::pool(1, 1, 64, 4)) }.unwrap();
        assert_eq!(
            unsafe { declared_region_len(base(&mut buf)) }.unwrap(),
            8448
        );
    }

    #[test]
    fn pool_rejects_zero_frames_zero_count_and_non_aligned_sizes() {
        let mut buf = Aligned::<16384>::new();
        for config in [
            Config::pool(1, 1, 0, 4),
            Config::pool(1, 1, 63, 4),
            Config::pool(1, 1, 64, 0),
        ] {
            let err = unsafe { Region::init(base(&mut buf), 16384, config) }.unwrap_err();
            if config.slot_size == 0 || config.slot_size == 63 {
                assert_eq!(err, Error::BadSlotSize);
            } else {
                assert_eq!(err, Error::BadSlotCount);
            }
        }
    }

    #[test]
    fn invalid_slot_indices_never_manufacture_an_out_of_bounds_pointer() {
        let mut buf = Aligned::<8192>::new();
        let region =
            unsafe { Region::init(base(&mut buf), 8192, Config::latest(1, 1, 64)) }.unwrap();
        assert!(region.sample(LATEST_BUFFERS).is_null());
        assert_eq!(region.sample_seq(LATEST_BUFFERS), 0);
        assert_eq!(
            unsafe { region.write_sample(LATEST_BUFFERS, 1, 0, 0, 0, b"x") },
            Err(Error::Corrupt)
        );
        let mut out = [0u8; 8];
        assert_eq!(
            region.read_slot(LATEST_BUFFERS, &mut out),
            Err(Error::Corrupt)
        );
    }

    #[test]
    fn pool_frames_reject_sample_header_helpers() {
        let mut buf = Aligned::<16384>::new();
        let region =
            unsafe { Region::init(base(&mut buf), 16384, Config::pool(1, 1, 4096, 1)) }.unwrap();
        assert_eq!(
            unsafe { region.write_sample(0, 1, 0, 0, 0, &[0u8; 4096]) },
            Err(Error::UnsupportedKind)
        );
        let mut out = [0u8; 8];
        assert_eq!(region.read_slot(0, &mut out), Err(Error::UnsupportedKind));
    }

    #[test]
    fn pool_attach_rejects_a_forged_data_offset() {
        let mut buf = Aligned::<16384>::new();
        unsafe { Region::init(base(&mut buf), 16384, Config::pool(1, 1, 64, 4)) }.unwrap();
        unsafe { write_u64(base(&mut buf), OFF_DATA_OFFSET, HEADER_PAGE as u64) };
        let err = unsafe { Region::attach(base(&mut buf), 16384, Kind::Pool) }.unwrap_err();
        assert_eq!(err, Error::BadDataOffset);
    }

    #[test]
    fn tail_region_has_its_documented_words() {
        let mut buf = Aligned::<8192>::new();
        let tail = unsafe { TailRegion::init(base(&mut buf), 8192) }.unwrap();
        assert_eq!(tail.tail(), 0);
        assert_eq!(tail.notify(), 0);
        assert_eq!(tail.waiters(), 0);
        tail.set_tail(17);
        assert_eq!(tail.tail(), 17);
        assert_eq!(tail.bump_notify(), 1);
        tail.add_waiter();
        assert_eq!(tail.waiters(), 1);
        tail.remove_waiter();
        assert_eq!(tail.waiters(), 0);
        tail.add_subscriber_waiter();
        assert_eq!(tail.subscriber_waiters(), 1);
        tail.remove_subscriber_waiter();
        assert_eq!(tail.subscriber_waiters(), 0);
        tail.add_subscriber_waiter();
        tail.reset_subscriber_waiters();
        assert_eq!(tail.subscriber_waiters(), 0);
        assert_eq!(
            tail.notify_addr(),
            base(&mut buf) as u64 + TAIL_NOTIFY_OFFSET as u64
        );
    }
}
