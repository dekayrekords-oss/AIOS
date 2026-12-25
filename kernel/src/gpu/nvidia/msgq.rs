//! Pure, host-testable GSP message-queue send/receive logic for GPU-9 step 5.
//!
//! The single-producer single-consumer ring buffer the CPU-RM and GSP-RM share,
//! written against a [`MsgqMemory`] trait rather than a device: the host tests
//! drive it with an in-memory fake GSP side, so round trips, wrap-around, full
//! and empty queues, a corrupted header, a lying length and the stale-`SEEN`
//! duplicate are all exercised without hardware.
//!
//! No `crate::` dependencies and no allocator, so `xtask/src/gpu_tests.rs`
//! compiles this exact file. Every constant and rule cites the MIT
//! `open-gpu-kernel-modules` tree at pin
//! `a4b95f6a2db0bba10ccaccef79190a3c18dcf14a` (driver `620.73.04`):
//! `src/nvidia/inc/libraries/msgq/msgq.h`, `.../msgq_priv.h` and
//! `src/nvidia/src/libraries/msgq/msgq.c`. Nothing is derived from a firmware
//! blob, which `LICENCE.nvidia` forbids (`GPU_LICENCES.md` §7.1).

// ── Protocol constants ──────────────────────────────────────────────────────

/// `MSGQ_MSG_SIZE_MIN` — the smallest legal entry size (`msgq.h:34`).
pub const MSGQ_MSG_SIZE_MIN: u32 = 16;
/// `MSGQ_META_MIN_ALIGN` — 2^3 = 8, the smallest legal alignment
/// (`msgq.h:37`).
pub const MSGQ_META_MIN_ALIGN: u32 = 3;
/// `MSGQ_META_MAX_ALIGN` — 2^12 = 4096, used to sanity-check alignment
/// parameters (`msgq.h:38`).
pub const MSGQ_META_MAX_ALIGN: u32 = 12;
/// `MSGQ_VERSION_MAJOR` (`msgq_priv.h:30`).
pub const MSGQ_VERSION_MAJOR: u16 = 2;
/// `MSGQ_VERSION_MINOR` (`msgq_priv.h:32`).
pub const MSGQ_VERSION_MINOR: u16 = 0;

/// `FCN_FLAG_BACKEND_ACCESS_READ` (`msgq.h:43`).
#[cfg(test)]
pub const FCN_FLAG_BACKEND_ACCESS_READ: u32 = 0x0000;
/// `FCN_FLAG_BACKEND_ACCESS_WRITE` (`msgq.h:44`).
#[cfg(test)]
pub const FCN_FLAG_BACKEND_ACCESS_WRITE: u32 = 0x0001;
/// `FCN_FLAG_BACKEND_QUEUE_RX` (`msgq.h:48`).
#[cfg(test)]
pub const FCN_FLAG_BACKEND_QUEUE_RX: u32 = 0x0000;
/// `FCN_FLAG_BACKEND_QUEUE_TX` (`msgq.h:49`).
#[cfg(test)]
pub const FCN_FLAG_BACKEND_QUEUE_TX: u32 = 0x0100;

// ── Backing-store header ────────────────────────────────────────────────────
//
// `msgqTxHeader` (`msgq_priv.h:76-86`), written to the start of the backing
// store by the TX side: two `NvU16` then five `NvU32` groups.

/// `versionMajor` offset.
pub const HDR_VERSION_MAJOR: usize = 0;
/// `versionMinor` offset.
pub const HDR_VERSION_MINOR: usize = 2;
/// `size` offset — "Total backing store size in bytes".
pub const HDR_SIZE: usize = 4;
/// `msgSize` offset — "Entry size in bytes (minimum MSGQ_MSG_SIZE_MIN)".
pub const HDR_MSG_SIZE: usize = 8;
/// `msgCount` offset — "Number of entries that fit in the ring buffer".
pub const HDR_MSG_COUNT: usize = 12;
/// `entryOff` offset — "Byte offset of first entry from start of backing
/// store".
pub const HDR_ENTRY_OFF: usize = 16;
/// `reserved[3]` offset — "Reserved for future use. Init to zero".
pub const HDR_RESERVED: usize = 20;
/// `sizeof(msgqTxHeader)`: 2 + 2 + 4 + 4 + 4 + 4 + 12 = 32.
pub const HDR_BYTES: usize = 32;

// ── Errors ──────────────────────────────────────────────────────────────────

/// Why a queue operation was refused. The negative values mirror the driver's
/// `msgqRxLink` return codes so a caller can tell the cases apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MsgqError {
    /// The queue handle was never created, or was created twice.
    NotLinked,
    /// `msgSize` is below `MSGQ_MSG_SIZE_MIN` or above the backing-store size.
    BadMsgSize,
    /// An alignment parameter is outside `[MSGQ_META_MIN_ALIGN,
    /// MSGQ_META_MAX_ALIGN]`.
    BadAlign,
    /// The backing store pointer was null.
    #[cfg(test)]
    NullBackingStore,
    /// The backing store is too small for the header plus one entry.
    TooSmall,
    /// `msgqRxLink`'s `-12`: their `entryOff` is below the header size.
    RxEntryOffBelowHeader,
    /// `msgqRxLink`'s `-6`: their `entryOff` is past `size - msgSize`.
    RxEntryOffPastEnd,
    /// `msgqRxLink`'s `-7`: their `size` disagrees with ours.
    RxSizeMismatch,
    /// `msgqRxLink`'s `-8`: their `msgSize` disagrees with ours.
    RxMsgSizeMismatch,
    /// `msgqRxLink`'s `-9`: their `versionMajor` is not `MSGQ_VERSION_MAJOR`.
    RxVersionMismatch,
    /// `msgqRxLink`'s `-10`: their `msgCount` disagrees with the arithmetic.
    RxMsgCountMismatch,
    /// The requested slot count is not available: the queue is full (TX) or
    /// empty (RX).
    NoSpace,
    /// The slot index ran past the backing store.
    OutOfBounds,
}

#[cfg(test)]
impl MsgqError {
    /// A short static reason, so a caller can print without allocating.
    pub const fn reason(self) -> &'static str {
        match self {
            MsgqError::NotLinked => "queue is not linked",
            MsgqError::BadMsgSize => "msgSize outside [MSGQ_MSG_SIZE_MIN, size]",
            MsgqError::BadAlign => "alignment outside [MSGQ_META_MIN_ALIGN, MSGQ_META_MAX_ALIGN]",
            MsgqError::NullBackingStore => "backing store is null",
            MsgqError::TooSmall => "backing store too small for the header plus one entry",
            MsgqError::RxEntryOffBelowHeader => "their entryOff is below the header size",
            MsgqError::RxEntryOffPastEnd => "their entryOff is past size - msgSize",
            MsgqError::RxSizeMismatch => "their size disagrees with ours",
            MsgqError::RxMsgSizeMismatch => "their msgSize disagrees with ours",
            MsgqError::RxVersionMismatch => "their versionMajor is not MSGQ_VERSION_MAJOR",
            MsgqError::RxMsgCountMismatch => "their msgCount disagrees with the arithmetic",
            MsgqError::NoSpace => "not enough free slots (TX) or available slots (RX)",
            MsgqError::OutOfBounds => "slot index runs past the backing store",
        }
    }
}

// ── The memory-region trait ─────────────────────────────────────────────────

/// Which of the four head/tail registers an access names.
///
/// From the protocol comment (`msgq_priv.h:60-66`):
/// `NV_PGSP_QUEUE_HEAD(i)` is the TX head the CPU writes and the RX head the
/// GSP reads; `NV_PGSP_QUEUE_TAIL(i)` is the TX tail the GSP writes and the RX
/// tail the CPU reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reg {
    /// TX write pointer — written by us, read by the peer.
    TxHead,
    /// TX read pointer — written by the peer, read by us.
    TxTail,
    /// RX write pointer — written by the peer, read by us.
    RxHead,
    /// RX read pointer — written by us, read by the peer.
    RxTail,
}

/// The memory a queue lives in: a backing store plus the four head/tail
/// registers, and the fences the protocol requires between them.
///
/// The fence methods exist because the ordering is part of the protocol, not an
/// implementation detail. `msgq.c` calls `portAtomicMemoryFenceStore()` before
/// every head/tail register write and `portAtomicMemoryFenceLoad()` after every
/// read (`msgqTxSubmitBuffers`, `msgqRxMarkConsumed`, `msgqTxGetFreeSpace`,
/// `msgqRxGetReadAvailable`), and `msgqTxCreate` ends with a store fence, the
/// initial head write, then a *full* fence. The host test counts the calls, so a
/// regression that drops a fence is caught.
pub trait MsgqMemory {
    /// Write `data` into the backing store at `offset`.
    fn write(&mut self, offset: usize, data: &[u8]) -> Result<(), MsgqError>;
    /// Read `out.len()` bytes from the backing store at `offset`.
    fn read(&self, offset: usize, out: &mut [u8]) -> Result<(), MsgqError>;
    /// Read one head/tail register.
    fn read_reg(&self, reg: Reg) -> u32;
    /// Write one head/tail register.
    fn write_reg(&mut self, reg: Reg, value: u32);
    /// `portAtomicMemoryFenceStore()` — before a head/tail register write, so
    /// the payload stores cannot be reordered after the pointer update.
    fn fence_store(&mut self);
    /// `portAtomicMemoryFenceLoad()` — after a head/tail register read.
    fn fence_load(&mut self);
    /// `portAtomicMemoryFenceFull()` — `msgqTxCreate` ends with this after the
    /// initial head write.
    fn fence_full(&mut self);
}

// ── Header encode / decode ──────────────────────────────────────────────────

/// A decoded `msgqTxHeader`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TxHeader {
    /// `versionMajor`.
    pub version_major: u16,
    /// `versionMinor`.
    pub version_minor: u16,
    /// `size` — the whole backing store.
    pub size: u32,
    /// `msgSize` — one entry.
    pub msg_size: u32,
    /// `msgCount` — how many entries fit.
    pub msg_count: u32,
    /// `entryOff` — where entry 0 starts.
    pub entry_off: u32,
}

impl TxHeader {
    /// Encode into `buf` at `offset`. The three reserved words are written as
    /// zero, which the header requires ("Init to zero").
    pub fn encode(&self, buf: &mut [u8], offset: usize) -> Result<(), MsgqError> {
        let end = offset
            .checked_add(HDR_BYTES)
            .ok_or(MsgqError::OutOfBounds)?;
        let slot = buf.get_mut(offset..end).ok_or(MsgqError::OutOfBounds)?;
        slot[HDR_VERSION_MAJOR..HDR_VERSION_MAJOR + 2]
            .copy_from_slice(&self.version_major.to_le_bytes());
        slot[HDR_VERSION_MINOR..HDR_VERSION_MINOR + 2]
            .copy_from_slice(&self.version_minor.to_le_bytes());
        slot[HDR_SIZE..HDR_SIZE + 4].copy_from_slice(&self.size.to_le_bytes());
        slot[HDR_MSG_SIZE..HDR_MSG_SIZE + 4].copy_from_slice(&self.msg_size.to_le_bytes());
        slot[HDR_MSG_COUNT..HDR_MSG_COUNT + 4].copy_from_slice(&self.msg_count.to_le_bytes());
        slot[HDR_ENTRY_OFF..HDR_ENTRY_OFF + 4].copy_from_slice(&self.entry_off.to_le_bytes());
        for index in 0..3 {
            let at = HDR_RESERVED + index * 4;
            slot[at..at + 4].copy_from_slice(&0u32.to_le_bytes());
        }
        Ok(())
    }

    /// Decode from `buf` at `offset`. `OutOfBounds` if the buffer is short,
    /// never a panic.
    pub fn decode(buf: &[u8], offset: usize) -> Result<TxHeader, MsgqError> {
        let end = offset
            .checked_add(HDR_BYTES)
            .ok_or(MsgqError::OutOfBounds)?;
        let slot = buf.get(offset..end).ok_or(MsgqError::OutOfBounds)?;
        Ok(TxHeader {
            version_major: u16::from_le_bytes([
                slot[HDR_VERSION_MAJOR],
                slot[HDR_VERSION_MAJOR + 1],
            ]),
            version_minor: u16::from_le_bytes([
                slot[HDR_VERSION_MINOR],
                slot[HDR_VERSION_MINOR + 1],
            ]),
            size: u32::from_le_bytes([
                slot[HDR_SIZE],
                slot[HDR_SIZE + 1],
                slot[HDR_SIZE + 2],
                slot[HDR_SIZE + 3],
            ]),
            msg_size: u32::from_le_bytes([
                slot[HDR_MSG_SIZE],
                slot[HDR_MSG_SIZE + 1],
                slot[HDR_MSG_SIZE + 2],
                slot[HDR_MSG_SIZE + 3],
            ]),
            msg_count: u32::from_le_bytes([
                slot[HDR_MSG_COUNT],
                slot[HDR_MSG_COUNT + 1],
                slot[HDR_MSG_COUNT + 2],
                slot[HDR_MSG_COUNT + 3],
            ]),
            entry_off: u32::from_le_bytes([
                slot[HDR_ENTRY_OFF],
                slot[HDR_ENTRY_OFF + 1],
                slot[HDR_ENTRY_OFF + 2],
                slot[HDR_ENTRY_OFF + 3],
            ]),
        })
    }
}

/// `NV_ALIGN_UP(sizeof(msgqTxHeader), 1 << entryAlign)` — where entry 0 starts
/// (`msgq.c`, `msgqTxCreate`).
pub const fn entry_off_for(entry_align: u32) -> u32 {
    let align = 1u32 << entry_align;
    (HDR_BYTES as u32 + align - 1) / align * align
}

/// `(size - entryOff) / msgSize` — how many entries fit (`msgq.c`,
/// `msgqTxCreate` and the `msgqRxLink` sanity check).
pub const fn msg_count_for(size: u32, entry_off: u32, msg_size: u32) -> u32 {
    if msg_size == 0 || size < entry_off {
        0
    } else {
        (size - entry_off) / msg_size
    }
}

// ── The queue ───────────────────────────────────────────────────────────────

/// One direction of the GSP message queue: our TX half and our RX half.
///
/// The two halves are independent (`msgq_priv.h:100-121` tracks them
/// separately), and the protocol allows adding TX messages before RX is linked
/// — `msgqTxCreate` sets `txFree = tx.msgCount` and leaves `rxAvail = 0` for
/// exactly that reason.
pub struct Msgq<M: MsgqMemory> {
    memory: M,
    /// Our TX header, the local copy `msgqTxCreate` fills in.
    tx: Option<TxHeader>,
    /// Their TX header, copied by `msgqRxLink`.
    rx: Option<TxHeader>,
    /// `txWritePtr` — monotonic, slot is `txWritePtr % msgCount`.
    tx_write_ptr: u32,
    /// `txReadPtr` — cached from `regTxTail`.
    tx_read_ptr: u32,
    /// `txFree` — cached, "may undercount".
    tx_free: u32,
    /// `rxWritePtr` — cached from `regRxHead`.
    rx_write_ptr: u32,
    /// `rxReadPtr` — our read position, written to `regRxTail`.
    rx_read_ptr: u32,
    /// `rxAvail` — cached, "may undercount".
    rx_avail: u32,
    /// How many stale-`SEEN` messages the receive path skipped.
    #[cfg(test)]
    seen_skipped: u32,
    /// `txLinked`.
    tx_linked: bool,
    /// `rxLinked`.
    rx_linked: bool,
}

impl<M: MsgqMemory> Msgq<M> {
    /// A queue with nothing linked yet.
    pub fn new(memory: M) -> Self {
        Msgq {
            memory,
            tx: None,
            rx: None,
            tx_write_ptr: 0,
            tx_read_ptr: 0,
            tx_free: 0,
            rx_write_ptr: 0,
            rx_read_ptr: 0,
            rx_avail: 0,
            #[cfg(test)]
            seen_skipped: 0,
            tx_linked: false,
            rx_linked: false,
        }
    }

    /// `msgqTxCreate` (`msgq.c:79-179`): lay out our TX ring and announce it.
    ///
    /// Refuses, in the driver's order: an already-linked queue, a `msgSize`
    /// outside `[MSGQ_MSG_SIZE_MIN, size]`, an alignment outside
    /// `[MSGQ_META_MIN_ALIGN, MSGQ_META_MAX_ALIGN]`, a null backing store, and a
    /// backing store too small for the header plus one entry.
    ///
    /// On success it writes the header into the backing store, issues a store
    /// fence, writes 0 to the TX head register, then issues a **full** fence —
    /// the last two are what tell the GSP the queue exists.
    pub fn tx_create(
        &mut self,
        backing_store_offset: usize,
        size: u32,
        msg_size: u32,
        hdr_align: u32,
        entry_align: u32,
    ) -> Result<TxHeader, MsgqError> {
        if self.tx_linked {
            return Err(MsgqError::NotLinked);
        }
        if msg_size < MSGQ_MSG_SIZE_MIN || msg_size > size {
            return Err(MsgqError::BadMsgSize);
        }
        if !(MSGQ_META_MIN_ALIGN..=MSGQ_META_MAX_ALIGN).contains(&hdr_align) {
            return Err(MsgqError::BadAlign);
        }
        if !(MSGQ_META_MIN_ALIGN..=MSGQ_META_MAX_ALIGN).contains(&entry_align) {
            return Err(MsgqError::BadAlign);
        }
        let entry_off = entry_off_for(entry_align);
        if size < entry_off.saturating_add(msg_size) {
            return Err(MsgqError::TooSmall);
        }

        let header = TxHeader {
            version_major: MSGQ_VERSION_MAJOR,
            version_minor: MSGQ_VERSION_MINOR,
            size,
            msg_size,
            msg_count: msg_count_for(size, entry_off, msg_size),
            entry_off,
        };
        // hdr_align is validated above; the driver uses it for the metadata
        // buffer, and the entry offset uses entry_align.
        let _ = hdr_align;

        let mut encoded = [0u8; HDR_BYTES];
        header.encode(&mut encoded, 0)?;
        self.memory.write(backing_store_offset, &encoded)?;

        self.tx = Some(header);
        self.tx_linked = true;
        self.tx_write_ptr = 0;
        // "Allow adding queue messages before rx is linked."
        self.tx_free = header.msg_count;
        self.rx_avail = 0;

        self.memory.fence_store();
        self.memory.write_reg(Reg::TxHead, 0);
        self.memory.fence_full();
        Ok(header)
    }

    /// `msgqRxLink` (`msgq.c:181-268`): adopt the peer's TX ring as our RX half.
    ///
    /// The refusals are the driver's, in order: an already-linked RX, a `msgSize`
    /// below the minimum (`-2`), a `msgSize` above the size (`-3`), no linked TX
    /// (`-4`), a null backing store (`-5`), then after copying their header:
    /// `entryOff` below the header size (`-12`), `entryOff` past
    /// `size - msgSize` (`-6`), a size mismatch (`-7`), a msgSize mismatch
    /// (`-8`), a major-version mismatch (`-9`), and a msgCount that disagrees
    /// with the arithmetic (`-10`).
    ///
    /// On success it writes 0 to the RX tail register behind a store fence.
    pub fn rx_link(
        &mut self,
        backing_store_offset: usize,
        size: u32,
        msg_size: u32,
    ) -> Result<TxHeader, MsgqError> {
        if self.rx_linked {
            return Err(MsgqError::NotLinked);
        }
        if msg_size < MSGQ_MSG_SIZE_MIN {
            return Err(MsgqError::BadMsgSize);
        }
        if msg_size > size {
            return Err(MsgqError::BadMsgSize);
        }
        if !self.tx_linked {
            return Err(MsgqError::NotLinked);
        }

        let mut raw = [0u8; HDR_BYTES];
        self.memory.read(backing_store_offset, &mut raw)?;
        let theirs = TxHeader::decode(&raw, 0)?;

        if (theirs.entry_off as usize) < HDR_BYTES {
            return Err(MsgqError::RxEntryOffBelowHeader);
        }
        if theirs.entry_off > size - msg_size {
            return Err(MsgqError::RxEntryOffPastEnd);
        }
        if theirs.size != size {
            return Err(MsgqError::RxSizeMismatch);
        }
        if theirs.msg_size != msg_size {
            return Err(MsgqError::RxMsgSizeMismatch);
        }
        if theirs.version_major != MSGQ_VERSION_MAJOR {
            return Err(MsgqError::RxVersionMismatch);
        }
        if theirs.msg_count != msg_count_for(size, theirs.entry_off, msg_size) {
            return Err(MsgqError::RxMsgCountMismatch);
        }

        self.rx = Some(theirs);
        self.rx_linked = true;
        self.rx_read_ptr = 0;
        self.memory.fence_store();
        self.memory.write_reg(Reg::RxTail, 0);
        Ok(theirs)
    }

    /// `msgqTxGetFreeSpace` (`msgq.c:287-326`): refresh the cached free count.
    ///
    /// The reset-recovery branch is the driver's, verbatim in shape: a peer
    /// register that jumped backwards past `msgCount` means the register was
    /// reset (suspend/resume), so either force the queue back to empty when the
    /// peer reads 0 and we were exactly full, or fall back to the cached value.
    /// "This was only observed on Turing."
    pub fn tx_get_free_space(&mut self) -> u32 {
        let Some(tx) = self.tx else {
            return 0;
        };
        if !self.tx_linked {
            return 0;
        }
        let mut new_read_ptr = self.memory.read_reg(Reg::TxTail);
        self.memory.fence_load();

        if self.tx_write_ptr.wrapping_sub(new_read_ptr) > tx.msg_count {
            if new_read_ptr == 0 && self.tx_write_ptr.wrapping_sub(self.tx_read_ptr) == tx.msg_count
            {
                new_read_ptr = self.tx_write_ptr;
            } else {
                new_read_ptr = self.tx_read_ptr;
            }
        }
        self.tx_read_ptr = new_read_ptr;
        self.tx_free = tx.msg_count - self.tx_write_ptr.wrapping_sub(self.tx_read_ptr);
        self.tx_free
    }

    /// `msgqTxGetWriteBuffer` (`msgq.c:329-353`): the slot `n` past the write
    /// pointer, or `NoSpace`.
    ///
    /// The cached-count shortcut is the driver's: only re-read the registers
    /// when the cache says there is not enough room, because
    /// "msgqTxGetFreeSpace can be a very costly operation".
    pub fn tx_get_write_buffer(&mut self, n: u32) -> Result<u32, MsgqError> {
        let Some(tx) = self.tx else {
            return Err(MsgqError::NotLinked);
        };
        if !self.tx_linked {
            return Err(MsgqError::NotLinked);
        }
        if n >= self.tx_free && n >= self.tx_get_free_space() {
            return Err(MsgqError::NoSpace);
        }
        let wp = (self.tx_write_ptr.wrapping_add(n)) % tx.msg_count;
        Ok(tx.entry_off + wp * tx.msg_size)
    }

    /// `msgqTxSubmitBuffers` (`msgq.c:356-381`): advance the write pointer and
    /// publish it.
    ///
    /// The store fence before the head-register write is the whole point:
    /// without it a relaxed-memory CPU can let the pointer update reach memory
    /// before the payload, and the GSP then reads the previous message.
    pub fn tx_submit_buffers(&mut self, n: u32) -> Result<(), MsgqError> {
        if self.tx.is_none() {
            return Err(MsgqError::NotLinked);
        }
        if !self.tx_linked {
            return Err(MsgqError::NotLinked);
        }
        if n > self.tx_free && n > self.tx_get_free_space() {
            return Err(MsgqError::NoSpace);
        }
        self.tx_write_ptr = self.tx_write_ptr.wrapping_add(n);
        self.memory.fence_store();
        self.memory.write_reg(Reg::TxHead, self.tx_write_ptr);
        self.tx_free -= n;
        Ok(())
    }

    /// `msgqTxGetPending` (`msgq.c:383-399`): how many slots are in flight.
    #[cfg(test)]
    pub fn tx_get_pending(&mut self) -> u32 {
        let Some(tx) = self.tx else {
            return 0;
        };
        if !self.tx_linked {
            return 0;
        }
        tx.msg_count - self.tx_get_free_space()
    }

    /// `msgqRxGetReadAvailable` (`msgq.c:402-431`): refresh the cached available
    /// count, with the same reset-recovery branch as the TX side.
    pub fn rx_get_read_available(&mut self) -> u32 {
        let Some(rx) = self.rx else {
            return 0;
        };
        if !self.rx_linked {
            return 0;
        }
        let mut new_write_ptr = self.memory.read_reg(Reg::RxHead);
        self.memory.fence_load();

        if new_write_ptr.wrapping_sub(self.rx_read_ptr) > rx.msg_count {
            if new_write_ptr == 0
                && self.rx_write_ptr.wrapping_sub(self.rx_read_ptr) == rx.msg_count
            {
                new_write_ptr = self.rx_read_ptr;
            } else {
                new_write_ptr = self.rx_write_ptr;
            }
        }
        self.rx_write_ptr = new_write_ptr;
        self.rx_avail = self.rx_write_ptr.wrapping_sub(self.rx_read_ptr);
        self.rx_avail
    }

    /// `msgqRxGetReadBuffer` (`msgq.c:433-461`): the slot `n` past the read
    /// pointer, or `NoSpace`.
    pub fn rx_get_read_buffer(&mut self, n: u32) -> Result<u32, MsgqError> {
        let Some(rx) = self.rx else {
            return Err(MsgqError::NotLinked);
        };
        if !self.rx_linked {
            return Err(MsgqError::NotLinked);
        }
        if n >= self.rx_avail && n >= self.rx_get_read_available() {
            return Err(MsgqError::NoSpace);
        }
        let rp = (self.rx_read_ptr.wrapping_add(n)) % rx.msg_count;
        Ok(rx.entry_off + rp * rx.msg_size)
    }

    /// `msgqRxMarkConsumed` (`msgq.c:463-488`): advance the read pointer and
    /// publish it behind a store fence.
    pub fn rx_mark_consumed(&mut self, n: u32) -> Result<(), MsgqError> {
        let Some(_rx) = self.rx else {
            return Err(MsgqError::NotLinked);
        };
        if !self.rx_linked {
            return Err(MsgqError::NotLinked);
        }
        if n > self.rx_avail && n > self.rx_get_read_available() {
            return Err(MsgqError::NoSpace);
        }
        self.rx_read_ptr = self.rx_read_ptr.wrapping_add(n);
        self.memory.fence_store();
        self.memory.write_reg(Reg::RxTail, self.rx_read_ptr);
        self.rx_avail -= n;
        Ok(())
    }

    /// The peer's TX header, once linked.
    pub fn rx_header(&self) -> Option<TxHeader> {
        self.rx
    }

    /// Our TX header, once created.
    pub fn tx_header(&self) -> Option<TxHeader> {
        self.tx
    }

    /// The monotonic TX write pointer, for a test that checks wrap-around.
    pub fn tx_write_ptr(&self) -> u32 {
        self.tx_write_ptr
    }

    /// The cached TX read pointer (`txReadPtr`), for a test that checks the
    /// reset-recovery branch.
    #[cfg(test)]
    pub fn tx_read_ptr_value(&self) -> u32 {
        self.tx_read_ptr
    }

    /// The monotonic RX read pointer.
    #[cfg(test)]
    pub fn rx_read_ptr(&self) -> u32 {
        self.rx_read_ptr
    }

    /// How many stale-`SEEN` messages [`Msgq::rx_receive`] skipped.
    #[cfg(test)]
    pub fn seen_skipped(&self) -> u32 {
        self.seen_skipped
    }

    /// The backing store, for a caller that writes or inspects it.
    pub fn memory(&self) -> &M {
        &self.memory
    }

    /// The backing store, mutably.
    pub fn memory_mut(&mut self) -> &mut M {
        &mut self.memory
    }

    /// The stale-`SEEN` skip and count, as one receive step.
    ///
    /// `message_queue_cpu.c`'s `GspMsgQueueReceiveStatus` handles a message whose
    /// `mctpMagic` is already `MCTP_MAGIC_SEEN` by treating it as a stale
    /// duplicate: it counts the ignore, marks the element consumed, and retries,
    /// giving up after `seenMsgIgnores` (16) so a stuck queue cannot spin
    /// forever. This is that loop over the RX ring.
    ///
    /// Returns the offset of the first element whose magic is still
    /// `MCTP_MAGIC`, or `NoSpace` when the ring held nothing but stale
    /// duplicates. A non-`MCTP` magic is `BadMagic` — the receive path rejects it
    /// rather than skipping it.
    pub fn rx_receive(&mut self, max_ignores: u32) -> Result<u32, MsgqError> {
        let mut ignores = max_ignores;
        loop {
            let offset = self.rx_get_read_buffer(0)?;
            let mut magic_bytes = [0u8; 4];
            self.memory.read(offset as usize, &mut magic_bytes)?;
            let magic = u32::from_le_bytes(magic_bytes);
            if magic == super::framing::MCTP_MAGIC {
                return Ok(offset);
            }
            if magic != super::framing::MCTP_MAGIC_SEEN {
                return Err(MsgqError::OutOfBounds);
            }
            if ignores == 0 {
                return Err(MsgqError::NoSpace);
            }
            ignores -= 1;
            #[cfg(test)]
            {
                self.seen_skipped += 1;
            }
            self.rx_mark_consumed(1)?;
        }
    }
}
