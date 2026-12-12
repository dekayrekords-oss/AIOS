//! Pure, host-testable `GspFwWprMeta` build and WPR2 layout arithmetic for
//! GPU-9 step 7.
//!
//! The 256-byte metadata block the CPU-RM fills in and DMAs to the end of what
//! will be WPR2, plus the framebuffer layout it describes and the GSP FW heap
//! sizing that feeds it. Encode and decode, with malformed and truncated input
//! reported as errors rather than panics.
//!
//! No `crate::` dependencies and no allocator, so `xtask/src/gpu_tests.rs`
//! compiles this exact file and exercises the same arithmetic the kernel will
//! run. Every constant and field offset below cites the MIT
//! `open-gpu-kernel-modules` tree at pin
//! `a4b95f6a2db0bba10ccaccef79190a3c18dcf14a` (driver `620.73.04`); nothing is
//! derived from a firmware blob, which `LICENCE.nvidia` forbids
//! (`GPU_LICENCES.md` §7.1).

// ── Struct constants ────────────────────────────────────────────────────────

/// `GSP_FW_WPR_META_MAGIC` (`gsp_fw_wpr_meta.h:214`).
pub const WPR_META_MAGIC: u64 = 0xdc3a_ae21_371a_60b3;
/// `GSP_FW_WPR_META_REVISION` (`gsp_fw_wpr_meta.h:213`).
pub const WPR_META_REVISION: u64 = 1;
/// `GSP_FW_WPR_META_VERIFIED` (`gsp_fw_wpr_meta.h:212`): the booter writes this
/// into `verified` to say "OK to boot".
pub const WPR_META_VERIFIED: u64 = 0xa0a0_a0a0_a0a0_a0a0;
/// "Structure is exactly 256 bytes. Any new fields require increasing the
/// structure size and bumping revision." (`gsp_fw_wpr_meta.h:207-208`).
pub const WPR_META_BYTES: usize = 256;

// ── Field offsets ───────────────────────────────────────────────────────────
//
// `struct GspFwWprMeta` (`gsp_fw_wpr_meta.h:60-210`). Every field is a `NvU64`
// except the two trailing unions and the three small members at the end, so the
// offsets below are exact and the whole struct is naturally packed.

/// `magic` — "BL to use for verification (i.e. Booter locked it in WPR2)".
pub const OFF_MAGIC: usize = 0;
/// `revision` — the Booter-BL-Sequencer handoff interface revision.
pub const OFF_REVISION: usize = 8;
/// `sysmemAddrOfRadix3Elf` — the GSP-RM ELF in SYSMEM.
pub const OFF_SYSMEM_ADDR_OF_RADIX3_ELF: usize = 16;
/// `sizeOfRadix3Elf`.
pub const OFF_SIZE_OF_RADIX3_ELF: usize = 24;
/// `sysmemAddrOfBootloader` — the boot binary in SYSMEM.
pub const OFF_SYSMEM_ADDR_OF_BOOTLOADER: usize = 32;
/// `sizeOfBootloader`.
pub const OFF_SIZE_OF_BOOTLOADER: usize = 40;
/// `bootloaderCodeOffset` — inside the bootloader image.
pub const OFF_BOOTLOADER_CODE_OFFSET: usize = 48;
/// `bootloaderDataOffset`.
pub const OFF_BOOTLOADER_DATA_OFFSET: usize = 56;
/// `bootloaderManifestOffset`.
pub const OFF_BOOTLOADER_MANIFEST_OFFSET: usize = 64;
/// The signature/free-list union: `sysmemAddrOfSignature` + `sizeOfSignature`
/// at initial boot, `gspFwHeapFreeListWprOffset` + `unused0` + `unused1` on
/// suspend/resume. 16 bytes either way.
pub const OFF_SIGNATURE_UNION: usize = 72;
/// `sysmemAddrOfSignature` (initial boot).
pub const OFF_SYSMEM_ADDR_OF_SIGNATURE: usize = 72;
/// `sizeOfSignature` (initial boot).
pub const OFF_SIZE_OF_SIGNATURE: usize = 80;
/// `gspFwHeapFreeListWprOffset` (suspend/resume), a `NvU32` in the same bytes.
pub const OFF_GSP_FW_HEAP_FREE_LIST_WPR_OFFSET: usize = 72;
/// `gspFwRsvdStart`.
pub const OFF_GSP_FW_RSVD_START: usize = 88;
/// `nonWprHeapOffset`.
pub const OFF_NON_WPR_HEAP_OFFSET: usize = 96;
/// `nonWprHeapSize`.
pub const OFF_NON_WPR_HEAP_SIZE: usize = 104;
/// `gspFwWprStart` — 128K aligned, the base of WPR2.
pub const OFF_GSP_FW_WPR_START: usize = 112;
/// `gspFwHeapOffset` — "GSP-RM to use to setup heap".
pub const OFF_GSP_FW_HEAP_OFFSET: usize = 120;
/// `gspFwHeapSize`.
pub const OFF_GSP_FW_HEAP_SIZE: usize = 128;
/// `gspFwOffset` — "BL to use to find ELF for jump".
pub const OFF_GSP_FW_OFFSET: usize = 136;
/// `bootBinOffset`.
pub const OFF_BOOT_BIN_OFFSET: usize = 144;
/// `frtsOffset`.
pub const OFF_FRTS_OFFSET: usize = 152;
/// `frtsSize` — "frtsSize is 0 on GA100" (`gsp_fw_wpr_meta.h:45-46`).
pub const OFF_FRTS_SIZE: usize = 160;
/// `gspFwWprEnd` — 128K aligned.
pub const OFF_GSP_FW_WPR_END: usize = 168;
/// `fbSize` — the end of the framebuffer, 1M aligned.
pub const OFF_FB_SIZE: usize = 176;
/// `vgaWorkspaceOffset`.
pub const OFF_VGA_WORKSPACE_OFFSET: usize = 184;
/// `vgaWorkspaceSize`.
pub const OFF_VGA_WORKSPACE_SIZE: usize = 192;
/// `bootCount` — "Used to determine whether to load the firmware image".
pub const OFF_BOOT_COUNT: usize = 200;
/// The partition/CrashCat union, 32 bytes
/// ("organized the way it is to start at an 8-byte boundary and achieve natural
/// packing of the internal struct fields", `gsp_fw_wpr_meta.h:141-143`).
pub const OFF_PARTITION_UNION: usize = 208;
/// `partitionRpcAddr` — shared partition RPC memory physical address.
pub const OFF_PARTITION_RPC_ADDR: usize = 208;
/// `partitionRpcRequestOffset`, a `NvU16` relative to `partitionRpcAddr`.
pub const OFF_PARTITION_RPC_REQUEST_OFFSET: usize = 216;
/// `partitionRpcReplyOffset`, a `NvU16`.
pub const OFF_PARTITION_RPC_REPLY_OFFSET: usize = 218;
/// `elfCodeOffset`, a `NvU32`.
pub const OFF_ELF_CODE_OFFSET: usize = 220;
/// `elfDataOffset`, a `NvU32`.
pub const OFF_ELF_DATA_OFFSET: usize = 224;
/// `elfCodeSize`, a `NvU32`.
pub const OFF_ELF_CODE_SIZE: usize = 228;
/// `elfDataSize`, a `NvU32`.
pub const OFF_ELF_DATA_SIZE: usize = 232;
/// `lsUcodeVersion`, a `NvU32` — "Used during GSP-RM resume to check for
/// revocation".
pub const OFF_LS_UCODE_VERSION: usize = 236;
/// `sysmemAddrOfCrashReportQueue`, a `NvU64` in the CrashCat arm of the union.
pub const OFF_SYSMEM_ADDR_OF_CRASH_REPORT_QUEUE: usize = 224;
/// `sizeOfCrashReportQueue`, a `NvU32`.
pub const OFF_SIZE_OF_CRASH_REPORT_QUEUE: usize = 232;
/// `gspFwHeapVfPartitionCount`, a `NvU8`.
pub const OFF_GSP_FW_HEAP_VF_PARTITION_COUNT: usize = 240;
/// `flags`, a `NvU8` — the `GSP_FW_FLAGS` bitmask.
pub const OFF_FLAGS: usize = 241;
/// `pagingConfig`, a `NvU16` — the `NV_REG_STR_RM_GSP_PAGING_CONFIG` bitmask.
pub const OFF_PAGING_CONFIG: usize = 242;
/// `pmuReservedSize`, a `NvU32` — "Starts at gspFwWprEnd+frtsSize b/c FRTS is
/// positioned to end where this allocation starts".
pub const OFF_PMU_RESERVED_SIZE: usize = 244;
/// `verified`, a `NvU64` — 0 unverified, `WPR_META_VERIFIED` verified.
pub const OFF_VERIFIED: usize = 248;
/// One past the last field: the struct is exactly [`WPR_META_BYTES`].
pub const OFF_END: usize = 256;

// ── Flags ───────────────────────────────────────────────────────────────────

/// `GSP_FW_FLAGS` — the header's bit-field spec is `8:0`
/// (`gsp_fw_wpr_meta.h:216`), nine bits, but the struct member it describes is
/// `NvU8 flags` (`:191`), so only the low eight are reachable. Every flag the
/// header defines is in bits 0-3, so nothing is lost; AIOS masks to the eight
/// bits the field actually has rather than the nine the DRF range names.
pub const GSP_FW_FLAGS: u8 = 0xff;
/// `GSP_FW_FLAGS_CLOCK_BOOST` = `NVBIT(0)` (`gsp_fw_wpr_meta.h:217`).
pub const GSP_FW_FLAGS_CLOCK_BOOST: u8 = 1 << 0;
/// `GSP_FW_FLAGS_PPCIE_ENABLED` = `NVBIT(2)` (`gsp_fw_wpr_meta.h:218`).
pub const GSP_FW_FLAGS_PPCIE_ENABLED: u8 = 1 << 2;
/// `GSP_FW_FLAGS_MULTI_GPU_NVLE_ENABLED` = `NVBIT(3)` (`gsp_fw_wpr_meta.h:219`).
pub const GSP_FW_FLAGS_MULTI_GPU_NVLE_ENABLED: u8 = 1 << 3;

// ── Alignment rules ─────────────────────────────────────────────────────────
//
// From the layout diagram in the struct comment (`gsp_fw_wpr_meta.h:38-59`):
// `fbSize (end of FB, 1M aligned)`, `gspFwWprEnd (128K aligned) + frtsSize`,
// `gspFwWprStart (128K aligned)`, `vbiosReservedOffset (64K? aligned)`.

/// `gspFwWprStart` and `gspFwWprEnd` are 128K aligned.
pub const WPR_ALIGN: u64 = 128 * 1024;
/// `fbSize` is 1M aligned.
pub const FB_ALIGN: u64 = 1024 * 1024;
/// The VGA workspace is "64K? aligned" — the `?` is in the header, so AIOS uses
/// 64K but treats it as the header's own uncertainty.
pub const VGA_WORKSPACE_ALIGN: u64 = 64 * 1024;
/// "Firmware scrubs the last 256mb of FB, no memory outside of this region may
/// be used until the FW RM has scrubbed the remainder of memory."
/// (`gsp_fw_wpr_meta.h:35-37`). A hard ordering constraint, not a size.
pub const SCRUB_REGION_BYTES: u64 = 256 * 1024 * 1024;

// ── GSP FW heap sizing ──────────────────────────────────────────────────────
//
// `src/nvidia/inc/kernel/gpu/gsp/gsp_fw_heap.h` and the baremetal branch of
// `kgspGetFwHeapSize_IMPL` (`kernel_gsp.c:8620-8665`).

/// `GSP_FW_HEAP_PARAM_OS_SIZE_LIBOS3_BAREMETAL` = 7 MiB (`gsp_fw_heap.h:33`).
pub const HEAP_OS_SIZE_LIBOS3_BAREMETAL: u64 = 7 << 20;
/// `GSP_FW_HEAP_PARAM_OS_SIZE_LIBOS3_VGPU` = 36 MiB (`gsp_fw_heap.h:34`).
pub const HEAP_OS_SIZE_LIBOS3_VGPU: u64 = 36 << 20;
/// `GSP_FW_HEAP_PARAM_BASE_RM_SIZE_TU10X` = 8 MiB, "Turing thru Ada"
/// (`gsp_fw_heap.h:41`) — the one GA102 uses.
pub const HEAP_BASE_RM_SIZE_TU10X: u64 = 8 << 20;
/// `GSP_FW_HEAP_PARAM_BASE_RM_SIZE_GH100` = 18 MiB, "Hopper+"
/// (`gsp_fw_heap.h:42`).
pub const HEAP_BASE_RM_SIZE_GH100: u64 = 18 << 20;
/// `GSP_FW_HEAP_PARAM_BASE_RM_SIZE_GR10X` = 32 MiB (`gsp_fw_heap.h:43`).
pub const HEAP_BASE_RM_SIZE_GR10X: u64 = 32 << 20;
/// `GSP_FW_HEAP_PARAM_SIZE_PER_GB` = 96 KiB, "All architectures"
/// (`gsp_fw_heap.h:51`).
pub const HEAP_SIZE_PER_GB: u64 = 96 << 10;
/// `GSP_FW_HEAP_PARAM_MAX_SUPPORTED_CHANNELS` = 2048 (`gsp_fw_heap.h:71`).
pub const HEAP_MAX_SUPPORTED_CHANNELS: u64 = 2048;
/// `GSP_FW_HEAP_PARAM_CLIENT_ALLOC_SIZE` = `(48 << 10) * 2048` = 96 MiB
/// (`gsp_fw_heap.h:72`).
pub const HEAP_CLIENT_ALLOC_SIZE: u64 = (48 << 10) * HEAP_MAX_SUPPORTED_CHANNELS;
/// `GSP_FW_HEAP_PARAM_UCODE_RECLAIM_GA10X` = 55 MiB (`gsp_fw_heap.h:75`).
pub const HEAP_UCODE_RECLAIM_GA10X: u64 = 55 << 20;
/// `GSP_FW_HEAP_PARAM_UCODE_RECLAIM_TU10X` = 7 MiB (`gsp_fw_heap.h:74`).
pub const HEAP_UCODE_RECLAIM_TU10X: u64 = 7 << 20;
/// `GSP_FW_HEAP_SIZE_OVERRIDE_LIBOS3_BAREMETAL_MIN_MB` = 37
/// (`gsp_fw_heap.h:130`).
pub const HEAP_MIN_MB_BAREMETAL: u64 = 37;
/// `GSP_FW_HEAP_SIZE_OVERRIDE_LIBOS3_BAREMETAL_MAX_MB` = 265
/// (`gsp_fw_heap.h:131`).
pub const HEAP_MAX_MB_BAREMETAL: u64 = 265;
/// The heap-size rounding both `NV_ALIGN_UP` terms use: `1 << 20`
/// (`kernel_gsp.c:8646`, `:8649`).
pub const HEAP_TERM_ALIGN: u64 = 1 << 20;
/// The framebuffer-size rounding `memSizeGB` uses: `NV_ALIGN_UP64(fbSize, 1 << 30)`
/// (`kernel_gsp.c:8642`).
pub const FB_GB_ALIGN: u64 = 1 << 30;

// ── Errors ──────────────────────────────────────────────────────────────────

/// Why a WPR metadata block or layout could not be built or parsed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WprError {
    /// A buffer was shorter than the fixed structure it has to hold.
    Truncated,
    /// `magic` was not `GSP_FW_WPR_META_MAGIC`.
    BadMagic,
    /// `revision` was not `GSP_FW_WPR_META_REVISION`.
    BadRevision,
    /// A required size or offset was zero.
    ZeroSize,
    /// An arithmetic overflowed `u64`.
    Overflow,
    /// An address or offset was not aligned to the rule the layout diagram gives.
    Misaligned,
    /// A region ran past the end of the framebuffer.
    PastFbEnd,
    /// The layout was not monotonic: a later region started before an earlier one
    /// ended.
    NotMonotonic,
    /// The GSP FW heap size was outside the clamped bounds.
    HeapOutOfRange,
    /// `verified` was neither 0 nor `GSP_FW_WPR_META_VERIFIED`.
    BadVerified,
    /// The framebuffer is smaller than the scrub region the firmware needs.
    FbTooSmall,
}

impl WprError {
    /// A short static reason, so a caller can print without allocating.
    pub const fn reason(self) -> &'static str {
        match self {
            WprError::Truncated => "buffer shorter than the 256-byte metadata block",
            WprError::BadMagic => "magic is not GSP_FW_WPR_META_MAGIC",
            WprError::BadRevision => "revision is not GSP_FW_WPR_META_REVISION",
            WprError::ZeroSize => "a required size or offset is zero",
            WprError::Overflow => "layout arithmetic overflowed u64",
            WprError::Misaligned => "offset not aligned to the layout diagram's rule",
            WprError::PastFbEnd => "region runs past the end of the framebuffer",
            WprError::NotMonotonic => "a later region starts before an earlier one ends",
            WprError::HeapOutOfRange => "GSP FW heap outside the clamped bounds",
            WprError::BadVerified => "verified is neither 0 nor GSP_FW_WPR_META_VERIFIED",
            WprError::FbTooSmall => "framebuffer smaller than the 256 MiB scrub region",
        }
    }
}

// ── Little-endian helpers ───────────────────────────────────────────────────

/// Read a little-endian `u64` at `offset`, or `Truncated` if the buffer is short.
pub fn read_u64(buf: &[u8], offset: usize) -> Result<u64, WprError> {
    let end = offset.checked_add(8).ok_or(WprError::Truncated)?;
    let bytes = buf.get(offset..end).ok_or(WprError::Truncated)?;
    let mut word = [0u8; 8];
    word.copy_from_slice(bytes);
    Ok(u64::from_le_bytes(word))
}

/// Write a little-endian `u64` at `offset`, or `Truncated` if the buffer is short.
pub fn write_u64(buf: &mut [u8], offset: usize, value: u64) -> Result<(), WprError> {
    let end = offset.checked_add(8).ok_or(WprError::Truncated)?;
    let slot = buf.get_mut(offset..end).ok_or(WprError::Truncated)?;
    slot.copy_from_slice(&value.to_le_bytes());
    Ok(())
}

/// Read a little-endian `u32` at `offset`, or `Truncated` if the buffer is short.
pub fn read_u32(buf: &[u8], offset: usize) -> Result<u32, WprError> {
    let end = offset.checked_add(4).ok_or(WprError::Truncated)?;
    let bytes = buf.get(offset..end).ok_or(WprError::Truncated)?;
    Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

/// Write a little-endian `u32` at `offset`, or `Truncated` if the buffer is short.
pub fn write_u32(buf: &mut [u8], offset: usize, value: u32) -> Result<(), WprError> {
    let end = offset.checked_add(4).ok_or(WprError::Truncated)?;
    let slot = buf.get_mut(offset..end).ok_or(WprError::Truncated)?;
    slot.copy_from_slice(&value.to_le_bytes());
    Ok(())
}

/// Read a little-endian `u16` at `offset`, or `Truncated` if the buffer is short.
pub fn read_u16(buf: &[u8], offset: usize) -> Result<u16, WprError> {
    let end = offset.checked_add(2).ok_or(WprError::Truncated)?;
    let bytes = buf.get(offset..end).ok_or(WprError::Truncated)?;
    Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
}

/// Write a little-endian `u16` at `offset`, or `Truncated` if the buffer is short.
pub fn write_u16(buf: &mut [u8], offset: usize, value: u16) -> Result<(), WprError> {
    let end = offset.checked_add(2).ok_or(WprError::Truncated)?;
    let slot = buf.get_mut(offset..end).ok_or(WprError::Truncated)?;
    slot.copy_from_slice(&value.to_le_bytes());
    Ok(())
}

/// Read one byte at `offset`, or `Truncated` if the buffer is short.
pub fn read_u8(buf: &[u8], offset: usize) -> Result<u8, WprError> {
    buf.get(offset).copied().ok_or(WprError::Truncated)
}

/// Write one byte at `offset`, or `Truncated` if the buffer is short.
pub fn write_u8(buf: &mut [u8], offset: usize, value: u8) -> Result<(), WprError> {
    let slot = buf.get_mut(offset).ok_or(WprError::Truncated)?;
    *slot = value;
    Ok(())
}

/// Round `value` up to `align`, or `Overflow` if that does not fit in `u64`.
pub const fn align_up(value: u64, align: u64) -> Result<u64, WprError> {
    if align == 0 {
        return Err(WprError::Misaligned);
    }
    match value.checked_add(align - 1) {
        Some(v) => Ok(v / align * align),
        None => Err(WprError::Overflow),
    }
}

/// True when `value` is a multiple of `align`.
pub const fn is_aligned(value: u64, align: u64) -> bool {
    align != 0 && value % align == 0
}

// ── Heap sizing ─────────────────────────────────────────────────────────────

/// The chip-family parameters the baremetal heap formula reads.
///
/// GA102 is `TU10X`-shaped for the base RM size and `GA10X` for the ucode
/// reclaim; both are named in `gsp_fw_heap.h` comments, so they are enum
/// variants rather than one hardcoded pair.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeapArch {
    /// Turing through Ada (includes GA102): base 8 MiB, reclaim 7 MiB.
    Tu10x,
    /// Hopper+: base 18 MiB, reclaim 7 MiB.
    Gh100,
    /// GR10X+: base 32 MiB, reclaim 7 MiB.
    Gr10x,
    /// GA10X ucode reclaim on a TU10X-shaped base (GA102).
    Ga10xReclaim,
}

impl HeapArch {
    /// `pKernelGsp->fwHeapParamBaseSize`.
    pub const fn base_size(self) -> u64 {
        match self {
            HeapArch::Tu10x | HeapArch::Ga10xReclaim => HEAP_BASE_RM_SIZE_TU10X,
            HeapArch::Gh100 => HEAP_BASE_RM_SIZE_GH100,
            HeapArch::Gr10x => HEAP_BASE_RM_SIZE_GR10X,
        }
    }

    /// `pKernelGsp->fwHeapParamUcodeReclaim`.
    pub const fn ucode_reclaim(self) -> u64 {
        match self {
            HeapArch::Tu10x | HeapArch::Gh100 | HeapArch::Gr10x => HEAP_UCODE_RECLAIM_TU10X,
            HeapArch::Ga10xReclaim => HEAP_UCODE_RECLAIM_GA10X,
        }
    }
}

/// `memSizeGB`: `NV_ALIGN_UP64(fbSize, 1 << 30) >> 30` (`kernel_gsp.c:8642`).
pub const fn mem_size_gb(fb_size: u64) -> u64 {
    (fb_size + FB_GB_ALIGN - 1) / FB_GB_ALIGN
}

/// The baremetal GSP FW heap size in bytes.
///
/// `kgspGetFwHeapSize_IMPL` (`kernel_gsp.c:8645-8660`):
/// ```text
/// heapSize = osCarveoutSize + fwHeapParamBaseSize
///          + NV_ALIGN_UP(GSP_FW_HEAP_PARAM_SIZE_PER_GB * memSizeGB, 1 << 20)
///          + NV_ALIGN_UP(GSP_FW_HEAP_PARAM_CLIENT_ALLOC_SIZE, 1 << 20)
///          + fwHeapParamUcodeReclaim
/// heapSize = NV_MAX(heapSize, minGspFwHeapSizeMB << 20)
/// heapSize = NV_MIN(heapSize, maxGspFwHeapSizeMB << 20)
/// ```
/// `osCarveoutSize` is `kgspGetFwHeapParamOsCarveoutSize_HAL`, which for a
/// baremetal libos3 part is `GSP_FW_HEAP_PARAM_OS_SIZE_LIBOS3_BAREMETAL`
/// (`gsp_fw_heap.h:33`). The min/max are the non-Bullseye values
/// (`gsp_fw_heap.h:130-131`).
pub fn baremetal_heap_size(fb_size: u64, arch: HeapArch) -> Result<u64, WprError> {
    if fb_size == 0 {
        return Err(WprError::ZeroSize);
    }
    let gb = mem_size_gb(fb_size);
    let per_gb = HEAP_SIZE_PER_GB.checked_mul(gb).ok_or(WprError::Overflow)?;
    let per_gb = align_up(per_gb, HEAP_TERM_ALIGN)?;
    let client = align_up(HEAP_CLIENT_ALLOC_SIZE, HEAP_TERM_ALIGN)?;
    let mut heap = HEAP_OS_SIZE_LIBOS3_BAREMETAL;
    heap = heap
        .checked_add(arch.base_size())
        .ok_or(WprError::Overflow)?;
    heap = heap.checked_add(per_gb).ok_or(WprError::Overflow)?;
    heap = heap.checked_add(client).ok_or(WprError::Overflow)?;
    heap = heap
        .checked_add(arch.ucode_reclaim())
        .ok_or(WprError::Overflow)?;
    let min = HEAP_MIN_MB_BAREMETAL << 20;
    let max = HEAP_MAX_MB_BAREMETAL << 20;
    if heap < min {
        heap = min;
    }
    if heap > max {
        heap = max;
    }
    if heap < min || heap > max {
        return Err(WprError::HeapOutOfRange);
    }
    Ok(heap)
}

// ── WPR2 layout ─────────────────────────────────────────────────────────────

/// The framebuffer layout `GspFwWprMeta` describes.
///
/// Field order and alignment follow the diagram in the struct comment
/// (`gsp_fw_wpr_meta.h:38-59`), read from the top of the framebuffer down:
/// VGA workspace, PMU reservation, FRTS, boot bin, GSP FW ELF, GSP FW (WPR)
/// heap, the metadata block itself, then the non-WPR heap.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WprLayout {
    /// `nonWprHeapOffset` — the start of the non-WPR heap, `gspFwRsvdStart`.
    pub non_wpr_heap_offset: u64,
    /// `nonWprHeapSize`.
    pub non_wpr_heap_size: u64,
    /// `gspFwWprStart` — 128K aligned, the base of WPR2.
    pub gsp_fw_wpr_start: u64,
    /// `gspFwHeapOffset`.
    pub gsp_fw_heap_offset: u64,
    /// `gspFwHeapSize`.
    pub gsp_fw_heap_size: u64,
    /// `gspFwOffset` — where the booter jumps into the ELF.
    pub gsp_fw_offset: u64,
    /// `bootBinOffset`.
    pub boot_bin_offset: u64,
    /// `frtsOffset`.
    pub frts_offset: u64,
    /// `frtsSize` — 0 on GA100, so a zero here is legal.
    pub frts_size: u64,
    /// `gspFwWprEnd` — 128K aligned, the end of WPR2.
    pub gsp_fw_wpr_end: u64,
    /// `pmuReservedSize` — starts at `gspFwWprEnd + frtsSize`.
    pub pmu_reserved_size: u64,
    /// `vgaWorkspaceOffset`.
    pub vga_workspace_offset: u64,
    /// `vgaWorkspaceSize`.
    pub vga_workspace_size: u64,
    /// `fbSize` — the end of the framebuffer, 1M aligned.
    pub fb_size: u64,
}

/// The sizes the caller supplies; everything else is derived.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WprInputs {
    /// Total framebuffer size in bytes.
    pub fb_size: u64,
    /// `sizeOfRadix3Elf` — the GSP FW ELF, placed at `gspFwOffset`.
    pub gsp_fw_elf_bytes: u64,
    /// `sizeOfBootloader` — the boot binary, placed at `bootBinOffset`.
    pub boot_bin_bytes: u64,
    /// `gspFwHeapSize`, normally from [`baremetal_heap_size`].
    pub gsp_fw_heap_bytes: u64,
    /// `nonWprHeapSize` — the GSP FW non-WPR heap.
    pub non_wpr_heap_bytes: u64,
    /// `frtsSize` — 0 on GA100.
    pub frts_bytes: u64,
    /// `pmuReservedSize`.
    pub pmu_reserved_bytes: u64,
    /// `vgaWorkspaceSize`.
    pub vga_workspace_bytes: u64,
}

/// Build the WPR2 layout from the caller's sizes.
///
/// Walks the diagram from the bottom up: the non-WPR heap sits at
/// `gspFwRsvdStart`, then `gspFwWprStart` (128K aligned), the metadata block,
/// the WPR heap, the GSP FW ELF, the boot bin, FRTS, then `gspFwWprEnd`
/// (128K aligned). The PMU reservation starts at `gspFwWprEnd + frtsSize`
/// because "FRTS is positioned to end where this allocation starts"
/// (`gsp_fw_wpr_meta.h:198-201`). The VGA workspace takes the top.
///
/// Refuses (rather than silently producing a broken layout) a framebuffer
/// smaller than the firmware's 256 MiB scrub region, a zero size, an overflow,
/// or a region that would run past `fbSize`.
pub fn build_layout(inputs: &WprInputs) -> Result<WprLayout, WprError> {
    if inputs.fb_size == 0 {
        return Err(WprError::ZeroSize);
    }
    if inputs.gsp_fw_elf_bytes == 0
        || inputs.boot_bin_bytes == 0
        || inputs.gsp_fw_heap_bytes == 0
        || inputs.non_wpr_heap_bytes == 0
    {
        return Err(WprError::ZeroSize);
    }
    if !is_aligned(inputs.fb_size, FB_ALIGN) {
        return Err(WprError::Misaligned);
    }
    if inputs.fb_size < SCRUB_REGION_BYTES {
        return Err(WprError::FbTooSmall);
    }

    // Non-WPR heap first, then WPR2 starts on a 128K boundary above it.
    let non_wpr_heap_offset = 0u64;
    let gsp_fw_rsvd_start = non_wpr_heap_offset;
    let wpr_start_raw = gsp_fw_rsvd_start
        .checked_add(inputs.non_wpr_heap_bytes)
        .ok_or(WprError::Overflow)?;
    let gsp_fw_wpr_start = align_up(wpr_start_raw, WPR_ALIGN)?;

    // The metadata block is placed by the booter at the start of WPR2, then the
    // WPR heap, the ELF, the boot bin and FRTS follow it.
    let gsp_fw_heap_offset = gsp_fw_wpr_start
        .checked_add(WPR_META_BYTES as u64)
        .ok_or(WprError::Overflow)?;
    let gsp_fw_offset = gsp_fw_heap_offset
        .checked_add(inputs.gsp_fw_heap_bytes)
        .ok_or(WprError::Overflow)?;
    let boot_bin_offset = gsp_fw_offset
        .checked_add(inputs.gsp_fw_elf_bytes)
        .ok_or(WprError::Overflow)?;
    let frts_offset = boot_bin_offset
        .checked_add(inputs.boot_bin_bytes)
        .ok_or(WprError::Overflow)?;
    let wpr_end_raw = frts_offset
        .checked_add(inputs.frts_bytes)
        .ok_or(WprError::Overflow)?;
    let gsp_fw_wpr_end = align_up(wpr_end_raw, WPR_ALIGN)?;

    // PMU reservation starts where FRTS ends; the VGA workspace takes the top.
    let pmu_start = gsp_fw_wpr_end;
    let vga_workspace_size = align_up(inputs.vga_workspace_bytes, VGA_WORKSPACE_ALIGN)?;
    let vga_workspace_offset = inputs
        .fb_size
        .checked_sub(vga_workspace_size)
        .ok_or(WprError::Overflow)?;
    let pmu_end = pmu_start
        .checked_add(inputs.pmu_reserved_bytes)
        .ok_or(WprError::Overflow)?;
    if pmu_end > vga_workspace_offset {
        return Err(WprError::PastFbEnd);
    }
    if gsp_fw_wpr_end > inputs.fb_size {
        return Err(WprError::PastFbEnd);
    }

    let layout = WprLayout {
        non_wpr_heap_offset,
        non_wpr_heap_size: inputs.non_wpr_heap_bytes,
        gsp_fw_wpr_start,
        gsp_fw_heap_offset,
        gsp_fw_heap_size: inputs.gsp_fw_heap_bytes,
        gsp_fw_offset,
        boot_bin_offset,
        frts_offset,
        frts_size: inputs.frts_bytes,
        gsp_fw_wpr_end,
        pmu_reserved_size: inputs.pmu_reserved_bytes,
        vga_workspace_offset,
        vga_workspace_size,
        fb_size: inputs.fb_size,
    };
    check_layout(&layout)?;
    Ok(layout)
}

/// Validate a layout against the diagram's ordering and alignment rules.
///
/// Returns the first violation as an error rather than panicking, so a caller
/// can report a bad block instead of taking the kernel down.
pub fn check_layout(layout: &WprLayout) -> Result<(), WprError> {
    if layout.fb_size == 0 {
        return Err(WprError::ZeroSize);
    }
    // A zero heap or ELF size on the wire is a malformed block, not a legal
    // layout: the booter would have nothing to verify or jump into.
    if layout.non_wpr_heap_size == 0 || layout.gsp_fw_heap_size == 0 {
        return Err(WprError::ZeroSize);
    }
    if !is_aligned(layout.fb_size, FB_ALIGN) {
        return Err(WprError::Misaligned);
    }
    if !is_aligned(layout.gsp_fw_wpr_start, WPR_ALIGN) {
        return Err(WprError::Misaligned);
    }
    if !is_aligned(layout.gsp_fw_wpr_end, WPR_ALIGN) {
        return Err(WprError::Misaligned);
    }
    if !is_aligned(layout.vga_workspace_offset, VGA_WORKSPACE_ALIGN) {
        return Err(WprError::Misaligned);
    }
    // WPR2 has to fit before the ordering walk: a WPR2 that runs past the
    // framebuffer is the more fundamental error, and reporting it first keeps a
    // broken block from surfacing as a confusing ordering violation.
    if layout.gsp_fw_wpr_end > layout.fb_size {
        return Err(WprError::PastFbEnd);
    }
    if layout
        .vga_workspace_offset
        .checked_add(layout.vga_workspace_size)
        .ok_or(WprError::Overflow)?
        > layout.fb_size
    {
        return Err(WprError::PastFbEnd);
    }
    // Every region must start at or after the end of the one below it.
    let mut cursor = layout.non_wpr_heap_offset;
    let mut advance = |end: u64| -> Result<(), WprError> {
        if end < cursor {
            return Err(WprError::NotMonotonic);
        }
        cursor = end;
        Ok(())
    };
    advance(
        layout
            .non_wpr_heap_offset
            .checked_add(layout.non_wpr_heap_size)
            .ok_or(WprError::Overflow)?,
    )?;
    advance(layout.gsp_fw_wpr_start)?;
    advance(layout.gsp_fw_heap_offset)?;
    advance(
        layout
            .gsp_fw_heap_offset
            .checked_add(layout.gsp_fw_heap_size)
            .ok_or(WprError::Overflow)?,
    )?;
    advance(layout.gsp_fw_offset)?;
    advance(
        layout
            .gsp_fw_offset
            .checked_add(layout.gsp_fw_elf_bytes_placeholder())
            .ok_or(WprError::Overflow)?,
    )?;
    advance(layout.boot_bin_offset)?;
    advance(layout.frts_offset)?;
    advance(
        layout
            .frts_offset
            .checked_add(layout.frts_size)
            .ok_or(WprError::Overflow)?,
    )?;
    advance(layout.gsp_fw_wpr_end)?;
    advance(layout.vga_workspace_offset)?;
    Ok(())
}

impl WprLayout {
    /// The GSP FW ELF size is not stored in the layout (it lives in the metadata
    /// block as `sizeOfRadix3Elf`), so the ordering check derives it from the
    /// gap between `gspFwOffset` and `bootBinOffset`.
    const fn gsp_fw_elf_bytes_placeholder(&self) -> u64 {
        self.boot_bin_offset.saturating_sub(self.gsp_fw_offset)
    }

    /// Bytes WPR2 occupies: `gspFwWprEnd - gspFwWprStart`.
    pub const fn wpr_bytes(&self) -> u64 {
        self.gsp_fw_wpr_end.saturating_sub(self.gsp_fw_wpr_start)
    }

    /// True when WPR2 fits inside the framebuffer.
    pub const fn fits(&self) -> bool {
        self.gsp_fw_wpr_end <= self.fb_size
    }
}

// ── Metadata block encode / decode ──────────────────────────────────────────

/// The SYSMEM-side and boot-count fields of `GspFwWprMeta` that are not part of
/// the framebuffer layout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WprMeta {
    /// The framebuffer layout this block describes.
    pub layout: WprLayout,
    /// `sysmemAddrOfRadix3Elf`.
    pub sysmem_addr_of_radix3_elf: u64,
    /// `sizeOfRadix3Elf`.
    pub size_of_radix3_elf: u64,
    /// `sysmemAddrOfBootloader`.
    pub sysmem_addr_of_bootloader: u64,
    /// `sizeOfBootloader`.
    pub size_of_bootloader: u64,
    /// `bootloaderCodeOffset`.
    pub bootloader_code_offset: u64,
    /// `bootloaderDataOffset`.
    pub bootloader_data_offset: u64,
    /// `bootloaderManifestOffset`.
    pub bootloader_manifest_offset: u64,
    /// `sysmemAddrOfSignature` (the initial-boot arm of the union).
    pub sysmem_addr_of_signature: u64,
    /// `sizeOfSignature`.
    pub size_of_signature: u64,
    /// `bootCount`.
    pub boot_count: u64,
    /// `gspFwHeapVfPartitionCount`.
    pub gsp_fw_heap_vf_partition_count: u8,
    /// `flags` — the `GSP_FW_FLAGS` bitmask.
    pub flags: u8,
    /// `pagingConfig`.
    pub paging_config: u16,
    /// `verified` — 0 or `WPR_META_VERIFIED`.
    pub verified: u64,
}

/// Encode a `GspFwWprMeta` into `buf`.
///
/// `buf` must be at least [`WPR_META_BYTES`] long; anything shorter is
/// `Truncated`. `magic` and `revision` are written from the constants, so a
/// caller cannot emit a block with the wrong handoff revision. The
/// partition/CrashCat union is left zeroed: it is patched by the partition
/// bootstrapper and by CrashCat setup, neither of which is GPU-9 step 7.
pub fn encode_meta(buf: &mut [u8], meta: &WprMeta) -> Result<(), WprError> {
    if buf.len() < WPR_META_BYTES {
        return Err(WprError::Truncated);
    }
    if meta.size_of_radix3_elf == 0
        || meta.size_of_bootloader == 0
        || meta.layout.gsp_fw_heap_size == 0
        || meta.layout.non_wpr_heap_size == 0
    {
        return Err(WprError::ZeroSize);
    }
    if meta.verified != 0 && meta.verified != WPR_META_VERIFIED {
        return Err(WprError::BadVerified);
    }
    check_layout(&meta.layout)?;

    write_u64(buf, OFF_MAGIC, WPR_META_MAGIC)?;
    write_u64(buf, OFF_REVISION, WPR_META_REVISION)?;
    write_u64(
        buf,
        OFF_SYSMEM_ADDR_OF_RADIX3_ELF,
        meta.sysmem_addr_of_radix3_elf,
    )?;
    write_u64(buf, OFF_SIZE_OF_RADIX3_ELF, meta.size_of_radix3_elf)?;
    write_u64(
        buf,
        OFF_SYSMEM_ADDR_OF_BOOTLOADER,
        meta.sysmem_addr_of_bootloader,
    )?;
    write_u64(buf, OFF_SIZE_OF_BOOTLOADER, meta.size_of_bootloader)?;
    write_u64(buf, OFF_BOOTLOADER_CODE_OFFSET, meta.bootloader_code_offset)?;
    write_u64(buf, OFF_BOOTLOADER_DATA_OFFSET, meta.bootloader_data_offset)?;
    write_u64(
        buf,
        OFF_BOOTLOADER_MANIFEST_OFFSET,
        meta.bootloader_manifest_offset,
    )?;
    write_u64(
        buf,
        OFF_SYSMEM_ADDR_OF_SIGNATURE,
        meta.sysmem_addr_of_signature,
    )?;
    write_u64(buf, OFF_SIZE_OF_SIGNATURE, meta.size_of_signature)?;
    write_u64(buf, OFF_GSP_FW_RSVD_START, meta.layout.non_wpr_heap_offset)?;
    write_u64(
        buf,
        OFF_NON_WPR_HEAP_OFFSET,
        meta.layout.non_wpr_heap_offset,
    )?;
    write_u64(buf, OFF_NON_WPR_HEAP_SIZE, meta.layout.non_wpr_heap_size)?;
    write_u64(buf, OFF_GSP_FW_WPR_START, meta.layout.gsp_fw_wpr_start)?;
    write_u64(buf, OFF_GSP_FW_HEAP_OFFSET, meta.layout.gsp_fw_heap_offset)?;
    write_u64(buf, OFF_GSP_FW_HEAP_SIZE, meta.layout.gsp_fw_heap_size)?;
    write_u64(buf, OFF_GSP_FW_OFFSET, meta.layout.gsp_fw_offset)?;
    write_u64(buf, OFF_BOOT_BIN_OFFSET, meta.layout.boot_bin_offset)?;
    write_u64(buf, OFF_FRTS_OFFSET, meta.layout.frts_offset)?;
    write_u64(buf, OFF_FRTS_SIZE, meta.layout.frts_size)?;
    write_u64(buf, OFF_GSP_FW_WPR_END, meta.layout.gsp_fw_wpr_end)?;
    write_u64(buf, OFF_FB_SIZE, meta.layout.fb_size)?;
    write_u64(
        buf,
        OFF_VGA_WORKSPACE_OFFSET,
        meta.layout.vga_workspace_offset,
    )?;
    write_u64(buf, OFF_VGA_WORKSPACE_SIZE, meta.layout.vga_workspace_size)?;
    write_u64(buf, OFF_BOOT_COUNT, meta.boot_count)?;
    // The partition/CrashCat union is 32 bytes of zeroes; the booter and
    // CrashCat setup own it.
    for offset in (OFF_PARTITION_UNION..OFF_GSP_FW_HEAP_VF_PARTITION_COUNT).step_by(8) {
        write_u64(buf, offset, 0)?;
    }
    write_u8(
        buf,
        OFF_GSP_FW_HEAP_VF_PARTITION_COUNT,
        meta.gsp_fw_heap_vf_partition_count,
    )?;
    write_u8(buf, OFF_FLAGS, meta.flags & GSP_FW_FLAGS)?;
    write_u16(buf, OFF_PAGING_CONFIG, meta.paging_config)?;
    write_u32(
        buf,
        OFF_PMU_RESERVED_SIZE,
        meta.layout.pmu_reserved_size as u32,
    )?;
    write_u64(buf, OFF_VERIFIED, meta.verified)?;
    Ok(())
}

/// Decode a `GspFwWprMeta` from `buf`.
///
/// Checks the magic and the revision before trusting any offset, then validates
/// the layout it describes. A truncated buffer is `Truncated`, never a panic.
pub fn decode_meta(buf: &[u8]) -> Result<WprMeta, WprError> {
    if buf.len() < WPR_META_BYTES {
        return Err(WprError::Truncated);
    }
    let magic = read_u64(buf, OFF_MAGIC)?;
    if magic != WPR_META_MAGIC {
        return Err(WprError::BadMagic);
    }
    let revision = read_u64(buf, OFF_REVISION)?;
    if revision != WPR_META_REVISION {
        return Err(WprError::BadRevision);
    }
    let verified = read_u64(buf, OFF_VERIFIED)?;
    if verified != 0 && verified != WPR_META_VERIFIED {
        return Err(WprError::BadVerified);
    }

    let layout = WprLayout {
        non_wpr_heap_offset: read_u64(buf, OFF_NON_WPR_HEAP_OFFSET)?,
        non_wpr_heap_size: read_u64(buf, OFF_NON_WPR_HEAP_SIZE)?,
        gsp_fw_wpr_start: read_u64(buf, OFF_GSP_FW_WPR_START)?,
        gsp_fw_heap_offset: read_u64(buf, OFF_GSP_FW_HEAP_OFFSET)?,
        gsp_fw_heap_size: read_u64(buf, OFF_GSP_FW_HEAP_SIZE)?,
        gsp_fw_offset: read_u64(buf, OFF_GSP_FW_OFFSET)?,
        boot_bin_offset: read_u64(buf, OFF_BOOT_BIN_OFFSET)?,
        frts_offset: read_u64(buf, OFF_FRTS_OFFSET)?,
        frts_size: read_u64(buf, OFF_FRTS_SIZE)?,
        gsp_fw_wpr_end: read_u64(buf, OFF_GSP_FW_WPR_END)?,
        pmu_reserved_size: read_u32(buf, OFF_PMU_RESERVED_SIZE)? as u64,
        vga_workspace_offset: read_u64(buf, OFF_VGA_WORKSPACE_OFFSET)?,
        vga_workspace_size: read_u64(buf, OFF_VGA_WORKSPACE_SIZE)?,
        fb_size: read_u64(buf, OFF_FB_SIZE)?,
    };
    check_layout(&layout)?;

    Ok(WprMeta {
        layout,
        sysmem_addr_of_radix3_elf: read_u64(buf, OFF_SYSMEM_ADDR_OF_RADIX3_ELF)?,
        size_of_radix3_elf: read_u64(buf, OFF_SIZE_OF_RADIX3_ELF)?,
        sysmem_addr_of_bootloader: read_u64(buf, OFF_SYSMEM_ADDR_OF_BOOTLOADER)?,
        size_of_bootloader: read_u64(buf, OFF_SIZE_OF_BOOTLOADER)?,
        bootloader_code_offset: read_u64(buf, OFF_BOOTLOADER_CODE_OFFSET)?,
        bootloader_data_offset: read_u64(buf, OFF_BOOTLOADER_DATA_OFFSET)?,
        bootloader_manifest_offset: read_u64(buf, OFF_BOOTLOADER_MANIFEST_OFFSET)?,
        sysmem_addr_of_signature: read_u64(buf, OFF_SYSMEM_ADDR_OF_SIGNATURE)?,
        size_of_signature: read_u64(buf, OFF_SIZE_OF_SIGNATURE)?,
        boot_count: read_u64(buf, OFF_BOOT_COUNT)?,
        gsp_fw_heap_vf_partition_count: read_u8(buf, OFF_GSP_FW_HEAP_VF_PARTITION_COUNT)?,
        flags: read_u8(buf, OFF_FLAGS)? & GSP_FW_FLAGS,
        paging_config: read_u16(buf, OFF_PAGING_CONFIG)?,
        verified,
    })
}

/// Mark a metadata block as booter-verified: `verified = GSP_FW_WPR_META_VERIFIED`.
pub fn mark_verified(buf: &mut [u8]) -> Result<(), WprError> {
    write_u64(buf, OFF_VERIFIED, WPR_META_VERIFIED)
}
