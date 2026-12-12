//! Phase 4 block layer: the seam every storage device must speak.
//!
//! `BlockDevice` is the only trait the rest of the storage stack (VFS,
//! FAT32) depends on. Driver implementations live under `drivers/storage`
//! (IDE, virtio-blk) and just implement this trait; tests use `MemoryBlock`,
//! so the whole stack is unit-testable on the host with no hardware.
//!
//! Sized copy semantics are deliberately avoided: a driver's sector buffers
//! may live in fixed DMA buffers, so I/O is expressed as byte slices of
//! exactly `info().sector_size` bytes.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod recovery;
pub mod session;

use alloc::vec;
use alloc::vec::Vec;

/// Conventional sector size used by AHCI/virtio-blk and the mkdisk image.
pub const DEFAULT_SECTOR_SIZE: u32 = 512;

/// Static geometry a device reports before any I/O happens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockInfo {
    /// Sector size in bytes (512, 1024, 2048, 4096).
    pub sector_size: u32,
    /// Total number of sectors addressable [0, sector_count).
    pub sector_count: u64,
}

impl BlockInfo {
    /// Size of the whole device in bytes.
    pub fn byte_len(&self) -> u64 {
        self.sector_size as u64 * self.sector_count
    }
}

/// Errors surfaced by a device. `ReadError`/`WriteError` are device-level
/// faults (link, non-media); the caller decides whether to retry or fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockError {
    /// Sector address or buffer length is invalid for this device.
    InvalidArg,
    /// Sector range exceeds `sector_count`.
    OutOfBounds,
    /// Device reported a media/read fault.
    ReadError,
    /// Device reported a write fault (read-only media, link down).
    WriteError,
}

/// Why a synchronization (flush) did or did not establish durability.
///
/// ## Why this is not a `bool` and not a `BlockError`
///
/// A caller that has written data it intends to survive a power cut has to
/// tell four situations apart, and a `bool` cannot: *the device confirmed the
/// flush*, *the device cannot flush at all*, *the device failed the flush*,
/// and *the flush's outcome is unknown*. Collapsing `Unsupported` into `Ok`
/// turns an open durability risk into a false claim, which is the exact
/// failure this contract exists to prevent; collapsing it into `Io` hides the
/// one distinction a filesystem policy layer needs, because a device without
/// a flush is a legitimate configuration, not a fault.
///
/// `Ok(())` from [`BlockDevice::flush`] therefore means **the device
/// acknowledged a completed flush**, never "the request was queued" and never
/// "there was nothing to do".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncError {
    /// The device never offered a flush capability, so nothing was submitted.
    /// The prior writes are **not** known to be durable. This is not a
    /// device fault: it is a property of the configuration, and a caller that
    /// needs durability must refuse the operation rather than proceed.
    Unsupported,
    /// The device reported an error for this flush. Prior writes may be lost.
    DeviceError,
    /// No completion arrived within the driver's bound. The outcome is
    /// **unknown** — the flush may yet complete, and the writes may or may
    /// not have reached stable media. Retry, or refuse the operation.
    Timeout,
    /// The device was reset while the flush was in flight (or the session is
    /// in a post-reset-failure state). Prior writes are unknown.
    Reset,
    /// Caller-contract violation: the device still has requests outstanding,
    /// so a flush issued now could not be ordered behind the writes it is
    /// meant to cover. **Nothing was submitted.** This is deliberately
    /// distinct from the four device outcomes above: it reports a caller
    /// that has not drained its own writes, not a device that cannot
    /// synchronize.
    Busy,
    /// The transport could not allocate a descriptor chain for the flush: its
    /// ring is full. **Nothing was submitted.** After a timeout this is the
    /// shape a wedged device takes — the driver is still holding chains for
    /// requests it gave up on, because the device never proved it released
    /// them, so the capacity does not come back on its own.
    ///
    /// Deliberately distinct from [`Self::Busy`] because the two call for
    /// opposite responses. `Busy` clears by reaping the caller's own writes;
    /// this does not clear at all until the device proves quiescence, which is
    /// what a reset is for. A caller that treats them alike either spins on a
    /// condition it cannot change, or abandons a device that a reset would have
    /// recovered.
    Exhausted,
}

/// A random-access block device.
///
/// Implementations must be `Send` so they can move between service threads
/// once the IPC layer owns them. Calls are *not* required to be reentrant:
/// the CapabilityGate in `aios-service-proto` serializes access.
pub trait BlockDevice: Send {
    fn info(&self) -> BlockInfo;

    /// Whether this device rejects writes. The default is `false`
    /// (writable): a device that can refuse writes must override this so
    /// upper layers (STORAGE-2's RAM tier) can ask instead of discovering
    /// by writing to the medium.
    fn read_only(&self) -> bool {
        false
    }

    /// Read exactly one sector into `out` (which must be `sector_size` bytes).
    fn read_sector(&mut self, lba: u64, out: &mut [u8]) -> Result<(), BlockError>;

    /// Write exactly one sector from `data` (which must be `sector_size` bytes).
    fn write_sector(&mut self, lba: u64, data: &[u8]) -> Result<(), BlockError>;

    /// Synchronize this device's volatile write cache to stable media.
    ///
    /// `Ok(())` means the device **completed** a flush: every write this
    /// device acknowledged before the call is on stable media. It does not
    /// mean "queued", and it does not mean "there was nothing to do".
    ///
    /// ## This method has no default body, on purpose
    ///
    /// A default body would let a device implementation inherit a durability
    /// claim it never made. A device that cannot flush must say so
    /// ([`SyncError::Unsupported`]); a device that has no volatile cache (a
    /// RAM-backed test double, for instance) may honestly return `Ok(())`,
    /// but it has to say that too. The distinction is the whole point: it is
    /// what stops an unsupported flush from being reported as a confirmed
    /// one.
    ///
    /// ## Ordering
    ///
    /// A flush orders against the writes it is meant to persist. The caller
    /// must have drained its own writes first — a flush issued concurrently
    /// with them could overtake them. Implementations that cannot establish
    /// that ordering must refuse with [`SyncError::Busy`] rather than submit.
    fn flush(&mut self) -> Result<(), SyncError>;

    /// Convenience: read at LBA `start` filling the whole buffer.
    ///
    /// The default issues one `read_sector` per sector. Devices that can
    /// transfer more than one sector per request (virtio-blk, any RAM-backed
    /// test double) should override this so one call is one device request
    /// per run, not per sector — sequential reads of large files are the
    /// model-loading path and are dominated by request count otherwise.
    /// `buf.len()` must be a whole number of sectors; an empty buffer is a
    /// no-op.
    fn read(&mut self, start: u64, buf: &mut [u8]) -> Result<(), BlockError> {
        let ss = self.info().sector_size as usize;
        let n = buf.len() / ss;
        let mut off = 0usize;
        for i in 0..n {
            self.read_sector(start + i as u64, &mut buf[off..off + ss])?;
            off += ss;
        }
        Ok(())
    }

    /// Convenience: write `buf` from LBA `start`. Same batching note as
    /// [`Self::read`].
    fn write(&mut self, start: u64, buf: &[u8]) -> Result<(), BlockError> {
        let ss = self.info().sector_size as usize;
        let n = buf.len() / ss;
        let mut off = 0usize;
        for i in 0..n {
            self.write_sector(start + i as u64, &buf[off..off + ss])?;
            off += ss;
        }
        Ok(())
    }
}

/// Owned default-`Box` helper so the rest of phase 4 can pass devices around
/// without naming the concrete driver.
pub type BoxBlockDevice = alloc::boxed::Box<dyn BlockDevice>;

/// Boxes of devices are devices too (lets callers own them without splitting
/// the trait object arena).
impl<T: BlockDevice + ?Sized> BlockDevice for alloc::boxed::Box<T> {
    fn info(&self) -> BlockInfo {
        (**self).info()
    }

    fn read_only(&self) -> bool {
        (**self).read_only()
    }

    fn read_sector(&mut self, lba: u64, out: &mut [u8]) -> Result<(), BlockError> {
        (**self).read_sector(lba, out)
    }

    fn write_sector(&mut self, lba: u64, data: &[u8]) -> Result<(), BlockError> {
        (**self).write_sector(lba, data)
    }

    // Multi-sector convenience methods are forwarded, not defaulted: the
    // default would fall back to per-sector calls through the box, and the
    // whole point of `read`/`write` is that one call can be one device
    // request. Without this forwarding a batched device behind a `Box` would
    // silently lose its batching.
    fn read(&mut self, start: u64, buf: &mut [u8]) -> Result<(), BlockError> {
        (**self).read(start, buf)
    }

    fn write(&mut self, start: u64, buf: &[u8]) -> Result<(), BlockError> {
        (**self).write(start, buf)
    }

    fn flush(&mut self) -> Result<(), SyncError> {
        (**self).flush()
    }
}

/// A partition: a contiguous range of sectors on some parent device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Partition {
    pub start_lba: u64,
    pub sector_count: u64,
    /// GPT: type GUID; MBR: one-byte type code. 0 means unknown/any.
    pub type_code: u32,
}

impl Partition {
    pub fn new(start_lba: u64, sector_count: u64) -> Self {
        Self {
            start_lba,
            sector_count,
            type_code: 0,
        }
    }
}

/// A device view restricted to one partition.
///
/// Keeps `lba` addresses relative to the partition start so filesystem code
/// never needs to know where the partition lives.
pub struct PartitionSlice {
    inner: BoxBlockDevice,
    part: Partition,
}

impl PartitionSlice {
    pub fn new(inner: BoxBlockDevice, part: Partition) -> Self {
        Self { inner, part }
    }

    pub fn partition(&self) -> &Partition {
        &self.part
    }
}

impl BlockDevice for PartitionSlice {
    fn read_only(&self) -> bool {
        self.inner.read_only()
    }

    fn info(&self) -> BlockInfo {
        BlockInfo {
            sector_size: self.inner.info().sector_size,
            sector_count: self.part.sector_count,
        }
    }

    fn read_sector(&mut self, lba: u64, out: &mut [u8]) -> Result<(), BlockError> {
        let ss = self.info().sector_size as usize;
        if out.len() != ss {
            return Err(BlockError::InvalidArg);
        }
        if lba >= self.part.sector_count {
            return Err(BlockError::OutOfBounds);
        }
        self.inner.read_sector(self.part.start_lba + lba, out)
    }

    fn write_sector(&mut self, lba: u64, data: &[u8]) -> Result<(), BlockError> {
        let ss = self.info().sector_size as usize;
        if data.len() != ss {
            return Err(BlockError::InvalidArg);
        }
        if lba >= self.part.sector_count {
            return Err(BlockError::OutOfBounds);
        }
        self.inner.write_sector(self.part.start_lba + lba, data)
    }

    // Multi-sector reads/writes are forwarded whole (with the partition
    // offset applied once), so a batched device underneath keeps its
    // batching through the slice instead of degrading to per-sector calls.
    fn read(&mut self, start: u64, buf: &mut [u8]) -> Result<(), BlockError> {
        let ss = self.info().sector_size as usize;
        if buf.is_empty() {
            return Ok(());
        }
        if ss == 0 || !buf.len().is_multiple_of(ss) {
            return Err(BlockError::InvalidArg);
        }
        let sectors = (buf.len() / ss) as u64;
        match start.checked_add(sectors) {
            Some(end) if end <= self.part.sector_count => {
                self.inner.read(self.part.start_lba + start, buf)
            }
            _ => Err(BlockError::OutOfBounds),
        }
    }

    fn write(&mut self, start: u64, buf: &[u8]) -> Result<(), BlockError> {
        let ss = self.info().sector_size as usize;
        if buf.is_empty() {
            return Ok(());
        }
        if ss == 0 || !buf.len().is_multiple_of(ss) {
            return Err(BlockError::InvalidArg);
        }
        let sectors = (buf.len() / ss) as u64;
        match start.checked_add(sectors) {
            Some(end) if end <= self.part.sector_count => {
                self.inner.write(self.part.start_lba + start, buf)
            }
            _ => Err(BlockError::OutOfBounds),
        }
    }

    fn flush(&mut self) -> Result<(), SyncError> {
        // A partition has no cache of its own: the flush is a property of the
        // physical device underneath, and its answer is the honest one.
        self.inner.flush()
    }
}

/// MBR partition types relevant to phase 4.
pub mod mbr {
    /// FAT32 with LBA addressing.
    pub const FAT32_LBA: u8 = 0x0c;
    /// NTFS / exFAT-style large partition.
    pub const NTFS: u8 = 0x07;
    /// Linux native (ext-family).
    pub const LINUX: u8 = 0x83;
}

pub mod gpt {
    /// EFI System Partition GUID (holds the bootloader + FAT filesystems).
    pub const EFI_SYSTEM: [u8; 16] = [
        0x28, 0x73, 0x2a, 0xc1, 0x1f, 0xf8, 0xd2, 0x11, 0xba, 0x4b, 0x00, 0xa0, 0xc9, 0x3e, 0xc9,
        0x3b,
    ];
}

/// Scan the legacy MBR in `sector0` for partitions. Returns up to 4 entries
/// with `type_code` filled in; ignores CHS-only or zero-size entries.
pub fn parse_mbr(sector0: &[u8]) -> Result<Vec<Partition>, BlockError> {
    if sector0.len() < 512 {
        return Err(BlockError::InvalidArg);
    }
    let boot_sig = [sector0[510], sector0[511]];
    if boot_sig != [0x55, 0xaa] {
        return Ok(Vec::new()); // no MBR, treat as superfloppy or GPT
    }
    let mut parts = Vec::new();
    for i in 0..4 {
        // Partition table entries live at 446 + 16*i. Byte 4 is the type.
        let base = 446usize + 16usize * i;
        let type_code = sector0[base + 4];
        if type_code == 0 {
            continue;
        }
        let start_lba = u32::from_le_bytes([
            sector0[base + 8],
            sector0[base + 9],
            sector0[base + 10],
            sector0[base + 11],
        ]);
        let sector_count = u32::from_le_bytes([
            sector0[base + 12],
            sector0[base + 13],
            sector0[base + 14],
            sector0[base + 15],
        ]);
        if sector_count == 0 {
            continue;
        }
        parts.push(Partition {
            start_lba: start_lba as u64,
            sector_count: sector_count as u64,
            type_code: type_code as u32,
        });
    }
    Ok(parts)
}

/// True if `type_code` says this MBR entry is a FAT32 filesystem.
pub fn is_fat32_type(type_code: u32) -> bool {
    matches!(type_code, 0x0b | 0x0c)
}

/// What a [`MemoryBlock`] reports when asked to synchronize.
///
/// The double is a flat byte vector: there is no volatile cache to drain, so
/// `Durable` is the physically honest default and keeps every pre-existing
/// host test meaningful. The other variants exist so the *failure* paths of
/// the sync contract are reachable on the host — a filesystem that must
/// refuse a durability-dependent operation when the device cannot flush is
/// only testable if some device refuses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SyncBehaviour {
    /// No volatile cache: an acknowledged write is already durable.
    #[default]
    Durable,
    /// The device cannot flush (models a virtio device that never offered
    /// `VIRTIO_BLK_F_FLUSH`).
    Unsupported,
    /// The device reported an error for the flush.
    Fails,
    /// The flush never completes (models a timeout).
    NeverCompletes,
}

/// In-memory block device (test double).
///
/// Backed by a flat byte vector; missing/never-touched sectors read as zero.
/// `sector_count` is derived from the buffer length at construction, so use
/// `MemoryBlock::sized(sectors, sector_size)`.
pub struct MemoryBlock {
    data: Vec<u8>,
    sector_size: u32,
    /// When true, `write_sector` fails as if the device were read-only.
    read_only: bool,
    sync: SyncBehaviour,
    /// Flushes this device has been asked for, so a test can assert that a
    /// durability point was actually reached rather than skipped.
    flushes: u64,
}

impl MemoryBlock {
    pub fn new(data: Vec<u8>, sector_size: u32) -> Self {
        Self {
            data,
            sector_size,
            read_only: false,
            sync: SyncBehaviour::Durable,
            flushes: 0,
        }
    }

    pub fn sized(sector_count: u64, sector_size: u32) -> Self {
        Self {
            data: vec![0u8; sector_size as usize * sector_count as usize],
            sector_size,
            read_only: false,
            sync: SyncBehaviour::Durable,
            flushes: 0,
        }
    }

    pub fn zeroed(&mut self) -> &mut Self {
        self.data.fill(0);
        self
    }

    pub fn set_read_only(&mut self, ro: bool) -> &mut Self {
        self.read_only = ro;
        self
    }

    /// Choose what this device reports for `flush`.
    pub fn set_sync(&mut self, sync: SyncBehaviour) -> &mut Self {
        self.sync = sync;
        self
    }

    /// How many flushes this device was asked for.
    pub fn flush_count(&self) -> u64 {
        self.flushes
    }

    /// Direct access for test setup/builders.
    pub fn bytes(&self) -> &[u8] {
        &self.data
    }

    pub fn bytes_mut(&mut self) -> &mut [u8] {
        &mut self.data
    }
}

impl BlockDevice for MemoryBlock {
    fn read_only(&self) -> bool {
        self.read_only
    }

    fn info(&self) -> BlockInfo {
        BlockInfo {
            sector_size: self.sector_size,
            sector_count: (self.data.len() as u64) / self.sector_size as u64,
        }
    }

    fn read_sector(&mut self, lba: u64, out: &mut [u8]) -> Result<(), BlockError> {
        let info = self.info();
        let ss = info.sector_size as usize;
        if out.len() != ss {
            return Err(BlockError::InvalidArg);
        }
        if lba >= info.sector_count {
            return Err(BlockError::OutOfBounds);
        }
        let start = lba as usize * ss;
        out.copy_from_slice(&self.data[start..start + ss]);
        Ok(())
    }

    fn write_sector(&mut self, lba: u64, data: &[u8]) -> Result<(), BlockError> {
        if self.read_only {
            return Err(BlockError::WriteError);
        }
        let info = self.info();
        let ss = info.sector_size as usize;
        if data.len() != ss {
            return Err(BlockError::InvalidArg);
        }
        if lba >= info.sector_count {
            return Err(BlockError::OutOfBounds);
        }
        let start = lba as usize * ss;
        if data != &self.data[start..start + ss] {
            self.data[start..start + ss].copy_from_slice(data);
        }
        Ok(())
    }

    // One memcpy for the whole range: a RAM-backed device has no per-request
    // cost, so the default's per-sector loop is pure overhead here — and it
    // would also hide batched-read behavior from host benches and tests.
    fn read(&mut self, start: u64, buf: &mut [u8]) -> Result<(), BlockError> {
        let info = self.info();
        let ss = info.sector_size as usize;
        if buf.is_empty() {
            return Ok(());
        }
        if ss == 0 || !buf.len().is_multiple_of(ss) {
            return Err(BlockError::InvalidArg);
        }
        let sectors = (buf.len() / ss) as u64;
        match start.checked_add(sectors) {
            Some(end) if end <= info.sector_count => {
                let byte = start as usize * ss;
                buf.copy_from_slice(&self.data[byte..byte + buf.len()]);
                Ok(())
            }
            _ => Err(BlockError::OutOfBounds),
        }
    }

    fn write(&mut self, start: u64, buf: &[u8]) -> Result<(), BlockError> {
        if self.read_only {
            return Err(BlockError::WriteError);
        }
        let info = self.info();
        let ss = info.sector_size as usize;
        if buf.is_empty() {
            return Ok(());
        }
        if ss == 0 || !buf.len().is_multiple_of(ss) {
            return Err(BlockError::InvalidArg);
        }
        let sectors = (buf.len() / ss) as u64;
        match start.checked_add(sectors) {
            Some(end) if end <= info.sector_count => {
                let byte = start as usize * ss;
                self.data[byte..byte + buf.len()].copy_from_slice(buf);
                Ok(())
            }
            _ => Err(BlockError::OutOfBounds),
        }
    }

    fn flush(&mut self) -> Result<(), SyncError> {
        self.flushes += 1;
        match self.sync {
            SyncBehaviour::Durable => Ok(()),
            SyncBehaviour::Unsupported => Err(SyncError::Unsupported),
            SyncBehaviour::Fails => Err(SyncError::DeviceError),
            SyncBehaviour::NeverCompletes => Err(SyncError::Timeout),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_block_roundtrip() {
        let mut dev = MemoryBlock::sized(4, 512);
        let mut buf = [0u8; 512];
        buf[0..4].copy_from_slice(b"DATA");
        dev.write_sector(2, &buf).unwrap();
        let mut got = [0u8; 512];
        dev.read_sector(2, &mut got).unwrap();
        assert_eq!(&got[0..4], b"DATA");
        // untouched sectors read zero
        let mut z = [0u8; 512];
        dev.read_sector(0, &mut z).unwrap();
        assert_eq!(z, [0u8; 512]);
    }

    #[test]
    fn memory_block_bounds_and_args() {
        let mut dev = MemoryBlock::sized(2, 512);
        let mut buf = [0u8; 512];
        assert_eq!(dev.read_sector(2, &mut buf), Err(BlockError::OutOfBounds));
        assert_eq!(
            dev.read_sector(0, &mut buf[..256]),
            Err(BlockError::InvalidArg)
        );
        assert!(dev.write_sector(9, &buf).is_err());
        dev.set_read_only(true);
        assert_eq!(dev.write_sector(0, &buf), Err(BlockError::WriteError));
    }

    #[test]
    fn multi_sector_read_write_helpers() {
        let mut dev = MemoryBlock::sized(6, 512);
        let mut data = vec![0u8; 3 * 512];
        data[0] = 7;
        data[2 * 512 + 1] = 9;
        dev.write(1, &data).unwrap();
        let mut got = vec![0u8; 3 * 512];
        dev.read(1, &mut got).unwrap();
        assert_eq!(got, data);
    }

    #[test]
    fn partition_slice_offsets_relative() {
        let dev = MemoryBlock::sized(16, 512);
        let part = Partition::new(4, 8);
        let mut slice = PartitionSlice::new(Box::new(dev), part);
        assert_eq!(
            slice.info(),
            BlockInfo {
                sector_size: 512,
                sector_count: 8,
            }
        );
        let mut buf = [0u8; 512];
        buf[0..3].copy_from_slice(b"abc");
        slice.write_sector(1, &buf).unwrap(); // hits parent LBA 5
        let mut got = [0u8; 512];
        slice.read_sector(1, &mut got).unwrap();
        assert_eq!(&got[0..3], b"abc");
        assert_eq!(slice.read_sector(8, &mut got), Err(BlockError::OutOfBounds));
    }

    #[test]
    fn parse_mbr_fat32_entry() {
        let mut sector0 = [0u8; 512];
        sector0[510] = 0x55;
        sector0[511] = 0xaa;
        let base = 446;
        sector0[base + 4] = 0x0c; // FAT32 LBA
        sector0[base + 8..base + 12].copy_from_slice(&2048u32.to_le_bytes());
        let count: u32 = 8 * 1024 * 2;
        sector0[base + 12..base + 16].copy_from_slice(&count.to_le_bytes());
        let parts = parse_mbr(&sector0).unwrap();
        assert_eq!(parts.len(), 1);
        let p = parts[0];
        assert_eq!(p.start_lba, 2048);
        assert_eq!(p.sector_count, 16 * 1024);
        assert_eq!(p.type_code, 0x0c);
        assert!(is_fat32_type(p.type_code));
    }

    #[test]
    fn parse_mbr_empty_without_signature() {
        let sector0 = [0u8; 512];
        assert!(parse_mbr(&sector0).unwrap().is_empty());
    }

    #[test]
    fn parse_mbr_skips_zero_size() {
        let mut sector0 = [0u8; 512];
        sector0[510] = 0x55;
        sector0[511] = 0xaa;
        let base = 446;
        sector0[base + 4] = 0x83;
        sector0[base + 8..base + 12].copy_from_slice(&0u32.to_le_bytes());
        let parts = parse_mbr(&sector0).unwrap();
        assert!(parts.is_empty());
    }

    // ── the sync contract ───────────────────────────────────────────────────

    #[test]
    fn memory_block_is_durable_by_construction() {
        let mut dev = MemoryBlock::sized(4, 512);
        assert_eq!(dev.flush(), Ok(()));
        assert_eq!(dev.flush_count(), 1, "the flush was really asked for");
    }

    #[test]
    fn a_device_that_cannot_flush_says_so() {
        // The four outcomes must not collapse. In particular `Unsupported` is
        // neither `Ok` (a false durability claim) nor a device error.
        let mut dev = MemoryBlock::sized(4, 512);
        dev.set_sync(SyncBehaviour::Unsupported);
        assert_eq!(dev.flush(), Err(SyncError::Unsupported));
        dev.set_sync(SyncBehaviour::Fails);
        assert_eq!(dev.flush(), Err(SyncError::DeviceError));
        dev.set_sync(SyncBehaviour::NeverCompletes);
        assert_eq!(dev.flush(), Err(SyncError::Timeout));
        assert_eq!(
            dev.flush_count(),
            3,
            "each attempt must reach the device; a refusal is the device's answer"
        );
    }

    #[test]
    fn a_partition_defers_its_flush_to_the_device_below() {
        // A partition has no cache of its own, so it must not invent one: the
        // physical device's answer is the only honest one.
        let mut dev = MemoryBlock::sized(16, 512);
        dev.set_sync(SyncBehaviour::Unsupported);
        let mut slice = PartitionSlice::new(Box::new(dev), Partition::new(4, 8));
        assert_eq!(slice.flush(), Err(SyncError::Unsupported));

        let mut dev2 = MemoryBlock::sized(16, 512);
        dev2.set_sync(SyncBehaviour::Durable);
        let mut slice2 = PartitionSlice::new(Box::new(dev2), Partition::new(4, 8));
        assert_eq!(slice2.flush(), Ok(()));
    }

    #[test]
    fn a_boxed_device_forwards_its_flush() {
        let mut dev = MemoryBlock::sized(4, 512);
        dev.set_sync(SyncBehaviour::Unsupported);
        let mut boxed: BoxBlockDevice = Box::new(dev);
        assert_eq!(boxed.flush(), Err(SyncError::Unsupported));
    }
}
