//! Modern (virtio 1.0) virtio-over-PCI discovery for the kernel side.
//!
//! Finds a virtio-blk function, enables its memory decode and bus mastering,
//! and resolves the four capability regions the driver needs to real MMIO
//! addresses. Nothing here touches a virtqueue; it only turns "a device is on
//! the bus somewhere" into a set of addresses the backend can use.
//!
//! Firmware puts virtio's 64-bit BAR far above the identity map — OVMF hands
//! this device a window around 768 GiB — so each capability region is mapped
//! explicitly here, uncached and non-executable, before anything reads it.

use alloc::vec::Vec;

use crate::arch::x86_64::pci;

use super::validate;

/// virtio vendor ID.
const VIRTIO_VENDOR: u16 = 0x1AF4;
/// Modern virtio-blk device ID (transitional 0x1001 is also accepted).
const VIRTIO_BLK_MODERN: u16 = 0x1042;
const VIRTIO_BLK_LEGACY: u16 = 0x1001;

/// PCI capability ID for a vendor-specific (virtio) capability.
const CAP_ID_VENDOR: u8 = 0x09;

/// Smallest common-config window the backend will touch: it writes
/// `queue_device` at 0x30..0x38.
const MIN_COMMON_CFG: u64 = 0x38;
/// virtio-blk device config: the backend reads `blk_size` at 0x14..0x18.
const MIN_DEVICE_CFG: u64 = 0x18;
/// A notify window must at least hold one 16-bit doorbell.
const MIN_NOTIFY_CFG: u64 = 2;

/// virtio capability `cfg_type` values.
const CFG_COMMON: u8 = 1;
const CFG_NOTIFY: u8 = 2;
const CFG_ISR: u8 = 3;
const CFG_DEVICE: u8 = 4;

/// PCI command register bits.
const CMD_MEM_SPACE: u32 = 1 << 1;
const CMD_BUS_MASTER: u32 = 1 << 2;

/// One resolved virtio capability region.
#[derive(Debug, Clone, Copy, Default)]
pub struct CapRegion {
    /// MMIO base of this region (BAR base + capability offset).
    pub base: u64,
    /// Region length in bytes, as the capability reports it.
    pub len: u32,
}

/// A discovered virtio-blk PCI function with its capability regions resolved.
#[derive(Debug, Clone, Copy)]
pub struct VirtioPciDevice {
    pub bus: u32,
    pub dev: u32,
    pub func: u32,
    pub common: CapRegion,
    pub notify: CapRegion,
    pub isr: CapRegion,
    pub device_cfg: CapRegion,
    /// Multiplier for a queue's notify offset, from the notify capability.
    pub notify_off_multiplier: u32,
}

/// Read one BAR and return `(base, size)`.
///
/// The size is not readable directly: PCI requires writing all-ones and
/// reading back the mask of writable address bits. That is a destructive
/// probe, so the caller must have **memory decode disabled** first --
/// otherwise the device briefly decodes at the all-ones address, which on a
/// shared bus can alias something else. The original value is restored before
/// returning.
///
/// Returns `None` for an I/O BAR, an unimplemented BAR (base or size zero) or
/// a 64-bit BAR in the last slot. Without the size there is nothing to
/// validate a capability window against, and a capability's own `length`
/// field is only the device describing itself.
fn bar_window(bus: u32, dev: u32, func: u32, bar: u8) -> Option<(u64, u64)> {
    if bar > 5 {
        return None;
    }
    let off = 0x10 + (bar as u32) * 4;
    let low = pci::read_config_u32(bus, dev, func, off);
    // Bit 0 set means an I/O-space BAR; virtio modern caps live in memory.
    if low & 1 != 0 {
        return None;
    }
    let is_64 = validate::is_64bit_memory_bar(low);
    if is_64 && bar == 5 {
        return None;
    }

    let base_lo = (low & 0xFFFF_FFF0) as u64;
    let high = if is_64 {
        pci::read_config_u32(bus, dev, func, off + 4)
    } else {
        0
    };
    let base = base_lo | ((high as u64) << 32);
    if base == 0 {
        // Firmware left this BAR unassigned.
        return None;
    }

    // Size probe. Decode must already be off; restore both dwords after.
    pci::write_config_u32(bus, dev, func, off, 0xFFFF_FFFF);
    let mask_lo = pci::read_config_u32(bus, dev, func, off);
    let mask_hi = if is_64 {
        pci::write_config_u32(bus, dev, func, off + 4, 0xFFFF_FFFF);
        let m = pci::read_config_u32(bus, dev, func, off + 4);
        pci::write_config_u32(bus, dev, func, off + 4, high);
        m
    } else {
        0xFFFF_FFFF
    };
    pci::write_config_u32(bus, dev, func, off, low);

    let size = validate::bar_size(mask_lo, mask_hi, is_64).ok()?;
    Some((base, size))
}

/// Identity-map an MMIO window so the CPU can reach it.
///
/// Device registers must not be cached or speculatively executed, so the
/// window is mapped uncacheable (`CACHE_DISABLE | WRITE_THROUGH`) and NX.
/// Mapping is idempotent: overlapping capability regions in the same BAR map
/// the same pages twice, which is harmless.
fn map_mmio(base: u64, len: u64) -> Result<(), &'static str> {
    use crate::mm::vmm;
    if len == 0 {
        return Err("empty MMIO window");
    }
    // A malformed 64-bit BAR plus a large length must not wrap to a low
    // address that happens to be mapped already.
    let end = base.checked_add(len).ok_or("MMIO window wraps")?;
    const CR3_ADDR: u64 = 0x000F_FFFF_FFFF_F000;
    // SAFETY: reading CR3 is a plain register read; the value is the active
    // PML4 this code is already running on.
    let pml4 = unsafe { vmm::read_cr3() } & CR3_ADDR;
    let attrs = vmm::flags::PRESENT
        | vmm::flags::WRITABLE
        | vmm::flags::CACHE_DISABLE
        | vmm::flags::WRITE_THROUGH
        | vmm::flags::NXE;
    vmm::map_identity(pml4, base, end, attrs)
}

/// Dump a function's PCI capability chain and its sized BARs.
///
/// Bring-up diagnostic: when discovery finds nothing, this distinguishes a
/// missing capability chain from one whose windows failed validation. It is
/// what identified the 64-bit BAR living outside the identity map.
pub fn dump_caps(bus: u32, dev: u32, func: u32) {
    let cmd = pci::read_config_u32(bus, dev, func, 0x04);
    crate::kprintln!(
        "[BLK]   {:02x}:{:02x}.{} status=0x{:04x} caps_bit={}",
        bus,
        dev,
        func,
        cmd >> 16,
        (cmd >> 16) & (1 << 4) != 0
    );
    if (cmd >> 16) & (1 << 4) == 0 {
        return;
    }
    pci::write_config_u32(bus, dev, func, 0x04, cmd & !CMD_MEM_SPACE);
    let mut bars: [Option<(u64, u64)>; 6] = [None; 6];
    let mut i: usize = 0;
    while i < 6 {
        bars[i] = bar_window(bus, dev, func, i as u8);
        if let Some((base, size)) = bars[i] {
            crate::kprintln!("[BLK]   bar{} base=0x{:x} size=0x{:x}", i, base, size);
        }
        // The low dword's type bits say whether this BAR is 64-bit
        // regardless of whether bar_window accepted or rejected it (a
        // malformed-but-real 64-bit BAR still consumes two slots). A 64-bit
        // BAR's upper dword is address bits, not an independent BAR header,
        // and must never be probed as bar[i + 1].
        let low = pci::read_config_u32(bus, dev, func, 0x10 + (i as u32) * 4);
        i += if i < 5 && validate::is_64bit_memory_bar(low) {
            2
        } else {
            1
        };
    }
    pci::write_config_u32(bus, dev, func, 0x04, cmd);

    let mut ptr = pci::read_config_u8(bus, dev, func, 0x34) & 0xFC;
    let mut guard = 0;
    while ptr != 0 && guard < 48 {
        guard += 1;
        let off = ptr as u32;
        let id = pci::read_config_u8(bus, dev, func, off);
        let next = pci::read_config_u8(bus, dev, func, off + 1) & 0xFC;
        if id == CAP_ID_VENDOR {
            crate::kprintln!(
                "[BLK]   cap@0x{:02x} cfg_type={} bar={} off=0x{:x} len=0x{:x}",
                off,
                pci::read_config_u8(bus, dev, func, off + 3),
                pci::read_config_u8(bus, dev, func, off + 4),
                pci::read_config_u32(bus, dev, func, off + 8),
                pci::read_config_u32(bus, dev, func, off + 12)
            );
        }
        ptr = next;
    }
}

impl VirtioPciDevice {
    /// Scan bus 0 for every virtio-blk function and resolve its capabilities.
    ///
    /// Only bus 0 is scanned: QEMU's `virtio-blk-pci` lands there in every
    /// machine type this kernel boots, and a full recursive enumeration is
    /// not needed to prove the path.
    ///
    /// Returns every device found, in bus order, because the machine carries
    /// more than one: a writable scratch disk and a read-only one. Telling
    /// them apart is the point — a driver that reported the same answer for
    /// both would not be reading the device at all.
    pub fn probe_all() -> Vec<Self> {
        let mut found = Vec::new();
        for dev in 0..32u32 {
            for func in 0..8u32 {
                let id = pci::read_config_u32(0, dev, func, 0x00);
                if id == 0xFFFF_FFFF {
                    continue;
                }
                let vendor = (id & 0xFFFF) as u16;
                let device = (id >> 16) as u16;
                if vendor != VIRTIO_VENDOR {
                    continue;
                }
                if device != VIRTIO_BLK_MODERN && device != VIRTIO_BLK_LEGACY {
                    continue;
                }
                if let Some(d) = Self::resolve(0, dev, func) {
                    found.push(d);
                }
            }
        }
        found
    }

    /// First virtio-blk function on the bus, if any.
    pub fn probe() -> Option<Self> {
        Self::probe_all().into_iter().next()
    }

    fn resolve(bus: u32, dev: u32, func: u32) -> Option<Self> {
        let cmd = pci::read_config_u32(bus, dev, func, 0x04);

        // Capabilities are only meaningful when the status bit says so.
        if (cmd >> 16) & (1 << 4) == 0 {
            return None;
        }

        // Size the BARs with memory decode OFF: sizing writes all-ones into
        // the BAR, and a decoding device would briefly claim that address.
        pci::write_config_u32(bus, dev, func, 0x04, cmd & !CMD_MEM_SPACE);
        let mut bars: [Option<(u64, u64)>; 6] = [None; 6];
        let mut i: usize = 0;
        while i < 6 {
            bars[i] = bar_window(bus, dev, func, i as u8);
            // See dump_caps for why this skip is required: a 64-bit BAR's
            // upper dword is address bits, not an independent BAR header,
            // and must never be reprobed as bar[i + 1] -- doing so risks a
            // destructive size-probe write landing on a register that is
            // still part of a real, in-use BAR.
            let low = pci::read_config_u32(bus, dev, func, 0x10 + (i as u32) * 4);
            i += if i < 5 && validate::is_64bit_memory_bar(low) {
                2
            } else {
                1
            };
        }
        // Decode and bus mastering on, now that the BARs are back in place.
        pci::write_config_u32(bus, dev, func, 0x04, cmd | CMD_MEM_SPACE | CMD_BUS_MASTER);

        let mut common = CapRegion::default();
        let mut notify = CapRegion::default();
        let mut isr = CapRegion::default();
        let mut device_cfg = CapRegion::default();
        let mut notify_off_multiplier = 0u32;

        let mut ptr = pci::read_config_u8(bus, dev, func, 0x34) & 0xFC;
        // A malformed capability list must not spin forever.
        let mut guard = 0;
        while ptr != 0 && guard < 48 {
            guard += 1;
            let off = ptr as u32;
            let id = pci::read_config_u8(bus, dev, func, off);
            let next = pci::read_config_u8(bus, dev, func, off + 1) & 0xFC;
            if id == CAP_ID_VENDOR {
                let cfg_type = pci::read_config_u8(bus, dev, func, off + 3);
                let bar = pci::read_config_u8(bus, dev, func, off + 4);
                let cap_off = pci::read_config_u32(bus, dev, func, off + 8);
                let cap_len = pci::read_config_u32(bus, dev, func, off + 12);
                // Each window must be big enough for the registers that will
                // be read from it, and must lie inside a BAR whose size was
                // actually probed -- the capability's own length field is the
                // device describing itself, not evidence.
                let min_len = match cfg_type {
                    CFG_COMMON => MIN_COMMON_CFG,
                    CFG_DEVICE => MIN_DEVICE_CFG,
                    CFG_NOTIFY => MIN_NOTIFY_CFG,
                    _ => 1,
                };
                let resolved =
                    bars.get(bar as usize)
                        .copied()
                        .flatten()
                        .and_then(|(base, size)| {
                            validate::cap_window(base, size, cap_off, cap_len, min_len).ok()
                        });
                if let Some(addr) = resolved {
                    let region = CapRegion {
                        base: addr,
                        len: cap_len,
                    };
                    // The window has to be mapped before anything reads it.
                    if map_mmio(region.base, cap_len as u64).is_ok() {
                        match cfg_type {
                            CFG_COMMON => common = region,
                            CFG_NOTIFY => {
                                notify = region;
                                notify_off_multiplier =
                                    pci::read_config_u32(bus, dev, func, off + 16);
                            }
                            CFG_ISR => isr = region,
                            CFG_DEVICE => device_cfg = region,
                            _ => {}
                        }
                    }
                }
            }
            ptr = next;
        }

        // Without a common config and a notify region there is no device to
        // drive; refuse rather than dereference a zero base later.
        if common.base == 0 || notify.base == 0 || device_cfg.base == 0 {
            return None;
        }

        Some(Self {
            bus,
            dev,
            func,
            common,
            notify,
            isr,
            device_cfg,
            notify_off_multiplier,
        })
    }
}
