//! Pure, host-testable AMD iGPU identify and register-window layout rules for
//! GPU-7 steps 1 and 2.
//!
//! No `crate::` dependencies and no allocator, so `xtask/src/gpu_tests.rs`
//! compiles this exact file and exercises the same decisions the kernel makes
//! before it touches a device. See `docs/plans/GPU7_AMD_RAPHAEL.md` §4 steps 1-2
//! and `docs/research/MEOW_RAPHAEL_KFD_READBACK_20261204.md` for the measured
//! values every constant below is taken from.

/// AMD's PCI vendor id.
pub const AMD_VENDOR: u16 = 0x1002;

/// The Raphael iGPU on meow (`13:00.0`, `lspci -nn`: `1002:164e` rev `c1`).
pub const RAPHAEL_DEVICE: u16 = 0x164e;

/// Revision byte meow reports for its Raphael (`/sys/bus/pci/devices/.../revision`).
#[cfg(test)]
pub const RAPHAEL_REV_C1: u8 = 0xc1;

/// PCI base class / sub-class of the Raphael: `0300` VGA compatible controller.
pub const CLASS_DISPLAY: u8 = 0x03;
pub const CLASS_VGA: u8 = 0x00;

/// BAR indices the register windows live in (`resource0` = BAR0, `resource2` = BAR2).
pub const REG_BAR: usize = 0;
pub const DOORBELL_BAR: usize = 2;

/// Measured BAR0 size on meow: 256 MiB register window, mapped UC.
pub const REG_WINDOW_BYTES: u64 = 256 * (1 << 20);

/// Measured BAR2 size on meow: 2 MiB doorbell aperture, mapped WC.
pub const DOORBELL_WINDOW_BYTES: u64 = 2 * (1 << 20);

/// KFD's `gfx_target_version` encoding: `major * 10000 + minor * 100 + revision`.
/// Kaveri (GC 7.0) reads `70000`, Carrizo (GC 8.0.1) reads `80001`
/// (`drivers/gpu/drm/amd/amdkfd/kfd_device.c:262-273`); meow's Raphael (GC 10.3.6)
/// reads `100306`.
pub const fn gc_version(major: u32, minor: u32, revision: u32) -> u32 {
    major * 10_000 + minor * 100 + revision
}

/// The GC families this driver knows how to drive. meow's card is 10.3.6; 10.3.7
/// is the sibling from the same upstream change (`7c4f4f197e0c`) and shares the
/// NV common init path and the `gfx_v10_0.c` implementation.
pub const GC_10_3_6: u32 = gc_version(10, 3, 6);
pub const GC_10_3_7: u32 = gc_version(10, 3, 7);

/// Split a `gfx_target_version` back into `(major, minor, revision)`.
#[cfg(test)]
pub const fn parse_gc_version(gfx_target_version: u32) -> (u32, u32, u32) {
    let major = gfx_target_version / 10_000;
    let minor = (gfx_target_version / 100) % 100;
    let revision = gfx_target_version % 100;
    (major, minor, revision)
}

/// True when `gfx_target_version` names a GC family this driver drives.
pub const fn is_supported_gc(gfx_target_version: u32) -> bool {
    gfx_target_version == GC_10_3_6 || gfx_target_version == GC_10_3_7
}

/// What a PCI function is, relative to what GPU-7 wants.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AmdKind {
    /// The Raphael iGPU GPU-7 drives.
    Raphael,
    /// Some other AMD device: must never be touched by the GPU-7 path.
    OtherAmd,
    /// Not an AMD device at all.
    NotAmd,
}

/// Classify a PCI function by vendor/device id. The GPU-7 path only ever
/// proceeds for [`AmdKind::Raphael`]; everything else is refused before any
/// config or BAR access.
pub const fn classify(vendor: u16, device: u16) -> AmdKind {
    if vendor != AMD_VENDOR {
        AmdKind::NotAmd
    } else if device == RAPHAEL_DEVICE {
        AmdKind::Raphael
    } else {
        AmdKind::OtherAmd
    }
}

/// Why a function that claims to be the Raphael iGPU was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdentifyError {
    /// Not an AMD device, or an AMD device that is not the Raphael.
    NotRaphael,
    /// Not a display-class function (`0300`).
    NotDisplayClass,
    /// BAR0 is not the measured 256 MiB MMIO register window.
    RegBarMismatch,
    /// BAR2 is not the measured 2 MiB MMIO doorbell aperture.
    DoorbellBarMismatch,
}

/// A validated register-window layout: the two BARs GPU-7 maps, with the sizes
/// the driver is allowed to map.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RegWindows {
    /// BAR0 physical base, mapped UC for GFX/CP/HQD registers.
    pub regs_phys: u64,
    /// Bytes to map for the register window (measured 256 MiB).
    pub regs_bytes: u64,
    /// BAR2 physical base, mapped WC for the doorbell aperture.
    pub doorbell_phys: u64,
    /// Bytes to map for the doorbell window (measured 2 MiB).
    pub doorbell_bytes: u64,
}

/// The PCI facts identify needs from one function, copied out of `PciDevice` so
/// this module stays free of `crate::` types.
#[derive(Clone, Copy, Debug)]
pub struct PciFacts {
    pub vendor: u16,
    pub device: u16,
    pub revision: u8,
    pub class_base: u8,
    pub class_sub: u8,
    pub bars: [u64; 6],
    pub bar_sizes: [u64; 6],
    pub bar_is_io: [bool; 6],
}

/// Validate that a function is the Raphael iGPU and that its BARs match the
/// layout measured on meow. Returns the two windows to map, or the reason the
/// function was refused. The caller must not touch BARs of a refused function.
pub fn identify(facts: &PciFacts) -> Result<RegWindows, IdentifyError> {
    match classify(facts.vendor, facts.device) {
        AmdKind::Raphael => {}
        AmdKind::OtherAmd | AmdKind::NotAmd => return Err(IdentifyError::NotRaphael),
    }
    if facts.class_base != CLASS_DISPLAY || facts.class_sub != CLASS_VGA {
        return Err(IdentifyError::NotDisplayClass);
    }
    if !bar_is(facts, REG_BAR, REG_WINDOW_BYTES) {
        return Err(IdentifyError::RegBarMismatch);
    }
    if !bar_is(facts, DOORBELL_BAR, DOORBELL_WINDOW_BYTES) {
        return Err(IdentifyError::DoorbellBarMismatch);
    }
    Ok(RegWindows {
        regs_phys: facts.bars[REG_BAR],
        regs_bytes: REG_WINDOW_BYTES,
        doorbell_phys: facts.bars[DOORBELL_BAR],
        doorbell_bytes: DOORBELL_WINDOW_BYTES,
    })
}

/// True when BAR `index` is a memory BAR of exactly `bytes` bytes at a non-zero
/// base. The measured sizes are exact: a different size means this is not the
/// device the driver was written against, so it is refused rather than mapped
/// with a guess.
const fn bar_is(facts: &PciFacts, index: usize, bytes: u64) -> bool {
    facts.bars[index] != 0 && !facts.bar_is_io[index] && facts.bar_sizes[index] == bytes
}

/// Version-register offsets inside the register window, for step 2's golden
/// reads. These are the IP-discovery entry points the driver validates before
/// trusting any version word; step 3 (creed-mx5029sp) parses the table itself.
#[cfg(target_os = "uefi")]
pub mod regs {
    /// `mmGC_VERSION` — the GC IP version word, read to classify the family
    /// before the discovery table is parsed.
    pub const GC_VERSION: u64 = 0x0d2b;
    /// `mmGRBM_STATUS` — the GFX block status word (read-only, safe to poll).
    pub const GRBM_STATUS: u64 = 0x0d10;
}

/// The `mmGC_VERSION` word this driver accepts, split into the fields the
/// register header names (`gc_10_3_0_sh_mask.h`: `GC_VERSION_MAJOR` bits 19:16,
/// `GC_VERSION_MINOR` bits 15:12, `GC_VERSION_REV` bits 11:8).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GcVersionReg {
    pub major: u32,
    pub minor: u32,
    pub revision: u32,
}

/// Decode a raw `mmGC_VERSION` word into its named fields.
pub const fn decode_gc_version_reg(raw: u32) -> GcVersionReg {
    GcVersionReg {
        major: (raw >> 16) & 0x0f,
        minor: (raw >> 12) & 0x0f,
        revision: (raw >> 8) & 0x0f,
    }
}

/// The `gfx_target_version` a `mmGC_VERSION` word corresponds to, so the
/// register read and the KFD-style version word can be compared directly.
pub const fn gc_version_reg_to_target(reg: GcVersionReg) -> u32 {
    gc_version(reg.major, reg.minor, reg.revision)
}

/// True when a `mmGC_VERSION` word names a supported GC family.
#[cfg(test)]
pub const fn is_supported_gc_reg(raw: u32) -> bool {
    is_supported_gc(gc_version_reg_to_target(decode_gc_version_reg(raw)))
}
