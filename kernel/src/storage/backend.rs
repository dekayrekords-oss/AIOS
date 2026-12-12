//! The kernel half of the virtio-blk seam: real MMIO, real split-virtqueue
//! memory, real DMA addresses.
//!
//! `aios_virtio_block` owns everything about virtio-blk that is correct
//! without hardware — feature negotiation, descriptor-chain ownership,
//! cookie/completion correlation — and forbids `unsafe`. This module supplies
//! what only the kernel can: the device's MMIO windows, physically contiguous
//! ring memory, and the ordering between publishing a chain and kicking the
//! device.
//!
//! ## Memory ordering
//!
//! QEMU's virtio device is coherent with the CPU, so no cache maintenance is
//! required; only *ordering* is. Two edges matter:
//!
//! - **Publish**: descriptors and the avail ring entry must be visible before
//!   `avail.idx` advances, and `avail.idx` before the notify write. A
//!   `Release` fence sits before the `avail.idx` store and again before the
//!   notify MMIO write.
//! - **Reap**: `used.idx` must be read before the used-ring entry it covers.
//!   An `Acquire` fence sits between them.
//!
//! On x86-64 (TSO) both compile to compiler fences, which is exactly the
//! guarantee needed against a coherent device; they are written as real
//! fences so the ordering requirement survives a port.
//!
//! ## DMA lifetime
//!
//! Ring memory (descriptor table, avail, used, header slab, status slab) is
//! allocated once at attach and never freed: the device keeps referring to it
//! until the machine resets, so returning it to the frame allocator would be
//! a use-after-free. Per-request payload frames are owned by
//! [`super::dma::DmaPool`] and are only recycled after the session reaps the
//! completion that returns the token — never on timeout or cancel, because a
//! timed-out request may still be written by the device.

use core::sync::atomic::{fence, Ordering};

use aios_virtio_block::transport::{
    BackendError as VirtioBackendError, BlkReqHeader, UsedElem, VirtioBackend,
};

use aios_virtio_block::features;

use super::validate;

use super::virtio_pci::VirtioPciDevice;

/// Device status bits (virtio 1.0 §2.1).
const STATUS_ACKNOWLEDGE: u8 = 1;
const STATUS_DRIVER: u8 = 2;
const STATUS_DRIVER_OK: u8 = 4;
const STATUS_FEATURES_OK: u8 = 8;
const STATUS_FAILED: u8 = 128;

/// Common-config register offsets (virtio 1.0 §4.1.4.3).
const CC_DEVICE_FEATURE_SELECT: u64 = 0x00;
const CC_DEVICE_FEATURE: u64 = 0x04;
const CC_DRIVER_FEATURE_SELECT: u64 = 0x08;
const CC_DRIVER_FEATURE: u64 = 0x0C;
const CC_DEVICE_STATUS: u64 = 0x14;
const CC_QUEUE_SELECT: u64 = 0x16;
const CC_QUEUE_SIZE: u64 = 0x18;
const CC_QUEUE_ENABLE: u64 = 0x1C;
const CC_QUEUE_NOTIFY_OFF: u64 = 0x1E;
const CC_QUEUE_DESC: u64 = 0x20;
const CC_QUEUE_DRIVER: u64 = 0x28;
const CC_QUEUE_DEVICE: u64 = 0x30;

/// virtio-blk device-config offsets (virtio 1.0 §5.2.4).
const BLK_CFG_CAPACITY: u64 = 0x00;
const BLK_CFG_SIZE_MAX: u64 = 0x08;
const BLK_CFG_BLK_SIZE: u64 = 0x14;

/// Sectors per request assumed when the device states no descriptor cap.
/// Only a device-side bound: the DMA frame is the smaller, real limit.
const DEFAULT_MAX_REQUEST_SECTORS: u32 = 128;

/// Spin bound waiting for the device to acknowledge a reset by reading back
/// status zero. Not a clock: the pre-scheduler path has no dependable one.
const RESET_SPINS: u32 = 1_000_000;

/// Width of the notify doorbell write.
const DOORBELL_BYTES: u64 = 2;

/// Descriptor flags.
const DESC_F_NEXT: u16 = 1;
const DESC_F_WRITE: u16 = 2;

/// One 16-byte split-virtqueue descriptor.
#[repr(C)]
#[derive(Clone, Copy)]
struct Desc {
    addr: u64,
    len: u32,
    flags: u16,
    next: u16,
}

/// Physical addresses of the ring structures, all inside the identity map.
struct Rings {
    desc: u64,
    avail: u64,
    used: u64,
    /// 16-byte request headers, one per descriptor slot.
    hdr: u64,
    /// 1-byte device-written status, one per descriptor slot.
    status: u64,
    size: u16,
}

/// Volatile MMIO / DMA accessors.
///
/// SAFETY (all of them): `addr` is inside the kernel's identity map, either a
/// device MMIO window resolved by [`VirtioPciDevice`] and bounds-checked
/// against it, or a frame this module allocated. Accesses are naturally
/// aligned and volatile so the compiler cannot reorder, merge, or elide them.
#[inline]
unsafe fn r8(addr: u64) -> u8 {
    core::ptr::read_volatile(addr as *const u8)
}
#[inline]
unsafe fn w8(addr: u64, v: u8) {
    core::ptr::write_volatile(addr as *mut u8, v)
}
#[inline]
unsafe fn r16(addr: u64) -> u16 {
    core::ptr::read_volatile(addr as *const u16)
}
#[inline]
unsafe fn w16(addr: u64, v: u16) {
    core::ptr::write_volatile(addr as *mut u16, v)
}
#[inline]
unsafe fn r32(addr: u64) -> u32 {
    core::ptr::read_volatile(addr as *const u32)
}
#[inline]
unsafe fn w32(addr: u64, v: u32) {
    core::ptr::write_volatile(addr as *mut u32, v)
}
#[inline]
unsafe fn r64(addr: u64) -> u64 {
    core::ptr::read_volatile(addr as *const u64)
}
#[inline]
unsafe fn w64(addr: u64, v: u64) {
    core::ptr::write_volatile(addr as *mut u64, v)
}

/// Why bring-up refused to proceed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendError {
    /// No virtio-blk function on the bus, or its BARs are unreachable.
    NoDevice,
    /// The device rejected the negotiated feature set.
    FeaturesRejected,
    /// The device reports queue 0 as unavailable (size 0).
    NoQueue,
    /// Frame allocation for ring memory failed.
    NoMemory,
    /// The device never read back status zero after a reset, so it is not in
    /// a known state and nothing may be built on top of it.
    ResetTimeout,
}

/// Real virtio-blk backend over PCI MMIO.
pub struct MmioBackend {
    pci: VirtioPciDevice,
    rings: Rings,
    /// Where this queue's notify doorbell lives.
    notify_addr: u64,
    /// Mirror of `avail.idx`; the device only ever reads it.
    avail_idx: u16,
    /// Last `used.idx` this driver consumed.
    last_used: u16,
    /// Feature set acknowledged to the device. A virtio reset clears the
    /// device's negotiated set, so it has to be replayed.
    driver_features: u64,
    /// False once a queue could not be programmed (an unusable notify
    /// window). The doorbell is then never rung and completions are never
    /// reaped: the port fails closed rather than writing to a wild address.
    armed: bool,
    /// Cached geometry, read once during bring-up.
    capacity: u64,
    blk_size: u32,
    size_max: u32,
    read_only: bool,
}

impl MmioBackend {
    /// Discover the device and take it through reset → ACKNOWLEDGE → DRIVER.
    ///
    /// Feature negotiation and queue setup happen through the
    /// [`VirtioBackend`] trait, driven by `VirtioBlkTransport::bring_up`.
    pub fn attach(queue_size: u16) -> Result<Self, BackendError> {
        let pci = VirtioPciDevice::probe().ok_or(BackendError::NoDevice)?;
        Self::attach_on(pci, queue_size)
    }

    /// As [`Self::attach`], but on an already-discovered function. The machine
    /// carries more than one virtio-blk device, so the caller chooses.
    pub fn attach_on(pci: VirtioPciDevice, queue_size: u16) -> Result<Self, BackendError> {
        let cc = pci.common.base;

        // SAFETY: `cc` is the common-config window resolved and bounds-checked
        // by `VirtioPciDevice::probe`.
        unsafe {
            // Reset, and wait for the device to acknowledge it. A device
            // that never reads back zero is not in a known state, so there is
            // nothing safe to bring up on top of it.
            w8(cc + CC_DEVICE_STATUS, 0);
            let mut spins = 0u32;
            while r8(cc + CC_DEVICE_STATUS) != 0 && spins < RESET_SPINS {
                spins += 1;
                core::hint::spin_loop();
            }
            if r8(cc + CC_DEVICE_STATUS) != 0 {
                return Err(BackendError::ResetTimeout);
            }
            w8(cc + CC_DEVICE_STATUS, STATUS_ACKNOWLEDGE);
            w8(cc + CC_DEVICE_STATUS, STATUS_ACKNOWLEDGE | STATUS_DRIVER);
        }

        // Clamp the requested ring size to what the device offers.
        // SAFETY: as above; queue 0 exists on any virtio-blk device.
        let dev_max = unsafe {
            w16(cc + CC_QUEUE_SELECT, 0);
            r16(cc + CC_QUEUE_SIZE)
        };
        if dev_max == 0 {
            return Err(BackendError::NoQueue);
        }
        let size = core::cmp::min(queue_size, dev_max)
            .next_power_of_two()
            .min(dev_max);

        let rings = Self::alloc_rings(size).ok_or(BackendError::NoMemory)?;

        // SAFETY: `pci.device_cfg` is the bounds-checked device-config window.
        let dc = pci.device_cfg.base;
        let (capacity, size_max, blk_size) = unsafe {
            (
                r64(dc + BLK_CFG_CAPACITY),
                r32(dc + BLK_CFG_SIZE_MAX),
                r32(dc + BLK_CFG_BLK_SIZE),
            )
        };

        Ok(Self {
            pci,
            rings,
            notify_addr: pci.notify.base,
            avail_idx: 0,
            last_used: 0,
            driver_features: 0,
            armed: false,
            capacity,
            blk_size,
            size_max,
            read_only: false,
        })
    }

    /// Allocate and zero the five ring structures.
    ///
    /// Each gets its own 4 KiB frame: the descriptor table (the binding
    /// constraint, at 16 bytes/entry -- see `validate::ring_size_fits_one_frame`)
    /// must fit inside it, and one structure per page keeps the alignment
    /// rules trivially satisfied. These frames are never freed — see the DMA
    /// lifetime note above.
    ///
    /// This driver's only caller passes a fixed `QUEUE_SIZE = 64`, well under
    /// the 256-entry limit one frame allows, so the check below cannot fail
    /// today. It exists so that changing that constant -- an easy, natural
    /// edit to raise throughput -- fails closed with `NoMemory` instead of
    /// silently overflowing a page during ring setup or reset.
    fn alloc_rings(size: u16) -> Option<Rings> {
        if !validate::ring_size_fits_one_frame(size, 4096) {
            return None;
        }
        let mut page = || crate::mm::alloc_frame_range(1).map(|f| f.start);
        let desc = page()?;
        let avail = page()?;
        let used = page()?;
        let hdr = page()?;
        let status = page()?;
        for base in [desc, avail, used, hdr, status] {
            // SAFETY: a freshly allocated identity-mapped 4 KiB frame.
            unsafe { core::ptr::write_bytes(base as *mut u8, 0, 4096) };
        }
        Some(Rings {
            desc,
            avail,
            used,
            hdr,
            status,
            size,
        })
    }

    /// The queue size actually programmed.
    pub fn queue_size(&self) -> u16 {
        self.rings.size
    }

    /// Capacity in 512-byte sectors, straight from the device config.
    pub fn capacity_512(&self) -> u64 {
        self.capacity
    }

    /// Program a queue's size and ring addresses, enable it, and tell the
    /// device the driver is live. Used by bring-up and again by reset,
    /// which clears all of it device-side.
    fn program_queue(&mut self, queue_index: u16) -> Result<(), VirtioBackendError> {
        let cc = self.pci.common.base;
        // SAFETY: bounds-checked common-config window. The ring addresses are
        // frames this backend allocated and zeroed; they stay live for the
        // lifetime of the machine, so the device may reference them freely.
        unsafe {
            w16(cc + CC_QUEUE_SELECT, queue_index);
            w16(cc + CC_QUEUE_SIZE, self.rings.size);
            w64(cc + CC_QUEUE_DESC, self.rings.desc);
            w64(cc + CC_QUEUE_DRIVER, self.rings.avail);
            w64(cc + CC_QUEUE_DEVICE, self.rings.used);

            let off = r16(cc + CC_QUEUE_NOTIFY_OFF);

            // The doorbell offset and its multiplier are both device-supplied,
            // and the write is 16 bits wide, so the *end* of the access has to
            // be inside the notify window. Refuse before arming rather than
            // ringing a wild address.
            match validate::notify_addr(
                self.pci.notify.base,
                self.pci.notify.len,
                off,
                self.pci.notify_off_multiplier,
                DOORBELL_BYTES,
            ) {
                Ok(addr) => self.notify_addr = addr,
                Err(e) => {
                    self.armed = false;
                    let failed = r8(cc + CC_DEVICE_STATUS) | STATUS_FAILED;
                    w8(cc + CC_DEVICE_STATUS, failed);
                    // The caller only sees VirtioBackendError::BadConfig from
                    // here on -- TransportError::DeviceError collapses every
                    // backend failure to one variant, since nothing branches
                    // on which one occurred. Log the real reason here, where
                    // it still exists, so it survives in the evidence trail.
                    crate::kprintln!(
                        "[BLK] {:02x}:{:02x}.{}: queue {} notify window failed validation: {:?}",
                        self.pci.bus,
                        self.pci.dev,
                        self.pci.func,
                        queue_index,
                        e
                    );
                    return Err(VirtioBackendError::BadConfig);
                }
            }

            w16(cc + CC_QUEUE_ENABLE, 1);

            // Rings are programmed and enabled; the device may now run.
            let s = r8(cc + CC_DEVICE_STATUS) | STATUS_DRIVER_OK;
            w8(cc + CC_DEVICE_STATUS, s);
        }
        self.armed = true;
        Ok(())
    }

    #[inline]
    fn desc_at(&self, idx: u16) -> u64 {
        self.rings.desc + (idx as u64) * 16
    }
}

impl VirtioBackend for MmioBackend {
    fn device_features(&self) -> u64 {
        let cc = self.pci.common.base;
        // SAFETY: bounds-checked common-config window; the select/read pair is
        // the architected way to read the 64-bit feature word 32 bits at a time.
        unsafe {
            w32(cc + CC_DEVICE_FEATURE_SELECT, 0);
            let lo = r32(cc + CC_DEVICE_FEATURE) as u64;
            w32(cc + CC_DEVICE_FEATURE_SELECT, 1);
            let hi = r32(cc + CC_DEVICE_FEATURE) as u64;
            lo | (hi << 32)
        }
    }

    fn set_driver_features(&mut self, features: u64) -> Result<(), VirtioBackendError> {
        let cc = self.pci.common.base;
        // SAFETY: bounds-checked common-config window.
        unsafe {
            w32(cc + CC_DRIVER_FEATURE_SELECT, 0);
            w32(cc + CC_DRIVER_FEATURE, features as u32);
            w32(cc + CC_DRIVER_FEATURE_SELECT, 1);
            w32(cc + CC_DRIVER_FEATURE, (features >> 32) as u32);

            let s = r8(cc + CC_DEVICE_STATUS) | STATUS_FEATURES_OK;
            w8(cc + CC_DEVICE_STATUS, s);
            // The device clears FEATURES_OK if it will not accept the set.
            if r8(cc + CC_DEVICE_STATUS) & STATUS_FEATURES_OK == 0 {
                // OR the flag in: a whole-byte write would drop ACKNOWLEDGE
                // and DRIVER, losing the record of how far bring-up got.
                let failed = r8(cc + CC_DEVICE_STATUS) | STATUS_FAILED;
                w8(cc + CC_DEVICE_STATUS, failed);
                crate::kprintln!(
                    "[BLK] {:02x}:{:02x}.{}: device cleared FEATURES_OK for set 0x{:x}",
                    self.pci.bus,
                    self.pci.dev,
                    self.pci.func,
                    features
                );
                return Err(VirtioBackendError::FeaturesRejected);
            }
        }
        // Remembered so a reset can replay it: a virtio reset clears the
        // device's negotiated set.
        self.driver_features = features;
        // VIRTIO_BLK_F_RO — a read-only medium the session must enforce.
        self.read_only = features & aios_virtio_block::features::BLK_F_RO != 0;
        Ok(())
    }

    fn set_queue(&mut self, queue_index: u16, _size: u16) -> Result<(), VirtioBackendError> {
        self.program_queue(queue_index)
    }

    fn capacity_sectors(&self) -> u64 {
        self.capacity
    }

    fn blk_size(&self) -> u32 {
        if self.blk_size == 0 {
            512
        } else {
            self.blk_size
        }
    }

    fn read_only(&self) -> bool {
        self.read_only
    }

    fn max_request_sectors(&self) -> u32 {
        // `size_max` is only defined when VIRTIO_BLK_F_SIZE_MAX was
        // negotiated. `driver_features` is set by `set_driver_features`,
        // which bring-up calls before this.
        let negotiated = self.driver_features & features::BLK_F_SIZE_MAX != 0;
        validate::max_request_sectors(negotiated, self.size_max, DEFAULT_MAX_REQUEST_SECTORS)
    }

    fn write_header(&mut self, head: u16, hdr: BlkReqHeader) {
        let slot = self.rings.hdr + (head as u64) * 16;
        // SAFETY: `head` is a descriptor index below `rings.size`, so the slot
        // is inside the header frame. The layout matches virtio_blk_req's
        // 16-byte header: type u32, reserved u32, sector u64, all LE.
        unsafe {
            w32(slot, hdr.req_type);
            w32(slot + 4, hdr.reserved);
            w64(slot + 8, hdr.sector);
        }
    }

    fn program_chain(
        &mut self,
        _head: u16,
        parts: &[u16],
        data_addr: u64,
        data_len: u32,
        device_writes: bool,
    ) {
        if parts.len() != 3 {
            return;
        }
        let (h, d, s) = (parts[0], parts[1], parts[2]);
        let hdr_addr = self.rings.hdr + (h as u64) * 16;
        let status_addr = self.rings.status + (h as u64);
        let chain = [
            (
                self.desc_at(h),
                Desc {
                    addr: hdr_addr,
                    len: 16,
                    flags: DESC_F_NEXT,
                    next: d,
                },
            ),
            (
                self.desc_at(d),
                Desc {
                    addr: data_addr,
                    len: data_len,
                    flags: DESC_F_NEXT | if device_writes { DESC_F_WRITE } else { 0 },
                    next: s,
                },
            ),
            (
                self.desc_at(s),
                Desc {
                    addr: status_addr,
                    len: 1,
                    flags: DESC_F_WRITE,
                    next: 0,
                },
            ),
        ];
        // SAFETY: each target is descriptor slot `idx < rings.size` inside the
        // descriptor frame. The device does not read these until `notify`
        // publishes the chain, which happens after the fence below.
        unsafe {
            for (at, dsc) in chain {
                w64(at, dsc.addr);
                w32(at + 8, dsc.len);
                w16(at + 12, dsc.flags);
                w16(at + 14, dsc.next);
            }
            // Status byte starts non-zero so a device that never writes it
            // cannot be mistaken for success.
            w8(status_addr, 0xFF);
        }
    }

    /// Program the two-descriptor chain of a flush: header (device-readable)
    /// then status (device-writable). There is no payload descriptor, so this
    /// is a separate seam from [`Self::program_chain`] — which guards on
    /// `parts.len() == 3` and would silently skip a flush, leaving the device
    /// to read an unprogrammed descriptor table.
    fn program_flush_chain(&mut self, _head: u16, parts: &[u16]) {
        if parts.len() != 2 {
            return;
        }
        let (h, s) = (parts[0], parts[1]);
        let hdr_addr = self.rings.hdr + (h as u64) * 16;
        let status_addr = self.rings.status + (h as u64);
        let chain = [
            (
                self.desc_at(h),
                Desc {
                    addr: hdr_addr,
                    len: 16,
                    flags: DESC_F_NEXT,
                    next: s,
                },
            ),
            (
                self.desc_at(s),
                Desc {
                    addr: status_addr,
                    len: 1,
                    flags: DESC_F_WRITE,
                    next: 0,
                },
            ),
        ];
        // SAFETY: each target is descriptor slot `idx < rings.size` inside the
        // descriptor frame. The device does not read these until `notify`
        // publishes the chain, which happens after the fence inside `notify`.
        unsafe {
            for (at, dsc) in chain {
                w64(at, dsc.addr);
                w32(at + 8, dsc.len);
                w16(at + 12, dsc.flags);
                w16(at + 14, dsc.next);
            }
            // Non-zero so a device that never writes the status byte cannot
            // be mistaken for a completed flush.
            w8(status_addr, 0xFF);
        }
    }

    fn notify(&mut self, head: u16) {
        if !self.armed {
            // No validated doorbell: writing anywhere would be a wild MMIO
            // store. Staying silent makes the request time out instead.
            return;
        }
        let size = self.rings.size;
        let ring_slot = self.rings.avail + 4 + ((self.avail_idx % size) as u64) * 2;
        // SAFETY: avail layout is flags u16, idx u16, ring[size] u16; the slot
        // is within the frame because the index is taken modulo `size`.
        unsafe {
            w16(ring_slot, head);
            // Descriptors and the ring entry must be visible before idx moves.
            fence(Ordering::Release);
            self.avail_idx = self.avail_idx.wrapping_add(1);
            w16(self.rings.avail + 2, self.avail_idx);
            // idx must be visible before the doorbell.
            fence(Ordering::Release);
            w16(self.notify_addr, 0);
        }
    }

    fn take_used(&mut self) -> Option<UsedElem> {
        if !self.armed {
            return None;
        }
        // SAFETY: used layout is flags u16, idx u16, ring[size]{id u32, len u32}.
        let used_idx = unsafe { r16(self.rings.used + 2) };
        if used_idx == self.last_used {
            return None;
        }
        // The idx read must precede the entry read it authorizes.
        fence(Ordering::Acquire);
        let size = self.rings.size;
        let slot = self.rings.used + 4 + ((self.last_used % size) as u64) * 8;
        // SAFETY: slot is within the used frame (index taken modulo `size`);
        // the status byte is the one this chain's third descriptor pointed at,
        // which the device has now written.
        // `id` comes out of memory the device writes and it indexes the
        // status slab, so it is validated at FULL WIDTH before being narrowed
        // or dereferenced. Narrowing first is unsound: 0x1_0000 truncates to
        // slot 0, which would reclaim a different live request and read the
        // wrong status byte. The transport's ownership check runs too late to
        // help -- by then the address has already been dereferenced here.
        let (raw_id, len) = unsafe { (r32(slot), r32(slot + 4)) };
        self.last_used = self.last_used.wrapping_add(1);
        let id = match validate::used_id(raw_id, size) {
            Ok(id) => id,
            Err(_) => {
                // Nothing this driver ever made available. The entry is
                // consumed so the ring drains, but no completion is reported
                // and no unrelated buffer is released.
                return None;
            }
        };
        // SAFETY: `id` is below `rings.size`, so the status byte lies inside
        // the status frame; the device wrote it for this chain.
        let status = unsafe { r8(self.rings.status + (id as u64)) };
        Some(UsedElem {
            head: id,
            len,
            status,
        })
    }

    fn reset(&mut self) -> Result<(), VirtioBackendError> {
        let cc = self.pci.common.base;
        // SAFETY: bounds-checked common-config window.
        unsafe {
            w8(cc + CC_DEVICE_STATUS, 0);
            let mut spins = 0u32;
            while r8(cc + CC_DEVICE_STATUS) != 0 && spins < RESET_SPINS {
                spins += 1;
                core::hint::spin_loop();
            }
            if r8(cc + CC_DEVICE_STATUS) != 0 {
                // The device never acknowledged, so it may still be reading
                // the descriptor table and writing the used ring. Quarantine:
                // leave every ring exactly as it is, stay disarmed, and report
                // the failure so the session enters Failed and keeps its DMA
                // tokens instead of handing them back to callers.
                self.armed = false;
                crate::kprintln!(
                    "[BLK] {:02x}:{:02x}.{}: reset unacknowledged after {} spins, quarantining",
                    self.pci.bus,
                    self.pci.dev,
                    self.pci.func,
                    RESET_SPINS
                );
                return Err(VirtioBackendError::ResetTimeout);
            }
            // The device acknowledged and has dropped every buffer reference,
            // so the rings can safely be cleared of stale chains.
            core::ptr::write_bytes(self.rings.desc as *mut u8, 0, 4096);
            core::ptr::write_bytes(self.rings.avail as *mut u8, 0, 4096);
            core::ptr::write_bytes(self.rings.used as *mut u8, 0, 4096);
            w8(cc + CC_DEVICE_STATUS, STATUS_ACKNOWLEDGE);
            w8(cc + CC_DEVICE_STATUS, STATUS_ACKNOWLEDGE | STATUS_DRIVER);

            // A reset clears the device's negotiated feature set, so replay
            // the one bring-up settled on rather than leaving it empty.
            w32(cc + CC_DRIVER_FEATURE_SELECT, 0);
            w32(cc + CC_DRIVER_FEATURE, self.driver_features as u32);
            w32(cc + CC_DRIVER_FEATURE_SELECT, 1);
            w32(cc + CC_DRIVER_FEATURE, (self.driver_features >> 32) as u32);
            let st = r8(cc + CC_DEVICE_STATUS) | STATUS_FEATURES_OK;
            w8(cc + CC_DEVICE_STATUS, st);
        }
        self.avail_idx = 0;
        self.last_used = 0;
        // Queue size, ring addresses and queue_enable are all cleared by the
        // reset too, and DRIVER_OK has to be set again. Without this the
        // session would return to Ready over a device that silently drops
        // every doorbell.
        self.program_queue(0)
    }
}
