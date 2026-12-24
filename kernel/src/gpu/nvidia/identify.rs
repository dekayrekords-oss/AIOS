//! Pure, host-testable NVIDIA GA102 identify and BAR-layout rules for GPU-9
//! step 1.
//!
//! No `crate::` dependencies and no allocator, so `xtask/src/gpu_tests.rs`
//! compiles this exact file and exercises the same decisions the kernel makes
//! before it touches a device. The shape mirrors
//! `kernel/src/gpu/amd_identify.rs` (GPU-7 steps 1+2) so the two read alike.
//!
//! Every measured value comes from `docs/plans/GPU9_GSP_BRINGUP.md` §1, which
//! read `meow` read-only on 2026-12-04 (`lspci -vv`, sysfs `resource`). The
//! register offsets cite the MIT `open-gpu-kernel-modules` tree at pin
//! `a4b95f6a2db0bba10ccaccef79190a3c18dcf14a` (driver `620.73.04`); nothing is
//! derived from a firmware blob, which `LICENCE.nvidia` forbids
//! (`GPU_LICENCES.md` §7.1).

/// NVIDIA's PCI vendor id.
pub const NVIDIA_VENDOR: u16 = 0x10de;

/// The GA102 RTX 3090 on meow at `01:00.0` (`lspci -vv`: `10de:2204` rev `a1`).
pub const GA102_3090_DEVICE: u16 = 0x2204;

/// The GA102 RTX 3090 Ti on meow at `03:00.0` (`lspci -vv`: `10de:2203` rev
/// `a1`). Both parts are GA102 and both are driven the same way, so identify
/// accepts either rather than pinning the plan to one card.
pub const GA102_3090TI_DEVICE: u16 = 0x2203;

/// Revision byte meow reports for both GA102 parts
/// (`/sys/bus/pci/devices/0000:01:00.0/revision` = `0xa1`).
#[cfg(test)]
pub const GA102_REV_A1: u8 = 0xa1;

/// PCI base class / sub-class of both GA102 parts: `0300` VGA compatible
/// controller (`/sys/bus/pci/devices/0000:01:00.0/class` = `0x030000`).
pub const CLASS_DISPLAY: u8 = 0x03;
pub const CLASS_VGA: u8 = 0x00;

/// BAR indices, from the measured `resource` file: `resource0` = BAR0,
/// `resource1` = BAR1, `resource3` = BAR3, `resource5` = BAR5 I/O.
pub const REG_BAR: usize = 0;
pub const FB_BAR: usize = 1;
pub const SECOND_MMIO_BAR: usize = 3;

/// Measured BAR0 size on meow: 16 MiB MMIO register window, mapped UC.
/// `0xde000000..0xdeffffff`, flags `0x40200` (32-bit, non-prefetchable).
pub const REG_WINDOW_BYTES: u64 = 16 * (1 << 20);

/// Measured BAR1 size on meow: 32 GiB framebuffer.
/// `0xf000000000..0xf7ffffffff`, flags `0x14220c` (64-bit, prefetchable).
pub const FB_WINDOW_BYTES: u64 = 32 * (1 << 30);

/// Measured BAR3 size on meow: 32 MiB.
/// `0xf800000000..0xf801ffffff`, flags `0x14220c` (64-bit, prefetchable).
/// Its role is **unverified**: `kernel-open/nvidia/nv-pci.c:546` and `:582-590`
/// only name BAR3 as a ReBAR co-move alongside BAR1, never mapping it for
/// register access, so GPU-9 treats BAR0 as the only register window.
pub const SECOND_MMIO_WINDOW_BYTES: u64 = 32 * (1 << 20);

/// The kernel's MMIO VA bumper: `MMIO_VA_LIMIT` is a 1 GiB window
/// (`kernel/src/hardware/pci.rs:330`). BAR1 is 32 GiB, so a full map would
/// exhaust `alloc_mmio_va`; the driver must map the WPR2 sub-range only. This
/// constant is the guard the plan's §9 risk row asks for.
pub const MMIO_VA_LIMIT_BYTES: u64 = 1 << 30;

/// What a PCI function is, relative to what GPU-9 wants.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NvidiaKind {
    /// A GA102 this driver drives (the 3090 or the 3090 Ti).
    Ga102,
    /// Some other NVIDIA device: must never be touched by the GPU-9 path.
    OtherNvidia,
    /// Not an NVIDIA device at all.
    NotNvidia,
}

/// Classify a PCI function by vendor/device id. The GPU-9 path only ever
/// proceeds for [`NvidiaKind::Ga102`]; everything else is refused before any
/// config or BAR access.
pub const fn classify(vendor: u16, device: u16) -> NvidiaKind {
    if vendor != NVIDIA_VENDOR {
        NvidiaKind::NotNvidia
    } else if device == GA102_3090_DEVICE || device == GA102_3090TI_DEVICE {
        NvidiaKind::Ga102
    } else {
        NvidiaKind::OtherNvidia
    }
}

/// Why a function that claims to be a GA102 was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdentifyError {
    /// Not an NVIDIA device, or an NVIDIA device that is not a GA102.
    NotGa102,
    /// Not a display-class function (`0300`).
    NotDisplayClass,
    /// BAR0 is not the measured 16 MiB MMIO register window.
    RegBarMismatch,
    /// BAR1 is not the measured 32 GiB framebuffer.
    FbBarMismatch,
    /// BAR3 is not the measured 32 MiB second MMIO window.
    SecondMmioBarMismatch,
}

impl IdentifyError {
    /// A short static reason, so a caller can print without allocating.
    pub const fn reason(self) -> &'static str {
        match self {
            IdentifyError::NotGa102 => "not an NVIDIA GA102",
            IdentifyError::NotDisplayClass => "not a display-class (0300) function",
            IdentifyError::RegBarMismatch => "BAR0 is not the measured 16 MiB register window",
            IdentifyError::FbBarMismatch => "BAR1 is not the measured 32 GiB framebuffer",
            IdentifyError::SecondMmioBarMismatch => "BAR3 is not the measured 32 MiB window",
        }
    }
}

/// A validated BAR layout: the windows GPU-9 is allowed to map, with the sizes
/// the driver was written against.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BarLayout {
    /// BAR0 physical base, mapped UC for the GSP register block.
    pub regs_phys: u64,
    /// Bytes to map for the register window (measured 16 MiB).
    pub regs_bytes: u64,
    /// BAR1 physical base — the framebuffer, where WPR2 lives.
    pub fb_phys: u64,
    /// Total framebuffer bytes (measured 32 GiB). **Not** a map size: see
    /// `BarLayout::fb_map_bytes` and [`fb_map_is_safe`].
    pub fb_bytes: u64,
    /// BAR3 physical base. Present and size-checked, but not mapped: its role
    /// is unverified (`SECOND_MMIO_WINDOW_BYTES`).
    pub second_mmio_phys: u64,
    /// BAR3 size (measured 32 MiB).
    pub second_mmio_bytes: u64,
}

#[cfg(test)]
impl BarLayout {
    /// The bytes of BAR1 the driver may map for one window: the WPR2 region and
    /// the pages the message queues need, never the whole 32 GiB.
    ///
    /// This is the guard the plan's §9 risk row asks for: BAR1 is 32 GiB against
    /// a 1 GiB `MMIO_VA_LIMIT`, so a full map would exhaust `alloc_mmio_va`.
    /// `requested` is clamped to `fb_bytes` and rejected above
    /// [`MMIO_VA_LIMIT_BYTES`] by [`fb_map_is_safe`].
    pub const fn fb_map_bytes(&self, requested: u64) -> u64 {
        if requested > self.fb_bytes {
            self.fb_bytes
        } else {
            requested
        }
    }
}

/// True when a requested BAR1 map fits the kernel's MMIO VA window.
///
/// `MMIO_VA_LIMIT` is 1 GiB (`kernel/src/hardware/pci.rs:330`); BAR1 is 32 GiB,
/// so this is the check that stops a full framebuffer map from exhausting
/// `alloc_mmio_va`. A caller that wants the whole framebuffer must not map it.
pub const fn fb_map_is_safe(requested: u64) -> bool {
    requested != 0 && requested <= MMIO_VA_LIMIT_BYTES
}

/// The PCI facts identify needs from one function, copied out of `PciDevice` so
/// this module stays free of `crate::` types. Same shape as
/// `amd_identify::PciFacts`.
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
    pub bar_is_64: [bool; 6],
    pub bar_prefetch: [bool; 6],
}

/// Validate that a function is a GA102 and that its BARs match the layout
/// measured on meow. Returns the windows to map, or the reason the function was
/// refused. The caller must not touch BARs of a refused function.
///
/// BAR0 is 32-bit non-prefetchable, BAR1 and BAR3 are 64-bit prefetchable, and
/// BAR5 is I/O: those three properties are checked alongside the sizes, because
/// a different BAR shape means this is not the device the driver was written
/// against.
pub fn identify(facts: &PciFacts) -> Result<BarLayout, IdentifyError> {
    match classify(facts.vendor, facts.device) {
        NvidiaKind::Ga102 => {}
        NvidiaKind::OtherNvidia | NvidiaKind::NotNvidia => return Err(IdentifyError::NotGa102),
    }
    if facts.class_base != CLASS_DISPLAY || facts.class_sub != CLASS_VGA {
        return Err(IdentifyError::NotDisplayClass);
    }
    // BAR0: 32-bit, non-prefetchable, exactly 16 MiB.
    if !bar_is(facts, REG_BAR, REG_WINDOW_BYTES)
        || facts.bar_is_64[REG_BAR]
        || facts.bar_prefetch[REG_BAR]
    {
        return Err(IdentifyError::RegBarMismatch);
    }
    // BAR1: 64-bit, prefetchable, exactly 32 GiB.
    if !bar_is(facts, FB_BAR, FB_WINDOW_BYTES)
        || !facts.bar_is_64[FB_BAR]
        || !facts.bar_prefetch[FB_BAR]
    {
        return Err(IdentifyError::FbBarMismatch);
    }
    // BAR3: 64-bit, prefetchable, exactly 32 MiB.
    if !bar_is(facts, SECOND_MMIO_BAR, SECOND_MMIO_WINDOW_BYTES)
        || !facts.bar_is_64[SECOND_MMIO_BAR]
        || !facts.bar_prefetch[SECOND_MMIO_BAR]
    {
        return Err(IdentifyError::SecondMmioBarMismatch);
    }
    Ok(BarLayout {
        regs_phys: facts.bars[REG_BAR],
        regs_bytes: REG_WINDOW_BYTES,
        fb_phys: facts.bars[FB_BAR],
        fb_bytes: FB_WINDOW_BYTES,
        second_mmio_phys: facts.bars[SECOND_MMIO_BAR],
        second_mmio_bytes: SECOND_MMIO_WINDOW_BYTES,
    })
}

/// True when BAR `index` is a memory BAR of exactly `bytes` bytes at a non-zero
/// base. The measured sizes are exact: a different size means this is not the
/// device the driver was written against, so it is refused rather than mapped
/// with a guess.
const fn bar_is(facts: &PciFacts, index: usize, bytes: u64) -> bool {
    facts.bars[index] != 0 && !facts.bar_is_io[index] && facts.bar_sizes[index] == bytes
}

/// Register offsets inside the BAR0 register window, for step 2's golden reads.
///
/// The GSP block is `NV_PGSP = 0x113fff:0x110000`
/// (`src/common/inc/swref/published/ampere/ga102/dev_gsp.h:26`), so every offset
/// below is a BAR0-relative address. The queue **tail** register is deliberately
/// absent: `dev_gsp.h` publishes only `NV_PGSP_QUEUE_HEAD`, while
/// `message_queue_cpu.c` reads both through `gpuGetGspMsgQueueRegisters`. That
/// gap is the plan's §2/§9 unverified row.
pub mod regs {
    /// `NV_PGSP` base, the start of the GSP block (`dev_gsp.h:26`).
    #[cfg(test)]
    pub const PGSP_BASE: u64 = 0x11_0000;
    /// `NV_PGSP` end, inclusive (`dev_gsp.h:26`).
    #[cfg(test)]
    pub const PGSP_END: u64 = 0x11_3fff;
    /// `NV_PGSP_FALCON_MAILBOX0` (`dev_gsp.h:27`). The CPU writes
    /// `FLCN_ERR_BINARY_NOT_STARTED` here before starting a binary, so a
    /// failure is distinguishable from success.
    pub const FALCON_MAILBOX0: u64 = 0x11_0040;
    /// `NV_PGSP_FALCON_MAILBOX1` (`dev_gsp.h:29`).
    pub const FALCON_MAILBOX1: u64 = 0x11_0044;
    /// `NV_PGSP_FALCON_ENGINE` (`dev_gsp.h:31`); bit 0 is `RESET`
    /// (`_TRUE` 1, `_FALSE` 0, `dev_gsp.h:32-35`).
    pub const FALCON_ENGINE: u64 = 0x11_03c0;
    /// `NV_PGSP_FALCON_ENGINE_RESET` — bit 0 of [`FALCON_ENGINE`].
    pub const FALCON_ENGINE_RESET: u32 = 1 << 0;
    /// `NV_PGSP_FBIF_BASE` (`dev_gsp_addendum.h:26`), used to program
    /// `NV_PFALCON_FBIF_TRANSCFG(0)` before a falcon DMA.
    pub const FBIF_BASE: u64 = 0x11_0600;
    /// `NV_PGSP_MAILBOX(i)` = `0x110804 + i*4` (`dev_gsp.h:35`).
    #[cfg(test)]
    pub const MAILBOX_BASE: u64 = 0x11_0804;
    /// `NV_PGSP_MAILBOX__SIZE_1` — the per-index stride (`dev_gsp.h:36`).
    #[cfg(test)]
    pub const MAILBOX_STRIDE: u64 = 4;
    /// `NV_PGSP_QUEUE_HEAD(i)` = `0x110c00 + i*8` (`dev_gsp.h:38`); the
    /// `ADDRESS` field is bits 31:0 (`dev_gsp.h:40`).
    pub const QUEUE_HEAD_BASE: u64 = 0x11_0c00;
    /// `NV_PGSP_QUEUE_HEAD__SIZE_1` — the per-index stride (`dev_gsp.h:39`).
    pub const QUEUE_HEAD_STRIDE: u64 = 8;

    /// `NV_PGSP_MAILBOX(i)`.
    #[cfg(test)]
    pub const fn mailbox(index: u64) -> u64 {
        MAILBOX_BASE + index * MAILBOX_STRIDE
    }

    /// `NV_PGSP_QUEUE_HEAD(i)`.
    pub const fn queue_head(index: u64) -> u64 {
        QUEUE_HEAD_BASE + index * QUEUE_HEAD_STRIDE
    }

    /// True when `offset` is inside the GSP block.
    #[cfg(test)]
    pub const fn in_pgsp(offset: u64) -> bool {
        offset >= PGSP_BASE && offset <= PGSP_END
    }
}
