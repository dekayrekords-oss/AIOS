//! Virtio-over-PCI capability discovery (modern, virtio 1.0+).
//!
//! The device exposes its config structures through vendor-specific PCI
//! capabilities. Each capability names a cfg_type, the BAR it lives in, and
//! its offset/length inside that BAR. This module parses a captured PCI
//! config space (a plain byte slice, standard layout with the capability
//! list pointer at 0x34) into typed locations. No MMIO happens here — the
//! kernel backend maps the named BARs later.

/// Standard vendor-specific PCI capability type.
pub const PCI_CAP_VENDOR: u8 = 0x09;

/// virtio common configuration structure.
pub const CAP_COMMON_CFG: u8 = 1;
/// Notification area (virtqueue kick doorbells).
pub const CAP_NOTIFY_CFG: u8 = 2;
/// ISR status.
pub const CAP_ISR_CFG: u8 = 3;
/// Device-specific configuration (virtio-blk geometry).
pub const CAP_DEVICE_CFG: u8 = 4;

/// Virtio modern PCI identity: vendor 0x1AF4, device 0x1040..=0x107F
/// (virtio-blk is 0x1042).
pub const VIRTIO_PCI_VENDOR_ID: u16 = 0x1AF4;
pub const VIRTIO_PCI_DEVICE_ID_RANGE: core::ops::RangeInclusive<u16> = 0x1040..=0x107F;
pub const VIRTIO_BLK_DEVICE_ID: u16 = 0x1042;

/// Where one virtio config structure lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CapLoc {
    /// PCI BAR index the structure is in.
    pub bar: u8,
    /// Offset within the BAR.
    pub offset: u32,
    /// Structure length in bytes.
    pub length: u32,
}

/// The capability set a modern virtio device must (mostly) expose.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VirtioPciCaps {
    pub common: CapLoc,
    pub notify: CapLoc,
    pub isr: CapLoc,
    /// Optional: only present when the device has device-specific config
    /// (virtio-blk does).
    pub device: Option<CapLoc>,
    /// Multiply the virtqueue index by this to get the notify offset within
    /// the notify area (per-queue doorbell stride).
    pub notify_off_multiplier: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PciError {
    /// Config space shorter than the fixed header.
    TooShort,
    /// Malformed capability list (bad pointer, overrun, loop).
    BadCapList,
    /// A mandatory capability is missing. Payload: the cfg_type.
    MissingCap(u8),
}

/// True if the given PCI identity is a modern virtio device.
pub fn identify(vendor_id: u16, device_id: u16) -> bool {
    vendor_id == VIRTIO_PCI_VENDOR_ID && VIRTIO_PCI_DEVICE_ID_RANGE.contains(&device_id)
}

/// True if it is a modern virtio-blk device in particular.
pub fn identify_blk(vendor_id: u16, device_id: u16) -> bool {
    vendor_id == VIRTIO_PCI_VENDOR_ID && device_id == VIRTIO_BLK_DEVICE_ID
}

/// Parse the virtio capability set out of a PCI config space.
///
/// `cfg` must be at least 0x40 bytes; byte 0x34 is the capability list head
/// pointer (offset into `cfg`). Every vendor capability must be at least 16
/// bytes (the `virtio_pci_cap` header); the notify capability additionally
/// carries `notify_off_multiplier` when its declared length is >= 20.
pub fn parse_caps(cfg: &[u8]) -> Result<VirtioPciCaps, PciError> {
    if cfg.len() < 0x40 {
        return Err(PciError::TooShort);
    }
    let mut common: Option<CapLoc> = None;
    let mut notify: Option<CapLoc> = None;
    let mut isr: Option<CapLoc> = None;
    let mut device: Option<CapLoc> = None;
    let mut notify_off_multiplier: u32 = 0;

    let mut next = cfg[0x34] as usize;
    let mut visited = 0;
    while next != 0 {
        visited += 1;
        // A sane device has a handful of caps; guard against loops and
        // pointers that run off the config space.
        if visited > 48 || next + 16 > cfg.len() {
            return Err(PciError::BadCapList);
        }
        let vndr = cfg[next];
        let following = cfg[next + 1] as usize;
        let cap_len = cfg[next + 2] as usize;
        if vndr == PCI_CAP_VENDOR && cap_len >= 16 {
            let cfg_type = cfg[next + 3];
            let bar = cfg[next + 4];
            let offset =
                u32::from_le_bytes([cfg[next + 8], cfg[next + 9], cfg[next + 10], cfg[next + 11]]);
            let length = u32::from_le_bytes([
                cfg[next + 12],
                cfg[next + 13],
                cfg[next + 14],
                cfg[next + 15],
            ]);
            let loc = CapLoc {
                bar,
                offset,
                length,
            };
            match cfg_type {
                CAP_COMMON_CFG => common = Some(loc),
                CAP_NOTIFY_CFG => {
                    notify = Some(loc);
                    if cap_len >= 20 {
                        notify_off_multiplier = u32::from_le_bytes([
                            cfg[next + 16],
                            cfg[next + 17],
                            cfg[next + 18],
                            cfg[next + 19],
                        ]);
                    }
                }
                CAP_ISR_CFG => isr = Some(loc),
                CAP_DEVICE_CFG => device = Some(loc),
                _ => {}
            }
        }
        next = following;
    }

    Ok(VirtioPciCaps {
        common: common.ok_or(PciError::MissingCap(CAP_COMMON_CFG))?,
        notify: notify.ok_or(PciError::MissingCap(CAP_NOTIFY_CFG))?,
        isr: isr.ok_or(PciError::MissingCap(CAP_ISR_CFG))?,
        device,
        notify_off_multiplier,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a 256-byte config space with the given vendor caps, chained
    /// from 0x40. Tuple: (cfg_type, bar, offset, length, optional multiplier).
    fn cfg_with_caps(caps: &[(u8, u8, u32, u32, Option<u32>)]) -> Vec<u8> {
        let mut cfg = vec![0u8; 256];
        let mut prev: Option<usize> = None;
        let mut at = 0x40usize;
        for &(typ, bar, off, len, mult) in caps {
            let cap_len: u8 = if mult.is_some() { 20 } else { 16 };
            cfg[at] = PCI_CAP_VENDOR;
            cfg[at + 2] = cap_len;
            cfg[at + 3] = typ;
            cfg[at + 4] = bar;
            cfg[at + 8..at + 12].copy_from_slice(&off.to_le_bytes());
            cfg[at + 12..at + 16].copy_from_slice(&len.to_le_bytes());
            if let Some(m) = mult {
                cfg[at + 16..at + 20].copy_from_slice(&m.to_le_bytes());
            }
            if let Some(p) = prev {
                cfg[p + 1] = at as u8;
            } else {
                cfg[0x34] = at as u8;
            }
            prev = Some(at);
            at += cap_len as usize;
        }
        cfg
    }

    fn standard_cfg() -> Vec<u8> {
        cfg_with_caps(&[
            (CAP_COMMON_CFG, 4, 0x0000, 0x38, None),
            (CAP_ISR_CFG, 4, 0x0060, 0x01, None),
            (CAP_DEVICE_CFG, 4, 0x0100, 0x28, None),
            (CAP_NOTIFY_CFG, 4, 0x0040, 0x18, Some(4)),
        ])
    }

    #[test]
    fn identify_matches_modern_blk() {
        assert!(identify_blk(0x1AF4, 0x1042));
        assert!(identify(0x1AF4, 0x1042));
        assert!(!identify_blk(0x1AF4, 0x1001)); // legacy/transitional
        assert!(!identify_blk(0x8086, 0x1042));
        assert!(!identify(0x1AF4, 0x1234));
    }

    #[test]
    fn parses_all_caps_and_multiplier() {
        let caps = parse_caps(&standard_cfg()).unwrap();
        assert_eq!(
            caps.common,
            CapLoc {
                bar: 4,
                offset: 0x0000,
                length: 0x38
            }
        );
        assert_eq!(
            caps.notify,
            CapLoc {
                bar: 4,
                offset: 0x0040,
                length: 0x18
            }
        );
        assert_eq!(
            caps.isr,
            CapLoc {
                bar: 4,
                offset: 0x0060,
                length: 0x01
            }
        );
        assert_eq!(
            caps.device,
            Some(CapLoc {
                bar: 4,
                offset: 0x0100,
                length: 0x28
            })
        );
        assert_eq!(caps.notify_off_multiplier, 4);
    }

    #[test]
    fn device_cap_is_optional() {
        let cfg = cfg_with_caps(&[
            (CAP_COMMON_CFG, 0, 0x0000, 0x38, None),
            (CAP_NOTIFY_CFG, 2, 0x3000, 0x04, Some(0)),
            (CAP_ISR_CFG, 3, 0x0000, 0x01, None),
        ]);
        let caps = parse_caps(&cfg).unwrap();
        assert_eq!(caps.device, None);
        assert_eq!(caps.notify.bar, 2);
        assert_eq!(caps.isr.bar, 3);
    }

    #[test]
    fn missing_common_cap_is_an_error() {
        let cfg = cfg_with_caps(&[
            (CAP_NOTIFY_CFG, 0, 0x3000, 0x04, None),
            (CAP_ISR_CFG, 0, 0x0000, 0x01, None),
        ]);
        assert_eq!(parse_caps(&cfg), Err(PciError::MissingCap(CAP_COMMON_CFG)));
        assert_eq!(parse_caps(&[0u8; 0x20]), Err(PciError::TooShort));
    }

    #[test]
    fn garbage_cap_pointer_is_rejected() {
        let mut cfg = vec![0u8; 256];
        cfg[0x34] = 0xF0; // 0xF0 + 16 > 256? no: 0xF0+16 = 256 — make it truly overrun
        cfg[0x34] = 0xF8;
        assert_eq!(parse_caps(&cfg), Err(PciError::BadCapList));

        // Self-referencing loop: cap points at itself, never terminating.
        let mut cfg2 = vec![0u8; 256];
        cfg2[0x34] = 0x40;
        cfg2[0x40] = PCI_CAP_VENDOR;
        cfg2[0x41] = 0x40;
        cfg2[0x42] = 16;
        cfg2[0x43] = CAP_COMMON_CFG;
        assert_eq!(parse_caps(&cfg2), Err(PciError::BadCapList));
    }
}
