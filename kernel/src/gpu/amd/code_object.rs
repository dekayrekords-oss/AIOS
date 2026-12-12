//! AMDGPU HSA code-object parser (GPU-8): read a kernel the way the host
//! compiler left it.
//!
//! `llc -mtriple=amdgcn-amd-amdhsa -mcpu=gfx1036` + `ld.lld -shared` produce an
//! ELF64 `EM_AMDGPU` object with `EI_OSABI = ELFOSABI_AMDGPU_HSA` that carries
//! one static kernel descriptor (`.rodata`, symbol `<name>.kd`, 64 bytes) and
//! the kernel code (`.text`, symbol `<name>`), plus a `.note` metadata YAML
//! this module does *not* parse. GPU-8's driver consumes this file to learn
//! what to program per dispatch; the shapes decoded here are the same ones
//! `mqd.rs` fills into the MQD (see `docs/research/AMD_COMPILE_SPIKE.md` §5).
//!
//! Reference: the ELF layout comes from `llvm/include/llvm/BinaryFormat/ELF.h`
//! (`EM_AMDGPU = 224`, `:321`) and LLVM's kernel-descriptor emitter
//! `llvm/lib/Target/AMDGPU/Utils/AMDKernelCodeTUtils.cpp:457-526`; register
//! bits from `drivers/gpu/drm/amd/include/asic_reg/gc/gc_10_3_0_sh_mask.h`
//! (`COMPUTE_PGM_RSRC1/2`, `:15454-15498`) and the descriptor property bits
//! from `llvm/lib/Target/AMDGPU/AMDKernelCodeT.h` (`AMD_CODE_PROPERTY_*`);
//! the field meanings match Linux's queue bring-up
//! (`amdgpu_amdkfd_gfx_v10_3.c:179-274`).
//!
//! Pure `no_std`: no `crate::` dependencies and no allocator, so
//! `xtask/src/gpu_tests.rs` compiles this exact file and pins it against the
//! checked-in fixture `tools/amdgpu-kernels/matmul.hsaco`. The kernel does not
//! wire it in yet (no `mod` declaration anywhere).

/// `EM_AMDGPU` — ELF machine id for AMD GPUs (`llvm/BinaryFormat/ELF.h:321`).
pub const EM_AMDGPU: u16 = 224;
/// `ELFCLASS64` (`ELF.h: ELFCLASS64 = 2`).
pub const ELFCLASS64: u8 = 2;
/// `ELFDATA2LSB` (`ELF.h: ELFDATA2LSB = 1`).
pub const ELFDATA2LSB: u8 = 1;
/// `ELFOSABI_AMDGPU_HSA` — the OS/ABI byte of a code object (`ELF.h:64`).
pub const ELFOSABI_AMDGPU_HSA: u8 = 0x40;
/// `ET_DYN` — GPU code objects are shared objects (`ELF.h: ET_DYN = 3`).
pub const ET_DYN: u16 = 3;
/// `SHT_PROGBITS` — the section type of `.text`/`.rodata` (`ELF.h`).
pub const SHT_PROGBITS: u32 = 1;
/// `SHF_ALLOC` — the section flag the loaded sections carry (`ELF.h`).
pub const SHF_ALLOC: u64 = 0x2;
/// `STT_OBJECT` — the kernel descriptor's symbol type (`ELF.h`).
pub const STT_OBJECT: u8 = 1;
/// `STT_FUNC` — the kernel code's symbol type (`ELF.h`).
pub const STT_FUNC: u8 = 2;

/// Size of the HSA kernel descriptor (`.kd` symbol size).
pub const KERNEL_DESCRIPTOR_BYTES: usize = 64;

// --- kernel-descriptor field offsets (AMDKernelCodeTUtils.cpp:457-526) --------

/// `group_segment_fixed_size` (u32) at descriptor offset 0.
pub const KD_GROUP_SEGMENT_FIXED_SIZE: usize = 0x00;
/// `private_segment_fixed_size` (u32) at descriptor offset 4.
pub const KD_PRIVATE_SEGMENT_FIXED_SIZE: usize = 0x04;
/// `kernarg_segment_size` (u64) at descriptor offset 8.
pub const KD_KERNARG_SEGMENT_SIZE: usize = 0x08;
/// `kernel_code_entry_byte_offset` (u64) at descriptor offset 0x10.
pub const KD_KERNEL_CODE_ENTRY_BYTE_OFFSET: usize = 0x10;
/// `COMPUTE_PGM_RSRC1` (u32) at descriptor offset 0x30.
pub const KD_COMPUTE_PGM_RSRC1: usize = 0x30;
/// `COMPUTE_PGM_RSRC2` (u32) at descriptor offset 0x34.
pub const KD_COMPUTE_PGM_RSRC2: usize = 0x34;
/// Kernel-descriptor property bits (code properties) (u32) at offset 0x38.
pub const KD_CODE_PROPERTIES: usize = 0x38;

// --- COMPUTE_PGM_RSRC1 bits (gc_10_3_0_sh_mask.h:15454-15477) -----------------

/// `COMPUTE_PGM_RSRC1__VGPRS__SHIFT` — sh_mask `:15454`.
pub const RSRC1_VGPRS_SHIFT: u32 = 0;
/// `COMPUTE_PGM_RSRC1__SGPRS__SHIFT` — sh_mask `:15455`.
pub const RSRC1_SGPRS_SHIFT: u32 = 6;
/// `COMPUTE_PGM_RSRC1__PRIORITY__SHIFT` — sh_mask `:15456`.
pub const RSRC1_PRIORITY_SHIFT: u32 = 10;
/// `COMPUTE_PGM_RSRC1__FLOAT_MODE__SHIFT` — sh_mask `:15457`.
pub const RSRC1_FLOAT_MODE_SHIFT: u32 = 12;
/// `COMPUTE_PGM_RSRC1__PRIV__SHIFT` — sh_mask `:15458`.
pub const RSRC1_PRIV_SHIFT: u32 = 20;
/// `COMPUTE_PGM_RSRC1__DX10_CLAMP__SHIFT` — sh_mask `:15459`.
pub const RSRC1_DX10_CLAMP_SHIFT: u32 = 21;
/// `COMPUTE_PGM_RSRC1__IEEE_MODE__SHIFT` — sh_mask `:15460`.
pub const RSRC1_IEEE_MODE_SHIFT: u32 = 23;
/// `COMPUTE_PGM_RSRC1__WGP_MODE__SHIFT` — sh_mask `:15463`.
pub const RSRC1_WGP_MODE_SHIFT: u32 = 29;
/// `COMPUTE_PGM_RSRC1__MEM_ORDERED__SHIFT` — sh_mask `:15464`.
pub const RSRC1_MEM_ORDERED_SHIFT: u32 = 30;
/// `COMPUTE_PGM_RSRC1__FWD_PROGRESS__SHIFT` — sh_mask `:15465`.
pub const RSRC1_FWD_PROGRESS_SHIFT: u32 = 31;

// --- COMPUTE_PGM_RSRC2 bits (gc_10_3_0_sh_mask.h:15479-15498) -----------------

/// `COMPUTE_PGM_RSRC2__SCRATCH_EN__SHIFT` — sh_mask `:15479`.
pub const RSRC2_SCRATCH_EN_SHIFT: u32 = 0;
/// `COMPUTE_PGM_RSRC2__USER_SGPR__SHIFT` — sh_mask `:15480`.
pub const RSRC2_USER_SGPR_SHIFT: u32 = 1;
/// `COMPUTE_PGM_RSRC2__TRAP_PRESENT__SHIFT` — sh_mask `:15481`.
pub const RSRC2_TRAP_PRESENT_SHIFT: u32 = 6;
/// `COMPUTE_PGM_RSRC2__TGID_X_EN__SHIFT` — sh_mask `:15482`.
pub const RSRC2_TGID_X_EN_SHIFT: u32 = 7;
/// `COMPUTE_PGM_RSRC2__TGID_Y_EN__SHIFT` — sh_mask `:15483`.
pub const RSRC2_TGID_Y_EN_SHIFT: u32 = 8;
/// `COMPUTE_PGM_RSRC2__TGID_Z_EN__SHIFT` — sh_mask `:15484`.
pub const RSRC2_TGID_Z_EN_SHIFT: u32 = 9;
/// `COMPUTE_PGM_RSRC2__TG_SIZE_EN__SHIFT` — sh_mask `:15486`.
pub const RSRC2_TG_SIZE_EN_SHIFT: u32 = 10;
/// `COMPUTE_PGM_RSRC2__TIDIG_COMP_CNT__SHIFT` — sh_mask `:15486` (2 bits).
pub const RSRC2_TIDIG_COMP_CNT_SHIFT: u32 = 11;
/// `COMPUTE_PGM_RSRC2__LDS_SIZE__SHIFT` — sh_mask `:15488`.
pub const RSRC2_LDS_SIZE_SHIFT: u32 = 15;
/// `COMPUTE_PGM_RSRC2__EXCP_EN__SHIFT` — sh_mask `:15489`.
pub const RSRC2_EXCP_EN_SHIFT: u32 = 24;

// --- code-properties bits (AMDKernelCodeT.h:85-196) ---------------------------

/// `AMD_CODE_PROPERTY_ENABLE_SGPR_PRIVATE_SEGMENT_BUFFER__SHIFT = 0`.
pub const CP_ENABLE_SGPR_PRIVATE_SEGMENT_BUFFER: u32 = 1 << 0;
/// `..._ENABLE_SGPR_DISPATCH_PTR__SHIFT = 1`.
pub const CP_ENABLE_SGPR_DISPATCH_PTR: u32 = 1 << 1;
/// `..._ENABLE_SGPR_QUEUE_PTR__SHIFT = 2`.
pub const CP_ENABLE_SGPR_QUEUE_PTR: u32 = 1 << 2;
/// `..._ENABLE_SGPR_KERNARG_SEGMENT_PTR__SHIFT = 3`.
pub const CP_ENABLE_SGPR_KERNARG_SEGMENT_PTR: u32 = 1 << 3;
/// `..._ENABLE_SGPR_DISPATCH_ID__SHIFT = 4`.
pub const CP_ENABLE_SGPR_DISPATCH_ID: u32 = 1 << 4;
/// `..._ENABLE_SGPR_FLAT_SCRATCH_INIT__SHIFT = 5`.
pub const CP_ENABLE_SGPR_FLAT_SCRATCH_INIT: u32 = 1 << 5;
/// `..._ENABLE_SGPR_PRIVATE_SEGMENT_SIZE__SHIFT = 6`.
pub const CP_ENABLE_SGPR_PRIVATE_SEGMENT_SIZE: u32 = 1 << 6;
/// `..._ENABLE_SGPR_GRID_WORKGROUP_COUNT_X__SHIFT = 7`.
pub const CP_ENABLE_SGPR_GRID_WORKGROUP_COUNT_X: u32 = 1 << 7;
/// `..._ENABLE_SGPR_GRID_WORKGROUP_COUNT_Y__SHIFT = 8`.
pub const CP_ENABLE_SGPR_GRID_WORKGROUP_COUNT_Y: u32 = 1 << 8;
/// `..._ENABLE_SGPR_GRID_WORKGROUP_COUNT_Z__SHIFT = 9`.
pub const CP_ENABLE_SGPR_GRID_WORKGROUP_COUNT_Z: u32 = 1 << 9;
/// `..._ENABLE_WAVEFRONT_SIZE32__SHIFT = 10`.
pub const CP_ENABLE_WAVEFRONT_SIZE32: u32 = 1 << 10;
/// `RESERVED1` is bits 11-15 and must be zero (`AMDKernelCodeT.h:129-130`).
pub const CP_RESERVED1_MASK: u32 = 0xf800;
/// `..._IS_PTR64__SHIFT = 19`.
pub const CP_IS_PTR64: u32 = 1 << 19;
/// `..._IS_DYNAMIC_CALLSTACK__SHIFT = 20`.
pub const CP_IS_DYNAMIC_CALLSTACK: u32 = 1 << 20;
/// `RESERVED2` is bits 23-31 and must be zero (`AMDKernelCodeT.h:195-196`).
pub const CP_RESERVED2_MASK: u32 = 0xff80_0000;

/// Why a code object was refused. Reporting only; the caller prints them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodeObjectError {
    /// Shorter than the 64-byte ELF64 header.
    TooSmall,
    /// Not `0x7f 'E' 'L' 'F'`.
    BadMagic,
    /// Not `ELFCLASS64`.
    NotElf64,
    /// Not little-endian (`ELFDATA2LSB`).
    NotLittleEndian,
    /// `e_machine` is not [`EM_AMDGPU`].
    BadMachine {
        /// The value found in the header.
        got: u16,
    },
    /// `EI_OSABI` is not [`ELFOSABI_AMDGPU_HSA`].
    BadOsAbi {
        /// The value found in the header.
        got: u8,
    },
    /// `e_type` is not [`ET_DYN`].
    BadType {
        /// The value found in the header.
        got: u16,
    },
    /// The ELF header's own section/symbol offsets run past the buffer.
    HeaderTruncated {
        /// Which part ran past the end.
        what: &'static str,
    },
    /// No `.kd` kernel-descriptor symbol was found.
    NoKernelDescriptor,
    /// The `.kd` symbol's size is not 64.
    BadDescriptorSize {
        /// `st_size` as the ELF declares it.
        got: u64,
    },
    /// The `.kd` symbol's data runs past the section that holds it.
    DescriptorTruncated,
    /// The descriptor's reserved bits are not zero.
    BadDescriptorReserved {
        /// Which field was non-zero.
        field: &'static str,
    },
    /// `kernel_code_entry_byte_offset` is not 8-byte aligned.
    BadEntryAlignment {
        /// The offset found in the descriptor.
        got: u64,
    },
}

/// One symbol in the code object's symbol table (`Elf64_Sym`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Elf64Sym {
    /// `st_value`: virtual address (section-relative within `st_shndx`).
    pub value: u64,
    /// `st_size`: bytes of the symbol's object.
    pub size: u64,
    /// `st_info`'s type nibble (`STT_*`).
    pub st_type: u8,
    /// `st_shndx`: the section index that holds it.
    pub shndx: u16,
    /// Byte offset of the symbol's bytes inside the whole file, or `None` when
    /// the symbol lives in a section with no file backing (e.g. `SHN_UNDEF`).
    pub file_offset: Option<usize>,
}

/// Decoded `COMPUTE_PGM_RSRC1` (`gc_10_3_0_sh_mask.h:15454-15477`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PgmRsrc1 {
    /// The raw register value.
    pub raw: u32,
    /// `VGPRS` granule count: reserved VGPRs are `(vgprs + 1) * 8`.
    pub vgprs: u32,
    /// `SGPRS` granule count. Must be 0 on GFX10+ (128 SGPRs are always
    /// allocated; `AMDGPUAsmPrinter.cpp:1417`).
    pub sgprs: u32,
    /// Queue priority, 0-3.
    pub priority: u32,
    /// Float mode bits.
    pub float_mode: u32,
    /// Privileged state.
    pub priv_state: bool,
    /// DX10 clamp enabled.
    pub dx10_clamp: bool,
    /// IEEE mode enabled.
    pub ieee_mode: bool,
    /// WGP mode (RDNA compute dispatch order).
    pub wgp_mode: bool,
    /// Memory ordering.
    pub mem_ordered: bool,
    /// Forward progress.
    pub fwd_progress: bool,
}

/// Decoded `COMPUTE_PGM_RSRC2` (`gc_10_3_0_sh_mask.h:15479-15498`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PgmRsrc2 {
    /// The raw register value.
    pub raw: u32,
    /// Scratch enabled (private segment in use).
    pub scratch_en: bool,
    /// User SGPR count the kernel uses.
    pub user_sgpr: u32,
    /// A trap handler is present (then TBA/TMA are programmed).
    pub trap_present: bool,
    /// Workgroup id x/y/z enabled in SGPRs.
    pub tgid: [bool; 3],
    /// Thread group size enabled.
    pub tg_size_en: bool,
    /// Count of workitem id components (0-3).
    pub tidig_comp_cnt: u32,
    /// LDS size granule: bytes are `lds_size * 32`.
    pub lds_size: u32,
}

impl PgmRsrc2 {
    /// LDS bytes the kernel reserves (`LDS_SIZE` granularity is 32 bytes,
    /// `gc_10_3_0_sh_mask.h:15488`).
    #[must_use]
    pub fn lds_bytes(&self) -> u32 {
        self.lds_size * 32
    }
}

/// The 64-byte HSA kernel descriptor, as emitted by
/// `AMDKernelCodeTUtils.cpp:457-526`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KernelDescriptor {
    /// `group_segment_fixed_size` — LDS bytes, no dynamic allocation.
    pub group_segment_fixed_size: u32,
    /// `private_segment_fixed_size` — scratch bytes per work-item.
    pub private_segment_fixed_size: u32,
    /// `kernarg_segment_size` — bytes of kernel arguments.
    pub kernarg_segment_size: u64,
    /// Byte offset from this descriptor to the kernel code entry.
    pub kernel_code_entry_byte_offset: u64,
    /// The raw `COMPUTE_PGM_RSRC1`.
    pub pgm_rsrc1: PgmRsrc1,
    /// The raw `COMPUTE_PGM_RSRC2`.
    pub pgm_rsrc2: PgmRsrc2,
    /// The raw code-properties word.
    pub code_properties: u32,
}

/// One parsed kernel from a code object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Kernel {
    /// The 64-byte descriptor.
    pub kd: KernelDescriptor,
    /// Byte offset of the kernel code inside the file (`st_value` of the
    /// `STT_FUNC` symbol, resolved through its section), when the symbol exists.
    pub code_file_offset: Option<usize>,
    /// Code size in bytes (`st_size` of the `STT_FUNC` symbol).
    pub code_size: Option<u64>,
    /// Byte offset of the descriptor inside the file.
    pub kd_file_offset: usize,
}

/// Little-endian `u16` at `off`, or `None` if the slice is too short.
#[must_use]
pub fn le16(bin: &[u8], off: usize) -> Option<u16> {
    let b = bin.get(off..off + 2)?;
    Some(u16::from_le_bytes([b[0], b[1]]))
}

/// Little-endian `u32` at `off`, or `None` if the slice is too short.
#[must_use]
pub fn le32(bin: &[u8], off: usize) -> Option<u32> {
    let b = bin.get(off..off + 4)?;
    Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

/// Little-endian `u64` at `off`, or `None` if the slice is too short.
#[must_use]
pub fn le64(bin: &[u8], off: usize) -> Option<u64> {
    let b = bin.get(off..off + 8)?;
    Some(u64::from_le_bytes([
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
    ]))
}

fn from<'a>(
    bin: &'a [u8],
    what: &'static str,
    at: usize,
    len: usize,
) -> Result<&'a [u8], CodeObjectError> {
    bin.get(at..at + len)
        .ok_or(CodeObjectError::HeaderTruncated { what })
}

/// `st_info`'s type nibble (`ELF64_R_SYM`'s upper 4 bits).
#[must_use]
pub fn st_type_of(info: u8) -> u8 {
    info & 0xf
}

/// Decode a `COMPUTE_PGM_RSRC1` word.
#[must_use]
pub fn decode_rsrc1(raw: u32) -> PgmRsrc1 {
    let bit = |shift: u32| (raw >> shift) & 1 != 0;
    let vgprs = (raw >> RSRC1_VGPRS_SHIFT) & 0x3f;
    PgmRsrc1 {
        raw,
        vgprs,
        sgprs: (raw >> RSRC1_SGPRS_SHIFT) & 0xf,
        priority: (raw >> RSRC1_PRIORITY_SHIFT) & 0x3,
        float_mode: (raw >> RSRC1_FLOAT_MODE_SHIFT) & 0xff,
        priv_state: bit(RSRC1_PRIV_SHIFT),
        dx10_clamp: bit(RSRC1_DX10_CLAMP_SHIFT),
        ieee_mode: bit(RSRC1_IEEE_MODE_SHIFT),
        wgp_mode: bit(RSRC1_WGP_MODE_SHIFT),
        mem_ordered: bit(RSRC1_MEM_ORDERED_SHIFT),
        fwd_progress: bit(RSRC1_FWD_PROGRESS_SHIFT),
    }
}

/// Decode a `COMPUTE_PGM_RSRC2` word.
#[must_use]
pub fn decode_rsrc2(raw: u32) -> PgmRsrc2 {
    PgmRsrc2 {
        raw,
        scratch_en: (raw >> RSRC2_SCRATCH_EN_SHIFT) & 1 != 0,
        user_sgpr: (raw >> RSRC2_USER_SGPR_SHIFT) & 0x1f,
        trap_present: (raw >> RSRC2_TRAP_PRESENT_SHIFT) & 1 != 0,
        tgid: [
            (raw >> RSRC2_TGID_X_EN_SHIFT) & 1 != 0,
            (raw >> RSRC2_TGID_Y_EN_SHIFT) & 1 != 0,
            (raw >> RSRC2_TGID_Z_EN_SHIFT) & 1 != 0,
        ],
        tg_size_en: (raw >> RSRC2_TG_SIZE_EN_SHIFT) & 1 != 0,
        tidig_comp_cnt: (raw >> RSRC2_TIDIG_COMP_CNT_SHIFT) & 0x3,
        lds_size: (raw >> RSRC2_LDS_SIZE_SHIFT) & 0x1ff,
    }
}

/// Decode the 64-byte descriptor at `kd` (which must be exactly 64 bytes).
fn decode_descriptor(kd: &[u8]) -> Result<KernelDescriptor, CodeObjectError> {
    debug_assert_eq!(kd.len(), KERNEL_DESCRIPTOR_BYTES);
    let group_segment_fixed_size =
        le32(kd, KD_GROUP_SEGMENT_FIXED_SIZE).ok_or(CodeObjectError::DescriptorTruncated)?;
    let private_segment_fixed_size =
        le32(kd, KD_PRIVATE_SEGMENT_FIXED_SIZE).ok_or(CodeObjectError::DescriptorTruncated)?;
    let kernarg_segment_size =
        le64(kd, KD_KERNARG_SEGMENT_SIZE).ok_or(CodeObjectError::DescriptorTruncated)?;
    let kernel_code_entry_byte_offset =
        le64(kd, KD_KERNEL_CODE_ENTRY_BYTE_OFFSET).ok_or(CodeObjectError::DescriptorTruncated)?;
    // Bytes 0x18..0x30 are reserved and must be zero (emit order:
    // AMDKernelCodeTUtils.cpp:457-470 leaves them 0).
    for (off, field) in [
        (0x18usize, "reserved 0x18"),
        (0x20, "reserved 0x20"),
        (0x28, "reserved 0x28"),
    ] {
        if le64(kd, off).ok_or(CodeObjectError::DescriptorTruncated)? != 0 {
            return Err(CodeObjectError::BadDescriptorReserved { field });
        }
    }
    if kernel_code_entry_byte_offset % 8 != 0 {
        return Err(CodeObjectError::BadEntryAlignment {
            got: kernel_code_entry_byte_offset,
        });
    }
    Ok(KernelDescriptor {
        group_segment_fixed_size,
        private_segment_fixed_size,
        kernarg_segment_size,
        kernel_code_entry_byte_offset,
        pgm_rsrc1: decode_rsrc1(
            le32(kd, KD_COMPUTE_PGM_RSRC1).ok_or(CodeObjectError::DescriptorTruncated)?,
        ),
        pgm_rsrc2: decode_rsrc2(
            le32(kd, KD_COMPUTE_PGM_RSRC2).ok_or(CodeObjectError::DescriptorTruncated)?,
        ),
        code_properties: le32(kd, KD_CODE_PROPERTIES)
            .ok_or(CodeObjectError::DescriptorTruncated)?,
    })
}

/// Parse the ELF64 header far enough to locate the section and symbol tables,
/// returning the section-header table offset/count.
fn elf_sections(bin: &[u8]) -> Result<(usize, usize, usize), CodeObjectError> {
    // e_shoff (u64) at 0x28, e_shentsize (u16) at 0x3a, e_shnum (u16) at 0x3c.
    let shoff = le64(bin, 0x28).ok_or(CodeObjectError::TooSmall)? as usize;
    let shentsize = le16(bin, 0x3a).ok_or(CodeObjectError::TooSmall)? as usize;
    let shnum = le16(bin, 0x3c).ok_or(CodeObjectError::TooSmall)? as usize;
    let shstrndx = le16(bin, 0x3e).ok_or(CodeObjectError::TooSmall)? as usize;
    if shnum == 0 || shoff == 0 || shstrndx >= shnum {
        return Err(CodeObjectError::HeaderTruncated {
            what: "section headers",
        });
    }
    from(bin, "section headers", shoff, shnum * shentsize)?;
    Ok((shoff, shentsize, shnum))
}

/// Read one section header (`Elf64_Shdr`) field set. Returns
/// `(sh_type, sh_flags, sh_offset, sh_size, sh_link, sh_info)`.
fn section_header(
    bin: &[u8],
    shoff: usize,
    shentsize: usize,
    index: usize,
) -> Result<(u32, u64, u64, u64, u64, u32, u32), CodeObjectError> {
    let base = shoff + index * shentsize;
    let h = from(bin, "section header", base, shentsize)?;
    let d = |at: usize, len: usize| -> Result<u64, CodeObjectError> {
        match len {
            4 => Ok(u64::from(le32(&h, at).ok_or(
                CodeObjectError::HeaderTruncated {
                    what: "section header",
                },
            )?)),
            8 => le64(&h, at).ok_or(CodeObjectError::HeaderTruncated {
                what: "section header",
            }),
            _ => Err(CodeObjectError::HeaderTruncated {
                what: "section header",
            }),
        }
    };
    // Elf64_Shdr: name(4) type(4) flags(8) addr(8) offset(8) size(8) link(4) info(4)
    Ok((
        d(4, 4)? as u32,
        d(8, 8)?,
        d(16, 8)?,
        d(24, 8)?,
        d(32, 8)?,
        d(40, 4)? as u32,
        d(44, 4)? as u32,
    ))
}

/// One symbol plus its resolved file offset.
fn symbol(
    bin: &[u8],
    symtab: &[u8],
    index: usize,
    shoff: usize,
    shentsize: usize,
    shnum: usize,
) -> Option<Elf64Sym> {
    let s = symtab.get(index * 24..index * 24 + 24)?;
    let info = *s.get(4)?;
    let shndx = le16(&s, 6)?;
    let value = le64(&s, 8)?;
    let size = le64(&s, 16)?;
    let st_type = st_type_of(info);
    // st_value is a virtual address inside the symbol's section
    // (ld.lld reports `.kd` at 0x980, the .rodata address), so the file offset
    // is the section's file offset plus value - sh_addr.
    let file_offset = if shndx == 0 || shndx as usize >= shnum {
        None
    } else {
        let (_ty, _fl, addr, off, sz, _link, _info) =
            section_header(bin, shoff, shentsize, shndx as usize).ok()?;
        if off == 0 || sz == 0 || value < addr || value + size > addr + sz {
            return None;
        }
        Some(off as usize + (value - addr) as usize)
    };
    Some(Elf64Sym {
        value,
        size,
        st_type,
        shndx,
        file_offset,
    })
}

/// Walk every symbol table (`SHT_SYMTAB` = 2, `SHT_DYNSYM` = 11 — the object
/// carries `.symtab`, the linked code object `.dynsym`) and return the kernel
/// descriptor symbol (`STT_OBJECT`, size 64) plus the kernel code symbol
/// (`STT_FUNC`), both when present.
fn find_kernel_symbols(
    bin: &[u8],
) -> Result<Option<(Elf64Sym, Option<Elf64Sym>)>, CodeObjectError> {
    let (shoff, shentsize, shnum) = elf_sections(bin)?;
    let mut descriptor = None;
    let mut code = None;
    for shndx in 0..shnum {
        let (ty, _flags, _addr, off, sz, _link, _info) =
            section_header(bin, shoff, shentsize, shndx)?;
        if ty != 2 && ty != 11 {
            continue;
        }
        let symtab = from(bin, "symbol table", off as usize, sz as usize)?;
        for i in 0..(sz / 24) as usize {
            let Some(sym) = symbol(bin, symtab, i, shoff, shentsize, shnum) else {
                continue;
            };
            match sym.st_type {
                STT_OBJECT if sym.size == KERNEL_DESCRIPTOR_BYTES as u64 => {
                    descriptor = Some(sym);
                }
                STT_FUNC if code.is_none() => code = Some(sym),
                _ => {}
            }
        }
    }
    Ok(descriptor.map(|kd| (kd, code)))
}

/// Parse an AMDGPU HSA code object and return its kernel descriptor plus the
/// kernel code location. `Err` for anything malformed; there is no panic path.
pub fn parse(bin: &[u8]) -> Result<Kernel, CodeObjectError> {
    // --- ELF64/AMDG validation.
    if bin.len() < 64 {
        return Err(CodeObjectError::TooSmall);
    }
    if &bin[0..4] != b"\x7fELF" {
        return Err(CodeObjectError::BadMagic);
    }
    if bin[4] != ELFCLASS64 {
        return Err(CodeObjectError::NotElf64);
    }
    if bin[5] != ELFDATA2LSB {
        return Err(CodeObjectError::NotLittleEndian);
    }
    let machine = le16(bin, 18).ok_or(CodeObjectError::TooSmall)?;
    if machine != EM_AMDGPU {
        return Err(CodeObjectError::BadMachine { got: machine });
    }
    let osabi = bin[7];
    if osabi != ELFOSABI_AMDGPU_HSA {
        return Err(CodeObjectError::BadOsAbi { got: osabi });
    }
    let etype = le16(bin, 16).ok_or(CodeObjectError::TooSmall)?;
    if etype != ET_DYN {
        return Err(CodeObjectError::BadType { got: etype });
    }

    // --- kernel descriptor + code symbol.
    let Some((kd_sym, code_sym)) = find_kernel_symbols(bin)? else {
        return Err(CodeObjectError::NoKernelDescriptor);
    };
    if kd_sym.size != KERNEL_DESCRIPTOR_BYTES as u64 {
        return Err(CodeObjectError::BadDescriptorSize { got: kd_sym.size });
    }
    let kd_off = kd_sym
        .file_offset
        .ok_or(CodeObjectError::DescriptorTruncated)?;
    let kd_bytes = from(bin, "kernel descriptor", kd_off, KERNEL_DESCRIPTOR_BYTES)?;
    let kd = decode_descriptor(kd_bytes).map_err(|e| match e {
        CodeObjectError::HeaderTruncated { .. } => CodeObjectError::DescriptorTruncated,
        other => other,
    })?;
    Ok(Kernel {
        kd,
        code_file_offset: code_sym.and_then(|s| s.file_offset),
        code_size: code_sym.map(|s| s.size),
        kd_file_offset: kd_off,
    })
}

impl Kernel {
    /// Wavefront size the descriptor asks for: 32 when
    /// `ENABLE_WAVEFRONT_SIZE32` is set, else 64.
    #[must_use]
    pub fn wavefront_size(&self) -> u32 {
        if self.kd.code_properties & CP_ENABLE_WAVEFRONT_SIZE32 != 0 {
            32
        } else {
            64
        }
    }

    /// VGPRs the HW must reserve for one work-item (`RSRC1.VGPRS` granule of 8).
    #[must_use]
    pub fn reserved_vgprs(&self) -> u32 {
        (self.kd.pgm_rsrc1.vgprs + 1) * 8
    }

    /// True when a trap handler is present, i.e. the dispatch must program
    /// `COMPUTE_TBA`/`COMPUTE_TMA` in addition to `COMPUTE_PGM_RSRC1/2`.
    #[must_use]
    pub fn needs_trap_handler(&self) -> bool {
        self.kd.pgm_rsrc2.trap_present
    }

    /// Byte offset from the (mapped) kernel descriptor to the code entry, as the
    /// HSA loader computes it: `.text` vaddr 0x1a00 - `.kd` vaddr 0x980 for the
    /// fixture. It is a *virtual* distance, not a file offset.
    #[must_use]
    pub fn entry_offset(&self) -> u64 {
        self.kd.kernel_code_entry_byte_offset
    }
}
