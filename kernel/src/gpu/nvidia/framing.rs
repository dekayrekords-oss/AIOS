//! Pure, host-testable GSP-RM message framing for GPU-9 step 3.
//!
//! MCTP transport + NVDM message headers, the `GSP_MSG_QUEUE_ELEMENT` queue
//! element, and the `rpc_message_header_v03_00` RPC header: encode and decode,
//! with malformed and truncated input reported as errors rather than panics.
//!
//! No `crate::` dependencies and no allocator, so `xtask/src/gpu_tests.rs`
//! compiles this exact file and exercises the same arithmetic the kernel will
//! run. Every constant and field offset below cites the MIT
//! `open-gpu-kernel-modules` tree at pin
//! `a4b95f6a2db0bba10ccaccef79190a3c18dcf14a` (driver `620.73.04`); nothing is
//! derived from a firmware blob, which `LICENCE.nvidia` forbids
//! (`GPU_LICENCES.md` §7.1).

// ── MCTP transport header (first DWORD) ─────────────────────────────────────
//
// Bit fields from `src/nvidia/arch/nvalloc/common/inc/mctp_format.h:39-47`.

/// `MCTP_HEADER_VERSION` — bits 3:0. Hard-coded to 1 (MCTP 1.0) by the driver.
pub const MCTP_HEADER_VERSION_SHIFT: u32 = 0;
pub const MCTP_HEADER_VERSION_MASK: u32 = 0x0f;
/// `MCTP_HEADER_RSVD` — bits 7:4, reserved.
pub const MCTP_HEADER_RSVD_SHIFT: u32 = 4;
/// `MCTP_HEADER_DEID` — bits 15:8, destination endpoint id.
pub const MCTP_HEADER_DEID_SHIFT: u32 = 8;
pub const MCTP_HEADER_DEID_MASK: u32 = 0xff;
/// `MCTP_HEADER_SEID` — bits 23:16, source endpoint id.
pub const MCTP_HEADER_SEID_SHIFT: u32 = 16;
pub const MCTP_HEADER_SEID_MASK: u32 = 0xff;
/// `MCTP_HEADER_TAG` — bits 26:24.
pub const MCTP_HEADER_TAG_SHIFT: u32 = 24;
pub const MCTP_HEADER_TAG_MASK: u32 = 0x7;
/// `MCTP_HEADER_TO` — bit 27.
pub const MCTP_HEADER_TO_SHIFT: u32 = 27;
/// `MCTP_HEADER_SEQ` — bits 29:28.
pub const MCTP_HEADER_SEQ_SHIFT: u32 = 28;
pub const MCTP_HEADER_SEQ_MASK: u32 = 0x3;
/// `MCTP_HEADER_EOM` — bit 30, end of message.
pub const MCTP_HEADER_EOM_SHIFT: u32 = 30;
/// `MCTP_HEADER_SOM` — bit 31, start of message.
pub const MCTP_HEADER_SOM_SHIFT: u32 = 31;

/// The version the driver writes: `REF_NUM(MCTP_HEADER_VERSION, 0x1)`,
/// `mctp_format.h:89` ("Header version is hard-coded to 0x1 (MCTP 1.0)").
pub const MCTP_HEADER_VERSION_1: u32 = 0x1;

// ── MCTP message header / NVDM header (second DWORD) ────────────────────────
//
// Bit fields from `mctp_format.h:50-54`, constants from `:57-61`.

/// `MCTP_MSG_HEADER_TYPE` — bits 6:0.
pub const MCTP_MSG_HEADER_TYPE_SHIFT: u32 = 0;
pub const MCTP_MSG_HEADER_TYPE_MASK: u32 = 0x7f;
/// `MCTP_MSG_HEADER_IC` — bit 7, integrity check.
pub const MCTP_MSG_HEADER_IC_SHIFT: u32 = 7;
/// `MCTP_MSG_HEADER_VENDOR_ID` — bits 23:8.
pub const MCTP_MSG_HEADER_VENDOR_ID_SHIFT: u32 = 8;
pub const MCTP_MSG_HEADER_VENDOR_ID_MASK: u32 = 0xffff;
/// `MCTP_MSG_HEADER_NVDM_TYPE` — bits 31:24.
pub const MCTP_MSG_HEADER_NVDM_TYPE_SHIFT: u32 = 24;
pub const MCTP_MSG_HEADER_NVDM_TYPE_MASK: u32 = 0xff;

/// `MCTP_MSG_HEADER_TYPE_VENDOR_PCI` (`mctp_format.h:57`), what the driver uses.
pub const MCTP_MSG_HEADER_TYPE_VENDOR_PCI: u32 = 0x7e;
/// `MCTP_MSG_HEADER_TYPE_VENDOR_IANA` (`mctp_format.h:58`).
#[cfg(test)]
pub const MCTP_MSG_HEADER_TYPE_VENDOR_IANA: u32 = 0x7f;
/// `MCTP_MSG_HEADER_VENDOR_ID_NV` (`mctp_format.h:60`).
pub const MCTP_MSG_HEADER_VENDOR_ID_NV: u32 = 0x10de;
/// `MCTP_MSG_HEADER_VENDOR_ID_IANA_NV` (`mctp_format.h:61`).
#[cfg(test)]
pub const MCTP_MSG_HEADER_VENDOR_ID_IANA_NV: u32 = 0x1647;

// ── NVDM message types ──────────────────────────────────────────────────────
//
// `src/nvidia/arch/nvalloc/common/inc/nvdm_format.h:44-55`.

/// `NVDM_TYPE_RM_RPC` — GSP-RM RPC messages (`nvdm_format.h:52`).
pub const NVDM_TYPE_RM_RPC: u32 = 0x25;
/// `NVDM_TYPE_GMCAPI` — GSP-RM GMCAPI messages (`nvdm_format.h:53`).
pub const NVDM_TYPE_GMCAPI: u32 = 0x26;
/// `NVDM_TYPE_RESET` (`nvdm_format.h:44`), the lowest allocated type.
#[cfg(test)]
pub const NVDM_TYPE_RESET: u32 = 0x4;
/// `NVDM_TYPE_FSP_GSP_RM_METHOD_OF_COMMS` (`nvdm_format.h:51`), the highest.
#[cfg(test)]
pub const NVDM_TYPE_FSP_GSP_RM_METHOD_OF_COMMS: u32 = 0x23;

// ── Queue element magic ─────────────────────────────────────────────────────

/// `MCTP_MAGIC` — "MCTP" (`message_queue_priv.h:92`).
pub const MCTP_MAGIC: u32 = 0x4D43_5450;
/// `MCTP_MAGIC_SEEN` — "SEEN" (`message_queue_priv.h:93`). The CPU writes this
/// into a consumed element so a repeat read is detectable as a stale duplicate
/// (`message_queue_cpu.c`, `GspMsgQueueReceiveStatus`).
pub const MCTP_MAGIC_SEEN: u32 = 0x5345_454E;

// ── Queue element layout ────────────────────────────────────────────────────
//
// `GSP_MSG_QUEUE_ELEMENT` (`message_queue_priv.h:90-121`). The header is four
// DWORDs, then a union of an encrypted and an unencrypted tail; the unencrypted
// tail is two DWORDs, the encrypted tail is a 16-byte tag plus the same two.

/// `mctpMagic` offset.
pub const QE_MAGIC_OFFSET: usize = 0;
/// `mctpPayloadSize` offset.
pub const QE_PAYLOAD_SIZE_OFFSET: usize = 4;
/// `mctpHeader` offset.
pub const QE_MCTP_HEADER_OFFSET: usize = 8;
/// `nvdmHeader` offset.
pub const QE_NVDM_HEADER_OFFSET: usize = 12;
/// Offset of the union (`NV_OFFSETOF(GSP_MSG_QUEUE_ELEMENT, withEncryption)`).
pub const QE_UNION_OFFSET: usize = 16;
/// `GSP_MSG_QUEUE_ENCRYPTION_TAG` size: `authTagBuffer[16]`
/// (`message_queue_priv.h:46-49`).
#[cfg(test)]
pub const QE_ENCRYPTION_TAG_BYTES: usize = 16;
/// `nvdmPayloadSize` offset in the unencrypted tail.
pub const QE_NOENC_PAYLOAD_SIZE_OFFSET: usize = 16;
/// `reserved` offset in the unencrypted tail.
pub const QE_NOENC_RESERVED_OFFSET: usize = 20;
/// `payload[]` offset in the unencrypted tail.
pub const QE_NOENC_PAYLOAD_OFFSET: usize = 24;
/// `nvdmPayloadSize` offset in the encrypted tail.
#[cfg(test)]
pub const QE_ENC_PAYLOAD_SIZE_OFFSET: usize = 32;
/// `reserved` offset in the encrypted tail.
#[cfg(test)]
pub const QE_ENC_RESERVED_OFFSET: usize = 36;
/// `payload[]` offset in the encrypted tail.
#[cfg(test)]
pub const QE_ENC_PAYLOAD_OFFSET: usize = 40;

/// `GSP_MSG_QUEUE_ELEMENT_SIZE_NO_ENCRYPTION` (`message_queue_priv.h:127-128`):
/// `NV_OFFSETOF(..., withEncryption) + 2 * sizeof(NvU32)` = 16 + 8.
pub const QE_SIZE_NO_ENCRYPTION: usize = 24;
/// `GSP_MSG_QUEUE_ELEMENT_SIZE_WITH_ENCRYPTION` (`message_queue_priv.h:126`):
/// `sizeof(GSP_MSG_QUEUE_ELEMENT)` = 16 + 16 + 8.
#[cfg(test)]
pub const QE_SIZE_WITH_ENCRYPTION: usize = 40;
/// `GSP_MSG_QUEUE_ELEMENT_ENCRYPTION_OFFSET` (`message_queue_priv.h:123-124`):
/// `NV_OFFSETOF(..., withEncryption) + sizeof(GSP_MSG_QUEUE_ENCRYPTION_TAG)`
/// = 16 + 16. The first encrypted byte.
#[cfg(test)]
pub const QE_ENCRYPTION_OFFSET: usize = 32;

// ── Queue sizing ────────────────────────────────────────────────────────────

/// `RM_PAGE_SIZE` (`src/nvidia/inc/kernel/gpu/mem_mgr/rm_page_size.h:38`).
pub const RM_PAGE_SIZE: u64 = 4096;
/// `RM_PAGE_SHIFT` (`rm_page_size.h:42`).
pub const RM_PAGE_SHIFT: u32 = 12;
/// `RM_PAGE_MASK` (`rm_page_size.h:41`).
pub const RM_PAGE_MASK: u64 = 0x0FFF;
/// `defaultCommandQueueSize` — 256 KiB on silicon
/// (`message_queue_cpu.c`, `_getMsgQueueParams`).
pub const DEFAULT_COMMAND_QUEUE_SIZE: u64 = 0x4_0000;
/// `defaultStatusQueueSize` — 512 KiB (`message_queue_cpu.c`,
/// `_getMsgQueueParams`).
pub const DEFAULT_STATUS_QUEUE_SIZE: u64 = 0x8_0000;
/// `queueElementSizeMin` — `RM_PAGE_SIZE` (`message_queue_cpu.c`).
#[cfg(test)]
pub const QUEUE_ELEMENT_SIZE_MIN: u64 = RM_PAGE_SIZE;
/// `queueElementSizeMax` — `RM_PAGE_SIZE * 16` (`message_queue_cpu.c`).
pub const QUEUE_ELEMENT_SIZE_MAX: u64 = RM_PAGE_SIZE * 16;
/// `queueHeaderAlign` — 4 (`message_queue_cpu.c`).
#[cfg(test)]
pub const QUEUE_HEADER_ALIGN: u32 = 4;
/// `queueElementAlign` — `RM_PAGE_SHIFT` (`message_queue_cpu.c`).
#[cfg(test)]
pub const QUEUE_ELEMENT_ALIGN: u32 = RM_PAGE_SHIFT;

// ── RPC message header ──────────────────────────────────────────────────────
//
// `rpc_message_header_v03_00` (`src/nvidia/generated/g_rpc-message-header.h:42-53`):
// eight DWORDs then the flexible `rpc_message_data[]`.

/// `header_version` offset.
pub const RPC_HEADER_VERSION_OFFSET: usize = 0;
/// `signature` offset.
pub const RPC_SIGNATURE_OFFSET: usize = 4;
/// `length` offset.
pub const RPC_LENGTH_OFFSET: usize = 8;
/// `function` offset.
pub const RPC_FUNCTION_OFFSET: usize = 12;
/// `rpc_result` offset.
pub const RPC_RESULT_OFFSET: usize = 16;
/// `rpc_result_private` offset.
pub const RPC_RESULT_PRIVATE_OFFSET: usize = 20;
/// `sequence` offset.
pub const RPC_SEQUENCE_OFFSET: usize = 24;
/// The `u` union (`cpuRmGfid` / `spare`) offset.
pub const RPC_UNION_OFFSET: usize = 28;
/// `rpc_message_data[]` offset, i.e. the header size.
pub const RPC_HEADER_BYTES: usize = 32;

/// `NV_VGPU_MSG_HEADER_VERSION_MAJOR_TOT` (`rpc_headers.h:58`).
pub const RPC_HEADER_VERSION_MAJOR_TOT: u32 = 3;
/// `NV_VGPU_MSG_HEADER_VERSION_MINOR_TOT` (`rpc_headers.h:59`).
pub const RPC_HEADER_VERSION_MINOR_TOT: u32 = 0;
/// `NV_VGPU_MSG_SIGNATURE_VALID` — "VRPC" (`rpc_headers.h:61`).
pub const RPC_SIGNATURE_VALID: u32 = 0x4350_5256;
/// `NV_VGPU_MSG_SIGNATURE_VALID_MCTP` — "MCTP" (`rpc_headers.h:63`).
#[cfg(test)]
pub const RPC_SIGNATURE_VALID_MCTP: u32 = 0x4D43_5450;
/// `NV_VGPU_MSG_HEADER_VERSION_MAJOR` field — bits 31:24 (`rpc_headers.h:56`).
pub const RPC_VERSION_MAJOR_SHIFT: u32 = 24;
/// `NV_VGPU_MSG_HEADER_VERSION_MINOR` field — bits 23:16 (`rpc_headers.h:57`).
pub const RPC_VERSION_MINOR_SHIFT: u32 = 16;

/// Word indices in a queue element, from `rpc_headers.h:65-70`:
/// `NV_VGPU_MSG_MCTP_INDEX_*`. Used when the element is viewed as a DWORD array.
#[cfg(test)]
pub const MCTP_INDEX_MAGIC: usize = 0;
#[cfg(test)]
pub const MCTP_INDEX_PAYLOAD_SIZE: usize = 1;
#[cfg(test)]
pub const MCTP_INDEX_MCTP_HEADER: usize = 2;
#[cfg(test)]
pub const MCTP_INDEX_NVDM_HEADER: usize = 3;
#[cfg(test)]
pub const MCTP_INDEX_NVDM_PAYLOAD_SIZE: usize = 4;
#[cfg(test)]
pub const MCTP_INDEX_NVDM_RESERVED: usize = 5;
/// `NV_VGPU_MSG_MCTP_INDEX_COUNT` (`rpc_headers.h:72`).
#[cfg(test)]
pub const MCTP_INDEX_COUNT: usize = 6;

// ── Errors ──────────────────────────────────────────────────────────────────

/// Why a frame could not be encoded or decoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameError {
    /// A buffer was shorter than the fixed structure it has to hold.
    Truncated,
    /// The payload does not fit in one queue element.
    PayloadTooLarge,
    /// `mctpMagic` was neither `MCTP_MAGIC` nor `MCTP_MAGIC_SEEN`.
    BadMagic,
    /// The MCTP transport version field was not 1.
    BadMctpVersion,
    /// The MCTP message type was not a vendor-defined type.
    BadMctpType,
    /// The MCTP vendor id was not NVIDIA's.
    BadVendorId,
    /// `mctpPayloadSize` was outside the element's legal range.
    BadPayloadSize,
    /// The NVDM type is not one this driver sends.
    BadNvdmType,
    /// `nvdmPayloadSize` disagreed with `mctpPayloadSize`.
    #[cfg(test)]
    SizeMismatch,
    /// The RPC header version was not 3.0.
    BadRpcVersion,
    /// The RPC signature was not `NV_VGPU_MSG_SIGNATURE_VALID`.
    BadRpcSignature,
    /// An RPC header field exceeded the width the wire format gives it.
    #[cfg(test)]
    FieldTooWide,
}

#[cfg(test)]
impl FrameError {
    /// A short static reason, so a caller can print without allocating.
    pub const fn reason(self) -> &'static str {
        match self {
            FrameError::Truncated => "buffer shorter than the fixed structure",
            FrameError::PayloadTooLarge => "payload does not fit in one queue element",
            FrameError::BadMagic => "mctpMagic is neither MCTP nor SEEN",
            FrameError::BadMctpVersion => "MCTP transport version is not 1",
            FrameError::BadMctpType => "MCTP message type is not vendor-defined",
            FrameError::BadVendorId => "MCTP vendor id is not NVIDIA",
            FrameError::BadPayloadSize => "mctpPayloadSize outside the element range",
            FrameError::BadNvdmType => "NVDM type is not one this driver sends",
            FrameError::SizeMismatch => "nvdmPayloadSize disagrees with mctpPayloadSize",
            FrameError::BadRpcVersion => "RPC header version is not 3.0",
            FrameError::BadRpcSignature => "RPC signature is not NV_VGPU_MSG_SIGNATURE_VALID",
            FrameError::FieldTooWide => "field wider than the wire format allows",
        }
    }
}

// ── MCTP / NVDM header construction ─────────────────────────────────────────

/// Build the MCTP transport header (first DWORD).
///
/// Mirrors `mctpCreateTransportHeader` (`mctp_format.h:82-97`):
/// `REF_NUM(MCTP_HEADER_VERSION, 0x1) | REF_NUM(MCTP_HEADER_SEID, seid) |
/// REF_NUM(MCTP_HEADER_DEID, deid) | REF_NUM(MCTP_HEADER_SEQ, seq) |
/// REF_NUM(MCTP_HEADER_EOM, eom) | REF_NUM(MCTP_HEADER_SOM, som)`. TAG and TO
/// are left at 0: the header comment at `mctp_format.h:73-76` says they "are
/// only needed for complex scenarios with concurrent interleaved messages or
/// request/response correlation, which are not currently used".
pub const fn mctp_transport_header(som: bool, eom: bool, seid: u32, deid: u32, seq: u32) -> u32 {
    (MCTP_HEADER_VERSION_1 << MCTP_HEADER_VERSION_SHIFT)
        | ((seid & MCTP_HEADER_SEID_MASK) << MCTP_HEADER_SEID_SHIFT)
        | ((deid & MCTP_HEADER_DEID_MASK) << MCTP_HEADER_DEID_SHIFT)
        | ((seq & MCTP_HEADER_SEQ_MASK) << MCTP_HEADER_SEQ_SHIFT)
        | ((eom as u32) << MCTP_HEADER_EOM_SHIFT)
        | ((som as u32) << MCTP_HEADER_SOM_SHIFT)
}

/// Build the NVDM-over-MCTP message header (second DWORD).
///
/// Mirrors `mctpCreateNvdmHeader` (`mctp_format.h:112-121`):
/// `REF_DEF(MCTP_MSG_HEADER_TYPE, _VENDOR_PCI) | REF_NUM(MCTP_MSG_HEADER_IC, 0)
/// | REF_DEF(MCTP_MSG_HEADER_VENDOR_ID, _NV) |
/// REF_NUM(MCTP_MSG_HEADER_NVDM_TYPE, nvdmType)`.
pub const fn mctp_nvdm_header(nvdm_type: u32) -> u32 {
    (MCTP_MSG_HEADER_TYPE_VENDOR_PCI << MCTP_MSG_HEADER_TYPE_SHIFT)
        | (MCTP_MSG_HEADER_VENDOR_ID_NV << MCTP_MSG_HEADER_VENDOR_ID_SHIFT)
        | ((nvdm_type & MCTP_MSG_HEADER_NVDM_TYPE_MASK) << MCTP_MSG_HEADER_NVDM_TYPE_SHIFT)
}

// This single-stream driver leaves the reserved nibble, tag, tag owner and
// integrity-check bit clear. Check the wire positions separately so a shifted
// mask cannot hide an overlap when every input field is saturated.
const _: () = {
    let reserved = 0x0f_u32 << MCTP_HEADER_RSVD_SHIFT;
    let tag = MCTP_HEADER_TAG_MASK << MCTP_HEADER_TAG_SHIFT;
    let owner = 1_u32 << MCTP_HEADER_TO_SHIFT;
    let ic = 1_u32 << MCTP_MSG_HEADER_IC_SHIFT;
    assert!(reserved == 0x0000_00f0);
    assert!(tag == 0x0700_0000);
    assert!(owner == 0x0800_0000);
    assert!(ic == 0x80);

    let transport = mctp_transport_header(true, true, u32::MAX, u32::MAX, u32::MAX);
    assert!(transport & (reserved | tag | owner) == 0);
    assert!(mctp_nvdm_header(u32::MAX) & ic == 0);
};

/// The NVDM type of a message header.
pub const fn nvdm_type_of(nvdm_header: u32) -> u32 {
    (nvdm_header >> MCTP_MSG_HEADER_NVDM_TYPE_SHIFT) & MCTP_MSG_HEADER_NVDM_TYPE_MASK
}

/// The MCTP message type of a message header.
pub const fn mctp_type_of(nvdm_header: u32) -> u32 {
    (nvdm_header >> MCTP_MSG_HEADER_TYPE_SHIFT) & MCTP_MSG_HEADER_TYPE_MASK
}

/// The vendor id of a message header.
pub const fn vendor_id_of(nvdm_header: u32) -> u32 {
    (nvdm_header >> MCTP_MSG_HEADER_VENDOR_ID_SHIFT) & MCTP_MSG_HEADER_VENDOR_ID_MASK
}

/// The MCTP transport version of a transport header.
pub const fn mctp_version_of(transport_header: u32) -> u32 {
    (transport_header >> MCTP_HEADER_VERSION_SHIFT) & MCTP_HEADER_VERSION_MASK
}

/// The SOM flag of a transport header.
#[cfg(test)]
pub const fn som_of(transport_header: u32) -> bool {
    (transport_header >> MCTP_HEADER_SOM_SHIFT) & 1 != 0
}

/// The EOM flag of a transport header.
#[cfg(test)]
pub const fn eom_of(transport_header: u32) -> bool {
    (transport_header >> MCTP_HEADER_EOM_SHIFT) & 1 != 0
}

/// True for an NVDM type the driver sends on the RM RPC path.
///
/// `NVDM_TYPE_RM_RPC` is the one GPU-9 uses; `NVDM_TYPE_GMCAPI` is the other the
/// GSP dispatcher recognises (`kernel_gsp.c`, `kgspSendRpc_IMPL`). Anything else
/// is refused rather than framed, so a wrong constant cannot be sent by mistake.
pub const fn nvdm_type_is_known(nvdm_type: u32) -> bool {
    nvdm_type == NVDM_TYPE_RM_RPC || nvdm_type == NVDM_TYPE_GMCAPI
}

// ── Little-endian word helpers ──────────────────────────────────────────────

/// Read a little-endian `u32` at `offset`, or `Truncated` if the buffer is short.
pub fn read_u32(buf: &[u8], offset: usize) -> Result<u32, FrameError> {
    let end = offset.checked_add(4).ok_or(FrameError::Truncated)?;
    let bytes = buf.get(offset..end).ok_or(FrameError::Truncated)?;
    Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

/// Write a little-endian `u32` at `offset`, or `Truncated` if the buffer is short.
pub fn write_u32(buf: &mut [u8], offset: usize, value: u32) -> Result<(), FrameError> {
    let end = offset.checked_add(4).ok_or(FrameError::Truncated)?;
    let slot = buf.get_mut(offset..end).ok_or(FrameError::Truncated)?;
    slot.copy_from_slice(&value.to_le_bytes());
    Ok(())
}

/// Read a little-endian `u16` at `offset`, or `Truncated` if the buffer is short.
pub fn read_u16(buf: &[u8], offset: usize) -> Result<u16, FrameError> {
    let end = offset.checked_add(2).ok_or(FrameError::Truncated)?;
    let bytes = buf.get(offset..end).ok_or(FrameError::Truncated)?;
    Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
}

/// Write a little-endian `u16` at `offset`, or `Truncated` if the buffer is short.
#[cfg(test)]
pub fn write_u16(buf: &mut [u8], offset: usize, value: u16) -> Result<(), FrameError> {
    let end = offset.checked_add(2).ok_or(FrameError::Truncated)?;
    let slot = buf.get_mut(offset..end).ok_or(FrameError::Truncated)?;
    slot.copy_from_slice(&value.to_le_bytes());
    Ok(())
}

/// Read a little-endian `u64` at `offset`, or `Truncated` if the buffer is short.
pub fn read_u64(buf: &[u8], offset: usize) -> Result<u64, FrameError> {
    let end = offset.checked_add(8).ok_or(FrameError::Truncated)?;
    let bytes = buf.get(offset..end).ok_or(FrameError::Truncated)?;
    let mut word = [0u8; 8];
    word.copy_from_slice(bytes);
    Ok(u64::from_le_bytes(word))
}

/// Write a little-endian `u64` at `offset`, or `Truncated` if the buffer is short.
pub fn write_u64(buf: &mut [u8], offset: usize, value: u64) -> Result<(), FrameError> {
    let end = offset.checked_add(8).ok_or(FrameError::Truncated)?;
    let slot = buf.get_mut(offset..end).ok_or(FrameError::Truncated)?;
    slot.copy_from_slice(&value.to_le_bytes());
    Ok(())
}

// ── Queue element encode / decode ───────────────────────────────────────────

/// Whether an element carries the confidential-compute encryption tag.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Encryption {
    /// No tag: `GSP_MSG_QUEUE_ELEMENT_SIZE_NO_ENCRYPTION` = 24 bytes of header.
    None,
    /// Tag present: `GSP_MSG_QUEUE_ELEMENT_SIZE_WITH_ENCRYPTION` = 40 bytes.
    #[cfg(test)]
    Enabled,
}

impl Encryption {
    /// Header bytes before `payload[]`.
    pub const fn header_bytes(self) -> usize {
        match self {
            Encryption::None => QE_SIZE_NO_ENCRYPTION,
            #[cfg(test)]
            Encryption::Enabled => QE_SIZE_WITH_ENCRYPTION,
        }
    }

    /// Offset of `nvdmPayloadSize` in the element.
    pub const fn payload_size_offset(self) -> usize {
        match self {
            Encryption::None => QE_NOENC_PAYLOAD_SIZE_OFFSET,
            #[cfg(test)]
            Encryption::Enabled => QE_ENC_PAYLOAD_SIZE_OFFSET,
        }
    }

    /// Offset of `reserved` in the element.
    pub const fn reserved_offset(self) -> usize {
        match self {
            Encryption::None => QE_NOENC_RESERVED_OFFSET,
            #[cfg(test)]
            Encryption::Enabled => QE_ENC_RESERVED_OFFSET,
        }
    }

    /// Offset of `payload[]` in the element.
    pub const fn payload_offset(self) -> usize {
        match self {
            Encryption::None => QE_NOENC_PAYLOAD_OFFSET,
            #[cfg(test)]
            Encryption::Enabled => QE_ENC_PAYLOAD_OFFSET,
        }
    }

    /// Bytes of the MCTP header (four DWORDs), the same either way.
    #[cfg(test)]
    pub const fn mctp_header_bytes(self) -> usize {
        QE_UNION_OFFSET
    }
}

/// A decoded queue element: the four MCTP/NVDM words plus the tail sizes.
///
/// `payload` is deliberately not copied: it stays in the caller's buffer at
/// [`Encryption::payload_offset`], so decoding allocates nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QueueElement {
    /// `mctpMagic`: `MCTP_MAGIC` or `MCTP_MAGIC_SEEN`.
    pub magic: u32,
    /// `mctpPayloadSize`: the full payload size including the MCTP header.
    pub mctp_payload_size: u32,
    /// `mctpHeader`: the MCTP transport header.
    pub mctp_header: u32,
    /// `nvdmHeader`: the NVDM-over-MCTP message header.
    pub nvdm_header: u32,
    /// `nvdmPayloadSize`: the NVDM payload size.
    pub nvdm_payload_size: u32,
    /// `reserved`: the tail's reserved word.
    pub reserved: u32,
    /// Whether the element carries the encryption tag.
    pub encryption: Encryption,
}

#[cfg(test)]
impl QueueElement {
    /// The NVDM type this element carries.
    pub const fn nvdm_type(&self) -> u32 {
        nvdm_type_of(self.nvdm_header)
    }

    /// The MCTP transport version.
    pub const fn mctp_version(&self) -> u32 {
        mctp_version_of(self.mctp_header)
    }

    /// The vendor id in the message header.
    pub const fn vendor_id(&self) -> u32 {
        vendor_id_of(self.nvdm_header)
    }

    /// True when the element was already consumed (`MCTP_MAGIC_SEEN`), i.e. it
    /// is a stale duplicate the receive path must skip.
    pub const fn is_seen(&self) -> bool {
        self.magic == MCTP_MAGIC_SEEN
    }
}

/// Bytes of `mctpPayloadSize` for an unencrypted element carrying
/// `nvdm_payload_size` bytes of NVDM payload.
///
/// The worked example in the struct comment (`message_queue_priv.h:73-85`) gives
/// `nvdmPayloadSize = 132` and `mctpPayloadSize = 156` without CC: 16 MCTP bytes
/// + 8 NVDM header bytes + 132. With CC the same message is padded to 4096.
pub const fn mctp_payload_size_no_encryption(nvdm_payload_size: u32) -> u32 {
    QE_UNION_OFFSET as u32 + 2 * 4 + nvdm_payload_size
}

/// Bytes of `mctpPayloadSize` for an encrypted element carrying
/// `nvdm_payload_size` bytes, before the encryption-alignment padding.
///
/// The struct comment's example (`message_queue_priv.h:73-80`) has
/// `mctpPayloadSize = 4096` and `nvdmPayloadSize = 132` with CC, because the
/// whole message is padded to the 4 KiB element size; the unpadded figure is
/// 16 + 16 (tag) + 8 + 132 = 172.
#[cfg(test)]
pub const fn mctp_payload_size_with_encryption(nvdm_payload_size: u32) -> u32 {
    QE_UNION_OFFSET as u32 + QE_ENCRYPTION_TAG_BYTES as u32 + 2 * 4 + nvdm_payload_size
}

/// Round a message up to the encryption alignment the send path applies:
/// `NV_ALIGN_UP(pCQE->mctpPayloadSize, pMQI->queueElementSizeMin)`
/// (`message_queue_cpu.c`, `GspMsgQueueSendCommand`).
#[cfg(test)]
pub const fn align_to_element_size(mctp_payload_size: u32) -> u64 {
    let min = QUEUE_ELEMENT_SIZE_MIN;
    ((mctp_payload_size as u64) + min - 1) / min * min
}

/// How many queue elements a message of `mctp_payload_size` bytes occupies.
///
/// `gspMsgQueueBytesToElements` (`message_queue_priv.h:189-192`):
/// `NV_DIV_AND_CEIL(bytes, pMQI->queueElementSizeMin)`.
#[cfg(test)]
pub const fn elements_for(mctp_payload_size: u32) -> u64 {
    let min = QUEUE_ELEMENT_SIZE_MIN;
    (mctp_payload_size as u64 + min - 1) / min
}

/// The largest NVDM payload that fits in one unencrypted queue element.
///
/// `gspMsgQueueGetMaxRpcSize` (`message_queue_priv.h:186-188`) is
/// `queueElementSizeMax - queueElementHdrSize`, and the send path refuses
/// `(queueElementHdrSize + size) > queueElementSizeMax` with
/// `NV_ERR_INVALID_PARAM_STRUCT` (`message_queue_cpu.c`).
pub const fn max_nvdm_payload(encryption: Encryption) -> u32 {
    (QUEUE_ELEMENT_SIZE_MAX as usize - encryption.header_bytes()) as u32
}

/// Encode a queue element header into `buf`, leaving `payload` for the caller.
///
/// Writes the four MCTP/NVDM words, the tail's `nvdmPayloadSize` and `reserved`,
/// and returns the element header. The caller then writes the NVDM payload at
/// [`Encryption::payload_offset`]. `magic` is `MCTP_MAGIC` on send.
pub fn encode_queue_element(
    buf: &mut [u8],
    encryption: Encryption,
    nvdm_type: u32,
    nvdm_payload_size: u32,
) -> Result<QueueElement, FrameError> {
    if !nvdm_type_is_known(nvdm_type) {
        return Err(FrameError::BadNvdmType);
    }
    if nvdm_payload_size > max_nvdm_payload(encryption) {
        return Err(FrameError::PayloadTooLarge);
    }
    let header_bytes = encryption.header_bytes();
    if buf.len() < header_bytes {
        return Err(FrameError::Truncated);
    }
    let mctp_payload_size = match encryption {
        Encryption::None => mctp_payload_size_no_encryption(nvdm_payload_size),
        #[cfg(test)]
        Encryption::Enabled => mctp_payload_size_with_encryption(nvdm_payload_size),
    };
    // SOM and EOM are both set: the send path assumes a single packet, and a
    // large RPC is handled by a continuation record, not by MCTP fragmentation
    // (`message_queue_cpu.c`, `GspMsgQueueSendCommand`).
    let mctp_header = mctp_transport_header(true, true, 0, 0, 0);
    let nvdm_header = mctp_nvdm_header(nvdm_type);

    write_u32(buf, QE_MAGIC_OFFSET, MCTP_MAGIC)?;
    write_u32(buf, QE_PAYLOAD_SIZE_OFFSET, mctp_payload_size)?;
    write_u32(buf, QE_MCTP_HEADER_OFFSET, mctp_header)?;
    write_u32(buf, QE_NVDM_HEADER_OFFSET, nvdm_header)?;
    write_u32(buf, encryption.payload_size_offset(), nvdm_payload_size)?;
    write_u32(buf, encryption.reserved_offset(), 0)?;

    Ok(QueueElement {
        magic: MCTP_MAGIC,
        mctp_payload_size,
        mctp_header,
        nvdm_header,
        nvdm_payload_size,
        reserved: 0,
        encryption,
    })
}

/// Decode a queue element header from `buf`.
///
/// Validates what the receive path validates (`message_queue_cpu.c`,
/// `GspMsgQueueReceiveStatus`): the magic must be `MCTP_MAGIC` or
/// `MCTP_MAGIC_SEEN`, the MCTP version must be 1, the vendor id must be
/// NVIDIA's, and `mctpPayloadSize` must lie inside
/// `[queueElementHdrSize, queueElementSizeMax]`. A `SEEN` magic is *not* an
/// error: it is the stale-duplicate marker, reported through
/// `QueueElement::is_seen` so the caller can skip it and count it.
pub fn decode_queue_element(
    buf: &[u8],
    encryption: Encryption,
) -> Result<QueueElement, FrameError> {
    let header_bytes = encryption.header_bytes();
    if buf.len() < header_bytes {
        return Err(FrameError::Truncated);
    }
    let magic = read_u32(buf, QE_MAGIC_OFFSET)?;
    let mctp_payload_size = read_u32(buf, QE_PAYLOAD_SIZE_OFFSET)?;
    let mctp_header = read_u32(buf, QE_MCTP_HEADER_OFFSET)?;
    let nvdm_header = read_u32(buf, QE_NVDM_HEADER_OFFSET)?;
    let nvdm_payload_size = read_u32(buf, encryption.payload_size_offset())?;
    let reserved = read_u32(buf, encryption.reserved_offset())?;

    if magic != MCTP_MAGIC && magic != MCTP_MAGIC_SEEN {
        return Err(FrameError::BadMagic);
    }
    if mctp_version_of(mctp_header) != MCTP_HEADER_VERSION_1 {
        return Err(FrameError::BadMctpVersion);
    }
    if mctp_type_of(nvdm_header) != MCTP_MSG_HEADER_TYPE_VENDOR_PCI {
        return Err(FrameError::BadMctpType);
    }
    if vendor_id_of(nvdm_header) != MCTP_MSG_HEADER_VENDOR_ID_NV {
        return Err(FrameError::BadVendorId);
    }
    let hdr = encryption.header_bytes() as u64;
    if (mctp_payload_size as u64) < hdr || (mctp_payload_size as u64) > QUEUE_ELEMENT_SIZE_MAX {
        return Err(FrameError::BadPayloadSize);
    }
    if !nvdm_type_is_known(nvdm_type_of(nvdm_header)) {
        return Err(FrameError::BadNvdmType);
    }

    Ok(QueueElement {
        magic,
        mctp_payload_size,
        mctp_header,
        nvdm_header,
        nvdm_payload_size,
        reserved,
        encryption,
    })
}

/// Mark a decoded element as consumed: the receive path writes `MCTP_MAGIC_SEEN`
/// over `MCTP_MAGIC` and issues a store fence
/// (`message_queue_cpu.c`, `GspMsgQueueReceiveStatus`). Returns `Truncated` if
/// the buffer cannot hold the magic word.
#[cfg(test)]
pub fn mark_element_seen(buf: &mut [u8]) -> Result<(), FrameError> {
    write_u32(buf, QE_MAGIC_OFFSET, MCTP_MAGIC_SEEN)
}

/// The NVDM payload slice of a decoded element, or `Truncated` if the buffer
/// does not hold all of it. The receive path checks this the same way: a partial
/// read is `NV_ERR_NOT_READY`, not a silent short copy.
pub fn element_payload<'a>(buf: &'a [u8], element: &QueueElement) -> Result<&'a [u8], FrameError> {
    let start = element.encryption.payload_offset();
    let end = start
        .checked_add(element.nvdm_payload_size as usize)
        .ok_or(FrameError::Truncated)?;
    buf.get(start..end).ok_or(FrameError::Truncated)
}

// ── RPC message header encode / decode ──────────────────────────────────────

/// A decoded `rpc_message_header_v03_00`.
///
/// `header_version` carries major in bits 31:24 and minor in bits 23:16
/// (`rpc_headers.h:56-57`), so 3.0 reads `0x0300_0000`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RpcHeader {
    /// `header_version`, the packed major/minor word.
    pub header_version: u32,
    /// `signature`: must equal `NV_VGPU_MSG_SIGNATURE_VALID` on the RM path.
    pub signature: u32,
    /// `length`: the whole message length, header included.
    pub length: u32,
    /// `function`: one of the `NV_VGPU_MSG_FUNCTION_*` numbers.
    pub function: u32,
    /// `rpc_result`: `NV_VGPU_MSG_RESULT_SUCCESS` (0) on success.
    pub rpc_result: u32,
    /// `rpc_result_private`.
    pub rpc_result_private: u32,
    /// `sequence`: echoed back by the GSP, so a reply can be matched.
    pub sequence: u32,
    /// The `u` union: `cpuRmGfid` on the GSP path, `spare` otherwise.
    pub cpu_rm_gfid: u32,
}

impl RpcHeader {
    /// The packed `header_version` word for major 3, minor 0.
    pub const fn version_word() -> u32 {
        (RPC_HEADER_VERSION_MAJOR_TOT << RPC_VERSION_MAJOR_SHIFT)
            | (RPC_HEADER_VERSION_MINOR_TOT << RPC_VERSION_MINOR_SHIFT)
    }

    /// The major version of a `header_version` word.
    pub const fn major(header_version: u32) -> u32 {
        header_version >> RPC_VERSION_MAJOR_SHIFT
    }

    /// The minor version of a `header_version` word.
    pub const fn minor(header_version: u32) -> u32 {
        (header_version >> RPC_VERSION_MINOR_SHIFT) & 0xff
    }

    /// True when the version word is the 3.0 this driver speaks.
    pub const fn version_is_supported(header_version: u32) -> bool {
        RpcHeader::major(header_version) == RPC_HEADER_VERSION_MAJOR_TOT
            && RpcHeader::minor(header_version) == RPC_HEADER_VERSION_MINOR_TOT
    }
}

/// Encode an RPC header into `buf` at `offset`.
///
/// Refuses a `length` that does not cover the header itself, because the receive
/// path treats an out-of-range length as a protocol violation rather than a
/// short message.
pub fn encode_rpc_header(buf: &mut [u8], offset: usize, hdr: &RpcHeader) -> Result<(), FrameError> {
    if hdr.length < RPC_HEADER_BYTES as u32 {
        return Err(FrameError::BadPayloadSize);
    }
    write_u32(buf, offset + RPC_HEADER_VERSION_OFFSET, hdr.header_version)?;
    write_u32(buf, offset + RPC_SIGNATURE_OFFSET, hdr.signature)?;
    write_u32(buf, offset + RPC_LENGTH_OFFSET, hdr.length)?;
    write_u32(buf, offset + RPC_FUNCTION_OFFSET, hdr.function)?;
    write_u32(buf, offset + RPC_RESULT_OFFSET, hdr.rpc_result)?;
    write_u32(
        buf,
        offset + RPC_RESULT_PRIVATE_OFFSET,
        hdr.rpc_result_private,
    )?;
    write_u32(buf, offset + RPC_SEQUENCE_OFFSET, hdr.sequence)?;
    write_u32(buf, offset + RPC_UNION_OFFSET, hdr.cpu_rm_gfid)?;
    Ok(())
}

/// Decode an RPC header from `buf` at `offset`.
///
/// Checks the version and the signature: `NV_VGPU_MSG_SIGNATURE_VALID` on the RM
/// RPC path. A truncated buffer is `Truncated`, never a panic.
pub fn decode_rpc_header(buf: &[u8], offset: usize) -> Result<RpcHeader, FrameError> {
    let end = offset
        .checked_add(RPC_HEADER_BYTES)
        .ok_or(FrameError::Truncated)?;
    if buf.len() < end {
        return Err(FrameError::Truncated);
    }
    let header_version = read_u32(buf, offset + RPC_HEADER_VERSION_OFFSET)?;
    let signature = read_u32(buf, offset + RPC_SIGNATURE_OFFSET)?;
    let length = read_u32(buf, offset + RPC_LENGTH_OFFSET)?;
    let function = read_u32(buf, offset + RPC_FUNCTION_OFFSET)?;
    let rpc_result = read_u32(buf, offset + RPC_RESULT_OFFSET)?;
    let rpc_result_private = read_u32(buf, offset + RPC_RESULT_PRIVATE_OFFSET)?;
    let sequence = read_u32(buf, offset + RPC_SEQUENCE_OFFSET)?;
    let cpu_rm_gfid = read_u32(buf, offset + RPC_UNION_OFFSET)?;

    if !RpcHeader::version_is_supported(header_version) {
        return Err(FrameError::BadRpcVersion);
    }
    if signature != RPC_SIGNATURE_VALID {
        return Err(FrameError::BadRpcSignature);
    }
    if length < RPC_HEADER_BYTES as u32 {
        return Err(FrameError::BadPayloadSize);
    }
    Ok(RpcHeader {
        header_version,
        signature,
        length,
        function,
        rpc_result,
        rpc_result_private,
        sequence,
        cpu_rm_gfid,
    })
}

/// Build the RPC header for one outgoing RM RPC.
///
/// `length` is the whole message: `RPC_HEADER_BYTES` plus the
/// `rpc_message_data[]` bytes. The sequence number is the caller's, so a reply
/// can be matched to its request the way `_kgspRpcRecvPoll(pGpu, pRpc, func,
/// sequence)` does (`kernel_gsp.c`).
pub const fn new_rpc_header(function: u32, sequence: u32, data_bytes: u32) -> RpcHeader {
    RpcHeader {
        header_version: RpcHeader::version_word(),
        signature: RPC_SIGNATURE_VALID,
        length: RPC_HEADER_BYTES as u32 + data_bytes,
        function,
        rpc_result: 0,
        rpc_result_private: 0,
        sequence,
        cpu_rm_gfid: 0,
    }
}

/// The `rpc_message_data[]` bytes a decoded header announces, or `Truncated` if
/// the buffer is shorter than `length`.
pub fn rpc_data<'a>(buf: &'a [u8], offset: usize, hdr: &RpcHeader) -> Result<&'a [u8], FrameError> {
    let start = offset
        .checked_add(RPC_HEADER_BYTES)
        .ok_or(FrameError::Truncated)?;
    let data_len = (hdr.length as usize)
        .checked_sub(RPC_HEADER_BYTES)
        .ok_or(FrameError::BadPayloadSize)?;
    let end = start.checked_add(data_len).ok_or(FrameError::Truncated)?;
    buf.get(start..end).ok_or(FrameError::Truncated)
}

// ── Shared queue block layout ───────────────────────────────────────────────

/// The shared-memory layout the CPU builds for the GSP message queues.
///
/// One contiguous block, each part page aligned
/// (`message_queue_cpu.c`, `GspMsgQueuesInit`):
/// `[ page table | RM command queue | RM status queue ]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QueueLayout {
    /// `pageTableEntryCount`: PTEs for both queues plus the pages the PTEs need.
    pub page_table_entries: u64,
    /// `pageTableSize`: `RM_PAGE_ALIGN_UP(numPtes * sizeof(RmPhysAddr))`.
    pub page_table_bytes: u64,
    /// `commandQueueSize`.
    pub command_queue_bytes: u64,
    /// `statusQueueSize`.
    pub status_queue_bytes: u64,
    /// The whole block: page table + command queue + status queue.
    pub shared_bytes: u64,
    /// Offset of the command queue inside the block.
    pub command_queue_offset: u64,
    /// Offset of the status queue inside the block.
    pub status_queue_offset: u64,
}

/// Compute the shared-block layout.
///
/// Mirrors `_getMsgQueueParams` + `GspMsgQueuesInit`
/// (`message_queue_cpu.c`): `queueSize = commandQueueSize + statusQueueSize`,
/// `numPtes = queueSize >> RM_PAGE_SHIFT`, then
/// `numPtes += NV_DIV_AND_CEIL(numPtes * sizeof(RmPhysAddr), RM_PAGE_SIZE)`,
/// then `pageTableSize = RM_PAGE_ALIGN_UP(numPtes * sizeof(RmPhysAddr))`.
/// `sizeof(RmPhysAddr)` is 8 (a 64-bit physical address).
pub fn queue_layout(command_queue_bytes: u64, status_queue_bytes: u64) -> Option<QueueLayout> {
    if command_queue_bytes == 0 || status_queue_bytes == 0 {
        return None;
    }
    if command_queue_bytes % RM_PAGE_SIZE != 0 || status_queue_bytes % RM_PAGE_SIZE != 0 {
        // The driver asserts `(queueSize & RM_PAGE_MASK) == 0`; a non-page-sized
        // queue is refused rather than silently misaligned.
        return None;
    }
    let queue_size = command_queue_bytes.checked_add(status_queue_bytes)?;
    if queue_size & RM_PAGE_MASK != 0 {
        return None;
    }
    const PTE_BYTES: u64 = 8; // sizeof(RmPhysAddr)
    let mut num_ptes = queue_size >> RM_PAGE_SHIFT;
    let pte_pages = (num_ptes * PTE_BYTES).div_ceil(RM_PAGE_SIZE);
    num_ptes = num_ptes.checked_add(pte_pages)?;
    let page_table_bytes = (num_ptes * PTE_BYTES).div_ceil(RM_PAGE_SIZE) * RM_PAGE_SIZE;
    let shared_bytes = page_table_bytes
        .checked_add(command_queue_bytes)?
        .checked_add(status_queue_bytes)?;
    Some(QueueLayout {
        page_table_entries: num_ptes,
        page_table_bytes,
        command_queue_bytes,
        status_queue_bytes,
        shared_bytes,
        command_queue_offset: page_table_bytes,
        status_queue_offset: page_table_bytes + command_queue_bytes,
    })
}

/// The default silicon layout: 256 KiB command queue, 512 KiB status queue.
pub fn default_queue_layout() -> Option<QueueLayout> {
    queue_layout(DEFAULT_COMMAND_QUEUE_SIZE, DEFAULT_STATUS_QUEUE_SIZE)
}

/// The `GSP_ARGUMENTS_MAGIC_VALUE` the CPU writes into `GSP_ARGUMENTS_CACHED`
/// (`src/nvidia/inc/kernel/gpu/gsp/gsp_init_args.h:64`):
/// `(' ' << 24 | 'P' << 16 | 'S' << 8 | 'G')` = `0x2050_5347`.
#[cfg(test)]
pub const GSP_ARGUMENTS_MAGIC_VALUE: u32 = 0x2050_5347;
/// `GSP_ARGUMENTS_CACHED` is at most 4096 bytes (`gsp_init_args.h:122`).
#[cfg(test)]
pub const GSP_ARGUMENTS_MAX_BYTES: usize = 4096;
/// `GSP_ARGUMENTS_FLAG_IN_PM_TRANSITION` (`gsp_init_args.h:68`).
#[cfg(test)]
pub const GSP_ARGUMENTS_FLAG_IN_PM_TRANSITION: u64 = 0x01;
/// `GSP_ARGUMENTS_FLAG_STACK_IN_DMEM` (`gsp_init_args.h:69`).
#[cfg(test)]
pub const GSP_ARGUMENTS_FLAG_STACK_IN_DMEM: u64 = 0x02;
/// `GSP_ARGUMENTS_FLAG_RECOVERY_MARGIN_PRESENT` (`gsp_init_args.h:70`).
#[cfg(test)]
pub const GSP_ARGUMENTS_FLAG_RECOVERY_MARGIN_PRESENT: u64 = 0x04;
/// `GSP_ARGUMENTS_FLAG_SCAN_RECOVERY_MARGIN` (`gsp_init_args.h:71`).
#[cfg(test)]
pub const GSP_ARGUMENTS_FLAG_SCAN_RECOVERY_MARGIN: u64 = 0x08;
