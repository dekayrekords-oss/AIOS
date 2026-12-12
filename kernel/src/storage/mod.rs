//! Kernel storage stack: the thin, hardware-owning half.
//!
//! Everything that can be correct without a device lives in host-tested
//! standalone crates (`aios_storage_block`, `aios_virtio_block`). This module
//! is only what those crates cannot be: PCI discovery, MMIO, physically
//! contiguous DMA frames, and the memory ordering between publishing a
//! request and ringing the device's doorbell.
//!
//! The one exception is [`validate`], which is deliberately free of
//! `crate::` dependencies so `xtask/src/storage_validate_tests.rs` can compile
//! it on the host and throw adversarial device input at it without QEMU.

pub mod adapter;
pub mod backend;
pub mod blockdev;
pub mod dma;
pub mod dma_state;
pub mod fsprobe;
pub mod probe;
pub mod validate;
pub mod virtio_pci;

pub use adapter::{BlockPort, PortError};
