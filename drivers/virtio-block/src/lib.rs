//! Gate 7 virtio-blk driver core — pure, host-testable, `no_std` + `alloc`.
//!
//! This crate is the transport half of the Gate 7 storage stack. It contains
//! everything about virtio-blk that can be correct *without hardware*:
//!
//! - [`pci`]: discovery of the modern virtio-over-PCI capability set
//!   (common config, notify, ISR, device config) in a PCI config space.
//! - feature negotiation (VIRTIO_F_VERSION_1 required, blk features wanted).
//! - [`virtqueue`]: split-virtqueue descriptor/chain ownership as a typed
//!   model — allocation, chaining, reclaim, wraparound, reset.
//! - [`transport`]: [`transport::VirtioBlkTransport`], an implementation of
//!   `aios_storage_block`'s `BlockTransport` over a [`transport::VirtioBackend`]
//!   seam. The real kernel MMIO backend (BAR mapping, DMA frames, IRQ) plugs
//!   in there; host tests use a fake device.
//!
//! Deliberately absent: any unsafe memory access, real I/O port / MMIO
//! reads, QEMU. Transport bring-up on hardware is a later phase.
//!
//! Host tests must be run with `--release` as well as debug: descriptor
//! reclaim lives on the poll path, not behind `debug_assert`.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod pci;
pub mod transport;
pub mod virtqueue;

/// virtio feature bits this driver negotiates.
pub mod features {
    /// VIRTIO_F_VERSION_1 — mandatory for the modern (virtio 1.0+) layout.
    pub const VERSION_1: u64 = 1 << 32;
    /// VIRTIO_BLK_F_RO — device is read-only.
    /// VIRTIO_BLK_F_SIZE_MAX — device config carries `size_max`, the maximum
    /// bytes in any one descriptor. Without this bit the field is undefined,
    /// so a driver that reads it anyway derives its request bound from
    /// whatever happened to be in config space.
    pub const BLK_F_SIZE_MAX: u64 = 1 << 1;
    pub const BLK_F_RO: u64 = 1 << 5;
    /// VIRTIO_BLK_F_BLK_SIZE — device config carries the block size.
    pub const BLK_F_BLK_SIZE: u64 = 1 << 6;
    /// VIRTIO_BLK_F_FLUSH — the device accepts `VIRTIO_BLK_T_FLUSH` and will
    /// not report it complete until the data it covers is on stable media.
    ///
    /// This is the *only* mechanism by which a virtio-blk driver can make a
    /// durability claim. `VIRTIO_BLK_F_CONFIG_WCE` is not used: it controls
    /// whether the device has a write-back cache, not whether the driver can
    /// force it out.
    pub const BLK_F_FLUSH: u64 = 1 << 9;

    /// Features the driver cannot work without.
    pub const REQUIRED: u64 = VERSION_1;
    /// Features the driver wants if the device offers them.
    ///
    /// `BLK_F_FLUSH` is deliberately here and **not** in `REQUIRED`: a device
    /// that does not offer a flush is a legitimate configuration and must
    /// still negotiate successfully. The driver's flush path then reports
    /// [`aios_storage_block::SyncError::Unsupported`] rather than pretending
    /// the flush happened. Making it required would refuse to boot on such a
    /// device; making it silently ignored would be the false-durability bug.
    pub const WANTED: u64 = BLK_F_SIZE_MAX | BLK_F_RO | BLK_F_BLK_SIZE | BLK_F_FLUSH;

    /// Why negotiation failed.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum FeatureError {
        /// The device does not offer a required feature. Payload: the
        /// required-but-missing mask.
        MissingRequired(u64),
    }

    /// Select the driver feature set: the intersection of the device's
    /// offered features with (required | wanted). Errors if a required
    /// feature is missing.
    pub fn negotiate(device_features: u64) -> Result<u64, FeatureError> {
        if device_features & REQUIRED != REQUIRED {
            return Err(FeatureError::MissingRequired(REQUIRED & !device_features));
        }
        Ok(device_features & (REQUIRED | WANTED))
    }
}
