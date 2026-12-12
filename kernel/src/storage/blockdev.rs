//! A kernel `BlockPort` presented as an `aios_storage_block::BlockDevice`.
//!
//! Everything below this seam is host-tested (the session, the DMA ledger,
//! virtio's descriptor bookkeeping) or belongs to hardware no test can fake
//! (PCI discovery, MMIO). The filesystem gate stands on this adapter: the FAT
//! reader is host-tested against `MemoryBlock`, the port against the session,
//! and the *only* glue that must be trusted on-device is the mapping below.
//!
//! The adapter therefore checks what it can, cheaply and exactly:
//! - geometry — only a whole, sector-sized transfer can reach the device
//!   ([`BlockDevice::read_sector`]/[`write_sector`] are single-sector by
//!   contract, and this adapter enforces that contract rather than assuming
//!   the caller read it);
//! - read-only medium — writes are refused *before* they touch the port, so a
//!   defect in the session's RO gate cannot masquerade as a device-level
//!   `WriteError` that the filesystem would faithfully surface as `VfsError::Io`.
//!
//! `PortError` is a kernel-side error with more stages than a block device
//! poses (`SpunOut`, `Ownership`, ...); this file collapses them onto the
//! vocabulary `aios_storage_block` documents so the filesystem sees the same
//! errors as it would from any other storage-backed device.

use aios_storage_block::session::SubmitError;
use aios_storage_block::{BlockDevice, BlockError, BlockInfo, SyncError};

use super::adapter::{BlockPort, PortError};

/// A kernel `BlockPort`, already attached, seen as a block device.
pub struct BlockPortDevice {
    port: BlockPort,
}

impl BlockPortDevice {
    /// Wrap an attached port. The caller keeps no other reference to the
    /// port afterwards: the adapter owns it, and the filesystem owns the
    /// adapter.
    pub fn new(port: BlockPort) -> Self {
        Self { port }
    }

    fn read_err(&self, e: PortError) -> BlockError {
        match e {
            PortError::Submit(SubmitError::OutOfBounds) => BlockError::OutOfBounds,
            PortError::Submit(SubmitError::InvalidArg)
            | PortError::Capacity(_)
            | PortError::BadRequest
            | PortError::Ownership(_) => BlockError::InvalidArg,
            // Everything else is a device/transport fault: the caller cannot
            // make it succeed by shrinking the request.
            _ => BlockError::ReadError,
        }
    }

    fn write_err(&self, e: PortError) -> BlockError {
        match e {
            PortError::Submit(SubmitError::OutOfBounds) => BlockError::OutOfBounds,
            PortError::Submit(SubmitError::InvalidArg)
            | PortError::Capacity(_)
            | PortError::BadRequest
            | PortError::Ownership(_) => BlockError::InvalidArg,
            // A refusal this adapter did not short-circuit means the device
            // (or the session, which is one layer down) said no — a write
            // fault, not a botched request.
            _ => BlockError::WriteError,
        }
    }
}

impl BlockDevice for BlockPortDevice {
    fn read_only(&self) -> bool {
        self.port.read_only()
    }

    fn info(&self) -> BlockInfo {
        BlockInfo {
            sector_size: self.port.sector_size(),
            sector_count: self.port.sector_count(),
        }
    }

    fn read_sector(&mut self, lba: u64, out: &mut [u8]) -> Result<(), BlockError> {
        if out.len() != self.port.sector_size() as usize {
            return Err(BlockError::InvalidArg);
        }
        self.port
            .read_blocking(lba, out)
            .map_err(|e| self.read_err(e))
    }

    /// Multi-sector read as one virtio request per DMA frame.
    ///
    /// The default trait body would issue one `read_sector` — hence one
    /// virtqueue request — per 512-byte sector. Model weights are read
    /// sequentially in multi-page chunks, so request count, not bytes, is
    /// what dominates: a 4 KiB read is 8 requests the default way and 1 here.
    /// The DMA frame (`frame_bytes`, 4 KiB) is the hard ceiling on one
    /// transfer (`validate::check_payload`), and the device's negotiated
    /// `max_sectors` bounds it further, so a large buffer is chunked here into
    /// frame-sized requests; each chunk is a single `read_blocking`.
    fn read(&mut self, start: u64, buf: &mut [u8]) -> Result<(), BlockError> {
        let ss = self.port.sector_size() as usize;
        if buf.is_empty() {
            return Ok(());
        }
        if ss == 0 || !buf.len().is_multiple_of(ss) {
            return Err(BlockError::InvalidArg);
        }
        let frame = self.port.frame_bytes() as usize;
        let by_dev = self.port.max_sectors() as usize * ss;
        // Both bounds are multiples of the sector size; the clamp keeps a
        // zero max_sectors from producing a zero-length chunk (infinite loop).
        let chunk = core::cmp::min(frame, by_dev).max(ss);
        let mut lba = start;
        let mut off = 0usize;
        while off < buf.len() {
            let n = core::cmp::min(chunk, buf.len() - off);
            self.port
                .read_blocking(lba, &mut buf[off..off + n])
                .map_err(|e| self.read_err(e))?;
            off += n;
            lba += (n / ss) as u64;
        }
        Ok(())
    }

    fn write_sector(&mut self, lba: u64, data: &[u8]) -> Result<(), BlockError> {
        if data.len() != self.port.sector_size() as usize {
            return Err(BlockError::InvalidArg);
        }
        // Guaranteed here, before any request is assembled, so the
        // filesystem's write path observes the refusal even if the session's
        // own gate were ever mis-wired.
        if self.port.read_only() {
            return Err(BlockError::WriteError);
        }
        self.port
            .write_blocking(lba, data)
            .map_err(|e| self.write_err(e))
    }

    /// Synchronize the underlying virtio device's cache.
    ///
    /// The four-way outcome is passed through **unchanged** — in particular
    /// [`SyncError::Unsupported`] is not folded into a device fault, because
    /// the filesystem above has to be able to tell "this device has no
    /// flush" (a configuration it must decide a policy for) from "this flush
    /// failed" (a fault). `BlockError` has no variant for that distinction,
    /// which is exactly why this method returns `SyncError` rather than
    /// `BlockError`.
    fn flush(&mut self) -> Result<(), SyncError> {
        self.port.flush_blocking()
    }
}
