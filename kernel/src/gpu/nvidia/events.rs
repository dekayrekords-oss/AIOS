//! Pure, host-testable GSP event decode and timeout classification for GPU-9
//! step 10.
//!
//! Decodes the RM RPC event payloads the GSP sends to the CPU
//! (`POST_EVENT`, `RC_TRIGGERED`, `OS_ERROR_LOG`) and classifies a GSP timeout
//! into the error type and fatality the driver derives. The GMCAPI
//! `MMU_FAULT_QUEUED` notification is decoded too, but on its own path: see
//! [`MmuFaultQueued`] for why it is not an RM RPC payload.
//!
//! No `crate::` dependencies and no allocator, so `xtask/src/gpu_tests.rs`
//! compiles this exact file. Every constant and field offset cites the MIT
//! `open-gpu-kernel-modules` tree at pin
//! `a4b95f6a2db0bba10ccaccef79190a3c18dcf14a` (driver `620.73.04`); nothing is
//! derived from a firmware blob, which `LICENCE.nvidia` forbids
//! (`GPU_LICENCES.md` §7.1).

use super::framing::{read_u16, read_u32, read_u64, FrameError};

// ── Event numbers ───────────────────────────────────────────────────────────
//
// `src/nvidia/inc/kernel/vgpu/rpc_global_enums.h:252-275`.

/// `NV_VGPU_MSG_EVENT_FIRST_EVENT` — the first event number.
#[cfg(test)]
pub const EVENT_FIRST_EVENT: u32 = 0x1000;
/// `NV_VGPU_MSG_EVENT_GSP_INIT_DONE` — the GSP is up.
#[cfg(test)]
pub const EVENT_GSP_INIT_DONE: u32 = 0x1001;
/// `NV_VGPU_MSG_EVENT_GSP_RUN_CPU_SEQUENCER`.
#[cfg(test)]
pub const EVENT_GSP_RUN_CPU_SEQUENCER: u32 = 0x1002;
/// `NV_VGPU_MSG_EVENT_POST_EVENT`.
pub const EVENT_POST_EVENT: u32 = 0x1003;
/// `NV_VGPU_MSG_EVENT_RC_TRIGGERED`.
pub const EVENT_RC_TRIGGERED: u32 = 0x1004;
/// `NV_VGPU_MSG_EVENT_MMU_FAULT_QUEUED` — see [`MmuFaultQueued`]; the payload
/// travels as a GMCAPI command, not as an RM RPC event body.
#[cfg(test)]
pub const EVENT_MMU_FAULT_QUEUED: u32 = 0x1005;
/// `NV_VGPU_MSG_EVENT_OS_ERROR_LOG`.
pub const EVENT_OS_ERROR_LOG: u32 = 0x1006;
/// `NV_VGPU_MSG_EVENT_SEMAPHORE_SCHEDULE_CALLBACK`.
#[cfg(test)]
pub const EVENT_SEMAPHORE_SCHEDULE_CALLBACK: u32 = 0x100b;
/// `NV_VGPU_MSG_EVENT_UCODE_LIBOS_PRINT`.
#[cfg(test)]
pub const EVENT_UCODE_LIBOS_PRINT: u32 = 0x100c;

// ── Xid error numbers ───────────────────────────────────────────────────────
//
// `src/common/sdk/nvidia/inc/nverror.h`.

/// `GSP_RPC_TIMEOUT` = 119 (`nverror.h:114`).
pub const XID_GSP_RPC_TIMEOUT: u32 = 119;
/// `GSP_ERROR` = 120 (`nverror.h:115`). Both heartbeat timeouts report this.
#[cfg(test)]
pub const XID_GSP_ERROR: u32 = 120;
/// `UNRECOVERABLE_ECC_ERROR_ESCAPE` = 140 (`nverror.h:135`). The GSP poison
/// path returns this immediately, outside the normal classification.
#[cfg(test)]
pub const XID_UNRECOVERABLE_ECC_ERROR_ESCAPE: u32 = 140;
/// `MEMORY_SUBSYSTEM_ERROR` = 175 (`nverror.h:170`).
#[cfg(test)]
pub const XID_MEMORY_SUBSYSTEM_ERROR: u32 = 175;
/// `GPU_CONTAINMENT_ERROR` = 179 (`nverror.h:174`).
#[cfg(test)]
pub const XID_GPU_CONTAINMENT_ERROR: u32 = 179;
/// `INVALID_CHID` — `rpc_os_error_log_v17_00.chid` carries this when the error
/// is not tied to a channel (`kernel_gsp.c`, `_kgspRpcOsErrorLog`).
pub const INVALID_CHID: u32 = 0xffff_ffff;

// ── POST_EVENT ──────────────────────────────────────────────────────────────
//
// `rpc_post_event_v17_00` (`src/nvidia/generated/g_rpc-structures.h:1584-1595`).
// `NvHandle` is a `NvU32`; `NvBool` is a `NvU32`; `eventData[]` is flexible.

/// `hClient` offset.
pub const POST_EVENT_HCLIENT: usize = 0;
/// `hEvent` offset.
pub const POST_EVENT_HEVENT: usize = 4;
/// `notifyIndex` offset.
pub const POST_EVENT_NOTIFY_INDEX: usize = 8;
/// `data` offset.
pub const POST_EVENT_DATA: usize = 12;
/// `info16` offset — a `NvU16` inside a `NvU32`-aligned slot, so the struct's
/// natural padding puts the next `NvU32` at 20.
pub const POST_EVENT_INFO16: usize = 16;
/// `status` offset. `info16` is a `NvU16` at 16 and `status` a `NvU32`, so the
/// compiler pads to 20.
pub const POST_EVENT_STATUS: usize = 20;
/// `eventDataSize` offset.
pub const POST_EVENT_EVENT_DATA_SIZE: usize = 24;
/// `bNotifyList` offset — a `NvBool` (`NvU32`).
pub const POST_EVENT_B_NOTIFY_LIST: usize = 28;
/// `eventData[]` offset, i.e. the fixed part of the struct.
pub const POST_EVENT_FIXED_BYTES: usize = 32;

/// A decoded `POST_EVENT`.
///
/// The event data stays in the caller's buffer: decoding copies the fixed
/// fields only, so a large `eventDataSize` costs nothing here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PostEvent {
    /// `hClient`.
    pub h_client: u32,
    /// `hEvent`.
    pub h_event: u32,
    /// `notifyIndex`.
    pub notify_index: u32,
    /// `data`.
    pub data: u32,
    /// `info16`.
    pub info16: u16,
    /// `status`.
    pub status: u32,
    /// `eventDataSize` — the bytes that follow at
    /// [`POST_EVENT_FIXED_BYTES`].
    pub event_data_size: u32,
    /// `bNotifyList` — true to notify every matching event on the list.
    pub b_notify_list: bool,
}

/// Decode a `POST_EVENT` body.
///
/// `buf` starts at the `rpc_message_data[]` of the event. `Truncated` at every
/// length below the fixed part; an `eventDataSize` that runs past the buffer is
/// `Truncated` too, never a silent short read.
pub fn decode_post_event(buf: &[u8]) -> Result<PostEvent, FrameError> {
    if buf.len() < POST_EVENT_FIXED_BYTES {
        return Err(FrameError::Truncated);
    }
    let event_data_size = read_u32(buf, POST_EVENT_EVENT_DATA_SIZE)?;
    let end = POST_EVENT_FIXED_BYTES
        .checked_add(event_data_size as usize)
        .ok_or(FrameError::Truncated)?;
    if buf.len() < end {
        return Err(FrameError::Truncated);
    }
    Ok(PostEvent {
        h_client: read_u32(buf, POST_EVENT_HCLIENT)?,
        h_event: read_u32(buf, POST_EVENT_HEVENT)?,
        notify_index: read_u32(buf, POST_EVENT_NOTIFY_INDEX)?,
        data: read_u32(buf, POST_EVENT_DATA)?,
        info16: read_u16(buf, POST_EVENT_INFO16)?,
        status: read_u32(buf, POST_EVENT_STATUS)?,
        event_data_size,
        b_notify_list: read_u32(buf, POST_EVENT_B_NOTIFY_LIST)? != 0,
    })
}

/// The `eventData[]` slice of a decoded `POST_EVENT`.
#[cfg(test)]
pub fn post_event_data<'a>(buf: &'a [u8], event: &PostEvent) -> Result<&'a [u8], FrameError> {
    let start = POST_EVENT_FIXED_BYTES;
    let end = start
        .checked_add(event.event_data_size as usize)
        .ok_or(FrameError::Truncated)?;
    buf.get(start..end).ok_or(FrameError::Truncated)
}

// ── RC_TRIGGERED ────────────────────────────────────────────────────────────
//
// `rpc_rc_triggered_v17_02` (`g_rpc-structures.h:1599-1619`). `NvBool` is a
// `NvU32`, `partitionAttributionId` is a `NvU16` in a padded slot.

/// `nv2080EngineType` offset.
pub const RC_NV2080_ENGINE_TYPE: usize = 0;
/// `chid` offset.
pub const RC_CHID: usize = 4;
/// `gfid` offset.
pub const RC_GFID: usize = 8;
/// `exceptLevel` offset.
pub const RC_EXCEPT_LEVEL: usize = 12;
/// `exceptType` offset.
pub const RC_EXCEPT_TYPE: usize = 16;
/// `scope` offset.
pub const RC_SCOPE: usize = 20;
/// `partitionAttributionId` offset — a `NvU16`, padded to the next `NvU32`.
pub const RC_PARTITION_ATTRIBUTION_ID: usize = 24;
/// `mmuFaultAddrLo` offset — after the `NvU16` plus 2 bytes of padding.
pub const RC_MMU_FAULT_ADDR_LO: usize = 28;
/// `mmuFaultAddrHi` offset.
pub const RC_MMU_FAULT_ADDR_HI: usize = 32;
/// `mmuFaultType` offset.
pub const RC_MMU_FAULT_TYPE: usize = 36;
/// `bCallbackNeeded` offset — a `NvBool`.
pub const RC_B_CALLBACK_NEEDED: usize = 40;
/// `rcChannelInfoType` offset.
pub const RC_CHANNEL_INFO_TYPE: usize = 44;
/// `instblkAddrLo` offset.
pub const RC_INSTBLK_ADDR_LO: usize = 48;
/// `instblkAddrHi` offset.
pub const RC_INSTBLK_ADDR_HI: usize = 52;
/// `instblkAperture` offset.
pub const RC_INSTBLK_APERTURE: usize = 56;
/// `bHangDebugDumpStaged` offset — a `NvBool`.
pub const RC_B_HANG_DEBUG_DUMP_STAGED: usize = 60;
/// `rcJournalBufferSize` offset.
pub const RC_JOURNAL_BUFFER_SIZE: usize = 64;
/// `rcJournalBuffer[]` offset, i.e. the fixed part of the struct.
pub const RC_FIXED_BYTES: usize = 68;

/// A decoded `RC_TRIGGERED`.
///
/// The journal buffer stays in the caller's buffer; the driver walks it as
/// `RmRCCommonJournal_RECORD` records, which is out of scope for step 10.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RcTriggered {
    /// `nv2080EngineType`.
    pub nv2080_engine_type: u32,
    /// `chid`.
    pub chid: u32,
    /// `gfid`.
    pub gfid: u32,
    /// `exceptLevel`.
    pub except_level: u32,
    /// `exceptType` — the Xid.
    pub except_type: u32,
    /// `scope`.
    pub scope: u32,
    /// `partitionAttributionId`.
    pub partition_attribution_id: u16,
    /// `mmuFaultAddrLo`.
    pub mmu_fault_addr_lo: u32,
    /// `mmuFaultAddrHi`.
    pub mmu_fault_addr_hi: u32,
    /// `mmuFaultType`.
    pub mmu_fault_type: u32,
    /// `bCallbackNeeded`.
    pub b_callback_needed: bool,
    /// `rcChannelInfoType` — the driver branches on this to find the channel.
    pub rc_channel_info_type: u32,
    /// `instblkAddrLo`.
    pub instblk_addr_lo: u32,
    /// `instblkAddrHi`.
    pub instblk_addr_hi: u32,
    /// `instblkAperture`.
    pub instblk_aperture: u32,
    /// `bHangDebugDumpStaged` — GSP staged a hang-debug dump before recovery.
    pub b_hang_debug_dump_staged: bool,
    /// `rcJournalBufferSize` — the bytes that follow at [`RC_FIXED_BYTES`].
    pub rc_journal_buffer_size: u32,
}

#[cfg(test)]
impl RcTriggered {
    /// The 64-bit instance-block address the driver reconstructs:
    /// `((NvU64)instblkAddrHi << 32) | instblkAddrLo`
    /// (`kernel_gsp.c`, `_kgspRpcRCTriggered`).
    pub const fn instblk_address(&self) -> u64 {
        ((self.instblk_addr_hi as u64) << 32) | self.instblk_addr_lo as u64
    }

    /// The 64-bit MMU fault address, reconstructed the same way.
    pub const fn mmu_fault_address(&self) -> u64 {
        ((self.mmu_fault_addr_hi as u64) << 32) | self.mmu_fault_addr_lo as u64
    }
}

/// Decode an `RC_TRIGGERED` body.
///
/// `Truncated` at every length below the fixed part, and for a
/// `rcJournalBufferSize` that runs past the buffer.
pub fn decode_rc_triggered(buf: &[u8]) -> Result<RcTriggered, FrameError> {
    if buf.len() < RC_FIXED_BYTES {
        return Err(FrameError::Truncated);
    }
    let journal_size = read_u32(buf, RC_JOURNAL_BUFFER_SIZE)?;
    let end = RC_FIXED_BYTES
        .checked_add(journal_size as usize)
        .ok_or(FrameError::Truncated)?;
    if buf.len() < end {
        return Err(FrameError::Truncated);
    }
    Ok(RcTriggered {
        nv2080_engine_type: read_u32(buf, RC_NV2080_ENGINE_TYPE)?,
        chid: read_u32(buf, RC_CHID)?,
        gfid: read_u32(buf, RC_GFID)?,
        except_level: read_u32(buf, RC_EXCEPT_LEVEL)?,
        except_type: read_u32(buf, RC_EXCEPT_TYPE)?,
        scope: read_u32(buf, RC_SCOPE)?,
        partition_attribution_id: read_u16(buf, RC_PARTITION_ATTRIBUTION_ID)?,
        mmu_fault_addr_lo: read_u32(buf, RC_MMU_FAULT_ADDR_LO)?,
        mmu_fault_addr_hi: read_u32(buf, RC_MMU_FAULT_ADDR_HI)?,
        mmu_fault_type: read_u32(buf, RC_MMU_FAULT_TYPE)?,
        b_callback_needed: read_u32(buf, RC_B_CALLBACK_NEEDED)? != 0,
        rc_channel_info_type: read_u32(buf, RC_CHANNEL_INFO_TYPE)?,
        instblk_addr_lo: read_u32(buf, RC_INSTBLK_ADDR_LO)?,
        instblk_addr_hi: read_u32(buf, RC_INSTBLK_ADDR_HI)?,
        instblk_aperture: read_u32(buf, RC_INSTBLK_APERTURE)?,
        b_hang_debug_dump_staged: read_u32(buf, RC_B_HANG_DEBUG_DUMP_STAGED)? != 0,
        rc_journal_buffer_size: journal_size,
    })
}

/// The `rcJournalBuffer[]` slice of a decoded `RC_TRIGGERED`.
#[cfg(test)]
pub fn rc_journal_buffer<'a>(buf: &'a [u8], rc: &RcTriggered) -> Result<&'a [u8], FrameError> {
    let start = RC_FIXED_BYTES;
    let end = start
        .checked_add(rc.rc_journal_buffer_size as usize)
        .ok_or(FrameError::Truncated)?;
    buf.get(start..end).ok_or(FrameError::Truncated)
}

// ── OS_ERROR_LOG ────────────────────────────────────────────────────────────
//
// `rpc_os_error_log_v17_00` (`g_rpc-structures.h:1623-1630`). The `errString`
// is a fixed 0x100-byte `char` array, not a flexible one, so the struct has no
// trailing data and a short buffer is simply `Truncated`.

/// `exceptType` offset.
pub const OS_ERROR_LOG_EXCEPT_TYPE: usize = 0;
/// `preemptiveRemovalPreviousXid` offset.
pub const OS_ERROR_LOG_PREEMPTIVE_REMOVAL_PREVIOUS_XID: usize = 4;
/// `runlistId` offset.
pub const OS_ERROR_LOG_RUNLIST_ID: usize = 8;
/// `chid` offset — `INVALID_CHID` when the error is not tied to a channel.
pub const OS_ERROR_LOG_CHID: usize = 12;
/// `errString` offset.
pub const OS_ERROR_LOG_ERR_STRING: usize = 16;
/// `sizeof(errString)`: `char errString[0x100]`.
pub const OS_ERROR_LOG_ERR_STRING_BYTES: usize = 0x100;
/// The whole struct: four `NvU32` plus the 256-byte string.
pub const OS_ERROR_LOG_BYTES: usize = OS_ERROR_LOG_ERR_STRING + OS_ERROR_LOG_ERR_STRING_BYTES;

/// A decoded `OS_ERROR_LOG`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OsErrorLog {
    /// `exceptType` — the Xid the driver passes to `nvErrorLog2_va`.
    pub except_type: u32,
    /// `preemptiveRemovalPreviousXid`.
    pub preemptive_removal_previous_xid: u32,
    /// `runlistId` — the driver looks the channel up through this runlist.
    pub runlist_id: u32,
    /// `chid` — [`INVALID_CHID`] when the error is not channel-bound.
    pub chid: u32,
    /// Bytes of `errString` that were actually NUL-terminated, so a caller can
    /// print it without reading past the array.
    pub err_string_len: usize,
}

#[cfg(test)]
impl OsErrorLog {
    /// True when the error is tied to a channel, i.e. `chid != INVALID_CHID`.
    pub const fn is_channel_bound(&self) -> bool {
        self.chid != INVALID_CHID
    }
}

/// Decode an `OS_ERROR_LOG` body.
///
/// `Truncated` at every length below [`OS_ERROR_LOG_BYTES`]. The error string is
/// a fixed 256-byte array in the struct, so this never needs a length field.
pub fn decode_os_error_log(buf: &[u8]) -> Result<OsErrorLog, FrameError> {
    if buf.len() < OS_ERROR_LOG_BYTES {
        return Err(FrameError::Truncated);
    }
    let string = &buf[OS_ERROR_LOG_ERR_STRING..OS_ERROR_LOG_BYTES];
    // The driver passes the array to a printf-style logger, so it is a C string
    // in a fixed array: find the first NUL rather than assuming one is present.
    let err_string_len = string
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(OS_ERROR_LOG_ERR_STRING_BYTES);
    Ok(OsErrorLog {
        except_type: read_u32(buf, OS_ERROR_LOG_EXCEPT_TYPE)?,
        preemptive_removal_previous_xid: read_u32(
            buf,
            OS_ERROR_LOG_PREEMPTIVE_REMOVAL_PREVIOUS_XID,
        )?,
        runlist_id: read_u32(buf, OS_ERROR_LOG_RUNLIST_ID)?,
        chid: read_u32(buf, OS_ERROR_LOG_CHID)?,
        err_string_len,
    })
}

/// The NUL-terminated prefix of `errString` as bytes, for a caller that prints
/// it. `Truncated` if the buffer is short.
#[cfg(test)]
pub fn os_error_log_string<'a>(buf: &'a [u8], log: &OsErrorLog) -> Result<&'a [u8], FrameError> {
    if buf.len() < OS_ERROR_LOG_BYTES {
        return Err(FrameError::Truncated);
    }
    let start = OS_ERROR_LOG_ERR_STRING;
    let end = start
        .checked_add(log.err_string_len)
        .ok_or(FrameError::Truncated)?;
    buf.get(start..end).ok_or(FrameError::Truncated)
}

// ── MMU_FAULT_QUEUED ────────────────────────────────────────────────────────

/// The `MMU_FAULT_QUEUED` notification.
///
/// This is **not** an RM RPC event body. `NV_VGPU_MSG_EVENT_MMU_FAULT_QUEUED`
/// (`rpc_global_enums.h:260`) is in the event-number enum, but there is no
/// `rpc_mmu_fault_queued_v*` struct in `g_rpc-structures.h`, because the
/// message travels on the GMCAPI path: `gmcapi_table.h:284-293` declares it as
/// `GMCAPI_ID(MEMORY_MGMT, 0x0001)` with `input_type = GMCAPI_NONE`,
/// `output_type = GMCAPI_NONE` and `flags = GMCAPI_FLAGS_FIRE_AND_FORGET`, and
/// the handler `gmcapiMmuFaultQueued` (`kernel_gsp.c:1285`) only calls
/// `osQueueMMUFaultHandler`. So the correct decode is: a GMCAPI header whose
/// command id is `0x00040001`, with no payload at all.
///
/// "Callers shall not wait on the response from this API. RPC infrastructure
/// will not send any response back, but may log failures."
/// (`gmcapi_base.h`, `GMCAPI_FLAGS_FIRE_AND_FORGET`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MmuFaultQueued;

/// `GMCAPI_CATEGORY_MEMORY_MGMT` = 0x04 (`gmcapi_table.h:284`).
#[cfg(test)]
pub const GMCAPI_CATEGORY_MEMORY_MGMT: u32 = 0x04;
/// `GMCAPI_ID(cat, id)` = `((cat & 0xFF) << 16) | (id & 0xFFFF)`
/// (`gmcapi_table.h:74`), so `GMCAPI_ID(MEMORY_MGMT, 0x0001)` = 0x0004_0001.
#[cfg(test)]
pub const GMCAPI_CMD_MMU_FAULT_QUEUED: u32 = (GMCAPI_CATEGORY_MEMORY_MGMT << 16) | 0x0001;
/// `GMCAPI_FLAGS_FIRE_AND_FORGET` = 0x00000001 (`gmcapi_base.h`).
#[cfg(test)]
pub const GMCAPI_FLAGS_FIRE_AND_FORGET: u32 = 0x0000_0001;

// ── GMCAPI header ───────────────────────────────────────────────────────────
//
// `GMCAPI_HEADER` (`src/nvidia/interface/gmcapi/gmcapi_base.h:27-45`).

/// `command` offset.
pub const GMCAPI_COMMAND: usize = 0;
/// `size` offset — "Size of payload, request or response".
pub const GMCAPI_SIZE: usize = 4;
/// `sequence` offset — a `NvU64`, so the union starts at 16.
pub const GMCAPI_SEQUENCE: usize = 8;
/// The request/response union offset: `request.max_response_size` or
/// `response.status`, both `NvU32`.
pub const GMCAPI_UNION: usize = 16;
/// `reserved[5]` offset — five `NvU32` "Must be set to zero".
pub const GMCAPI_RESERVED: usize = 20;
/// `data[]` offset, i.e. the header size: 16 + 4 + 20 = 40.
pub const GMCAPI_HEADER_BYTES: usize = 40;
/// `GMCAPI_HEADER_COMMAND_ID_MASK` (`gmcapi_base.h:47`).
#[cfg(test)]
pub const GMCAPI_HEADER_COMMAND_ID_MASK: u32 = 0x00ff_ffff;
/// `GMCAPI_HEADER_COMMAND_FLAGS_MASK` (`gmcapi_base.h:51`).
#[cfg(test)]
pub const GMCAPI_HEADER_COMMAND_FLAGS_MASK: u32 = 0xff00_0000;
/// `GMCAPI_HEADER_COMMAND_FLAGS_RESPONSE` (`gmcapi_base.h:59`).
#[cfg(test)]
pub const GMCAPI_HEADER_COMMAND_FLAGS_RESPONSE: u32 = 0x0100_0000;
/// `GMCAPI_HEADER_COMMAND_FLAGS_INVALID_MASK` (`gmcapi_base.h:53-54`): the flag
/// bits that are not currently defined as valid.
#[cfg(test)]
pub const GMCAPI_HEADER_COMMAND_FLAGS_INVALID_MASK: u32 =
    GMCAPI_HEADER_COMMAND_FLAGS_MASK & !GMCAPI_HEADER_COMMAND_FLAGS_RESPONSE;

/// A decoded `GMCAPI_HEADER`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GmcapiHeader {
    /// `command` — the id in the low 24 bits, the flags in the high 8.
    pub command: u32,
    /// `size` — the payload size, request or response.
    pub size: u32,
    /// `sequence` — "Unique identifier, response same as for request".
    pub sequence: u64,
    /// The union word: `request.max_response_size` or `response.status`.
    pub union_word: u32,
    /// True when any reserved word is non-zero, which the header forbids
    /// ("Must be set to zero").
    pub reserved_dirty: bool,
}

#[cfg(test)]
impl GmcapiHeader {
    /// `GMCAPI_HEADER_COMMAND_ID(cmd)`.
    pub const fn command_id(&self) -> u32 {
        self.command & GMCAPI_HEADER_COMMAND_ID_MASK
    }

    /// `GMCAPI_HEADER_COMMAND_FLAGS(cmd)`.
    pub const fn command_flags(&self) -> u32 {
        self.command & GMCAPI_HEADER_COMMAND_FLAGS_MASK
    }

    /// True when this is a response, not a request.
    pub const fn is_response(&self) -> bool {
        self.command_flags() & GMCAPI_HEADER_COMMAND_FLAGS_RESPONSE != 0
    }

    /// True when a flag bit outside the defined set is set.
    pub const fn has_invalid_flags(&self) -> bool {
        self.command_flags() & GMCAPI_HEADER_COMMAND_FLAGS_INVALID_MASK != 0
    }

    /// True when this header carries the `MMU_FAULT_QUEUED` notification.
    pub const fn is_mmu_fault_queued(&self) -> bool {
        self.command_id() == GMCAPI_CMD_MMU_FAULT_QUEUED
    }
}

/// Decode a `GMCAPI_HEADER`.
///
/// `Truncated` at every length below [`GMCAPI_HEADER_BYTES`]. The five reserved
/// words are reported through [`GmcapiHeader::reserved_dirty`] rather than
/// rejected, because the header's own comment says they "Must be set to zero"
/// but the receive path does not enforce it.
pub fn decode_gmcapi_header(buf: &[u8]) -> Result<GmcapiHeader, FrameError> {
    if buf.len() < GMCAPI_HEADER_BYTES {
        return Err(FrameError::Truncated);
    }
    let mut reserved_dirty = false;
    for index in 0..5 {
        if read_u32(buf, GMCAPI_RESERVED + index * 4)? != 0 {
            reserved_dirty = true;
        }
    }
    Ok(GmcapiHeader {
        command: read_u32(buf, GMCAPI_COMMAND)?,
        size: read_u32(buf, GMCAPI_SIZE)?,
        sequence: read_u64(buf, GMCAPI_SEQUENCE)?,
        union_word: read_u32(buf, GMCAPI_UNION)?,
        reserved_dirty,
    })
}

// ── Timeout classification ──────────────────────────────────────────────────

/// `GSP_ERROR_TYPE` (`kernel_gsp.c:112-121`), in declaration order.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GspErrorType {
    /// `GSP_ERROR_TYPE_NO_ERROR`.
    NoError,
    /// `GSP_ERROR_TYPE_RM_HEARTBEAT_TIMEOUT`.
    RmHeartbeatTimeout,
    /// `GSP_ERROR_TYPE_LIBOS_HEARTBEAT_TIMEOUT`.
    LibosHeartbeatTimeout,
    /// `GSP_ERROR_TYPE_RPC_TIMEOUT`.
    RpcTimeout,
    /// `GSP_ERROR_TYPE_MEMORY_SUBSYSTEM_ERROR`.
    MemorySubsystemError,
    /// `GSP_ERROR_TYPE_GPU_CONTAINMENT_ERROR`.
    GpuContainmentError,
}

/// `GSP_ERROR_TYPE_COUNT` (`kernel_gsp.c:120`).
#[cfg(test)]
pub const GSP_ERROR_TYPE_COUNT: usize = 6;

#[cfg(test)]
impl GspErrorType {
    /// The declaration index, so a caller can index a per-type table.
    pub const fn index(self) -> usize {
        match self {
            GspErrorType::NoError => 0,
            GspErrorType::RmHeartbeatTimeout => 1,
            GspErrorType::LibosHeartbeatTimeout => 2,
            GspErrorType::RpcTimeout => 3,
            GspErrorType::MemorySubsystemError => 4,
            GspErrorType::GpuContainmentError => 5,
        }
    }

    /// The Xid `_kgspCheckAndLogTimeout` reports for this type
    /// (`kernel_gsp.c:3766-3793`).
    pub const fn xid(self) -> u32 {
        match self {
            GspErrorType::NoError => 0,
            GspErrorType::RmHeartbeatTimeout | GspErrorType::LibosHeartbeatTimeout => XID_GSP_ERROR,
            GspErrorType::RpcTimeout => XID_GSP_RPC_TIMEOUT,
            GspErrorType::MemorySubsystemError => XID_MEMORY_SUBSYSTEM_ERROR,
            GspErrorType::GpuContainmentError => XID_GPU_CONTAINMENT_ERROR,
        }
    }
}

/// `GSP_TIMEOUT_CHECK_ORIGIN` (`kernel_gsp.c:167-173`).
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimeoutOrigin {
    /// `GSP_TIMEOUT_CHECK_ORIGIN_NONE`.
    None,
    /// `GSP_TIMEOUT_CHECK_ORIGIN_RPC` — an RPC poll timed out.
    Rpc,
    /// `GSP_TIMEOUT_CHECK_ORIGIN_PERIODIC_HEALTHCHECK` — the periodic check.
    PeriodicHealthcheck,
}

/// `GSP_TIMEOUT_CHECK_ORIGIN_COUNT` (`kernel_gsp.c:172`).
#[cfg(test)]
pub const GSP_TIMEOUT_CHECK_ORIGIN_COUNT: usize = 3;

/// The result of classifying one timeout.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TimeoutVerdict {
    /// The error type the driver assigns.
    pub error_type: GspErrorType,
    /// The Xid `_kgspCheckAndLogTimeout` returns.
    pub error_num: u32,
    /// Whether the GPU is marked for reset.
    pub fatal: bool,
    /// The containment code, only meaningful for
    /// [`GspErrorType::GpuContainmentError`].
    pub containment_code: u32,
}

#[cfg(test)]
impl TimeoutVerdict {
    /// True when this verdict reports no error at all, which is what
    /// `_kgspCheckAndLogTimeout` returns for an origin that matched nothing.
    pub const fn is_clean(&self) -> bool {
        matches!(self.error_type, GspErrorType::NoError)
    }
}

/// The facts a classifier needs about the running driver, all taken as inputs
/// so this stays pure.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TimeoutState {
    /// `pRpc->timeoutCount` — how many RPCs have timed out.
    pub rpc_timeout_count: u32,
    /// `pKernelGsp->gspRpcTimeoutGpuResetThreshold` — "Timeout threshold
    /// reached - always fatal" (`kernel_gsp.c:3887-3891`).
    pub rpc_timeout_reset_threshold: u32,
    /// `_kgspIsTimeoutClassificationActive`: true when
    /// `gspTimeoutClassification` is the enable value
    /// (`kernel_gsp.c:2978-2981`).
    pub classification_active: bool,
    /// `kgspCheckGspPoisonError_HAL` — the GSP fatal HW error path, handled
    /// before the normal classification and returned immediately
    /// (`kernel_gsp.c:3745-3765`).
    pub poison_error: bool,
    /// `kgspCheckGpuContainmentError_HAL` returned non-`NV_OK`.
    pub containment_error: bool,
    /// The containment code that call produced.
    pub containment_code: u32,
    /// `_kgspCheckIfMemsysError` returned `NV_ERR_MEMORY_ERROR`.
    pub memsys_error: bool,
    /// `kgspHeartbeatIsLibosHeartbeatTimedOut`.
    pub libos_heartbeat_timed_out: bool,
    /// `kgspHeartbeatIsGspRmHeartbeatTimedOut`.
    pub rm_heartbeat_timed_out: bool,
}

/// Classify a timeout the way `_kgspCheckAndLogTimeout` does
/// (`kernel_gsp.c:3720-3855`).
///
/// The order matters and is asserted by the tests:
/// 1. the GSP poison error returns `UNRECOVERABLE_ECC_ERROR_ESCAPE` immediately,
///    with its own side effects, and is *not* subject to the classification
///    override below;
/// 2. GPU containment, then memory subsystem, then libos heartbeat, then RM
///    heartbeat — the first match wins;
/// 3. an RPC origin that matched nothing is an RPC timeout; any other origin
///    that matched nothing is no error at all;
/// 4. fatality: containment and memory-subsystem errors are already fatal; an
///    RPC origin defers to `_kgspIsRpcTimeoutFatal`; a periodic healthcheck
///    treats everything as fatal except a heartbeat `GSP_ERROR` when
///    classification is inactive.
#[cfg(test)]
pub fn classify_timeout(origin: TimeoutOrigin, state: &TimeoutState) -> TimeoutVerdict {
    // 1. Poison: its own side effects, returned immediately, not overridable.
    if state.poison_error {
        return TimeoutVerdict {
            error_type: GspErrorType::NoError,
            error_num: XID_UNRECOVERABLE_ECC_ERROR_ESCAPE,
            fatal: true,
            containment_code: 0,
        };
    }

    // 2. The first match wins, in this order.
    let mut error_type = GspErrorType::NoError;
    let mut fatal = false;
    let mut containment_code = 0;
    if state.containment_error {
        error_type = GspErrorType::GpuContainmentError;
        fatal = true;
        containment_code = state.containment_code;
    } else if state.memsys_error {
        error_type = GspErrorType::MemorySubsystemError;
        fatal = true;
    } else if state.libos_heartbeat_timed_out {
        error_type = GspErrorType::LibosHeartbeatTimeout;
    } else if state.rm_heartbeat_timed_out {
        error_type = GspErrorType::RmHeartbeatTimeout;
    } else if origin == TimeoutOrigin::Rpc {
        error_type = GspErrorType::RpcTimeout;
    } else {
        // 3. Nothing matched and the origin was not an RPC poll. The
        // initializer's value is exactly this case, so return it rather than
        // repeating the literal: one default, one place to edit.
        return TimeoutVerdict {
            error_type,
            error_num: 0,
            fatal: false,
            containment_code: 0,
        };
    }

    let mut error_num = error_type.xid();

    // 4. Fatality.
    if fatal {
        // Already decided above; the rate-limited quiet-prints path is the
        // caller's, not this pure classifier's.
    } else if origin == TimeoutOrigin::Rpc {
        fatal = is_rpc_timeout_fatal(state, error_num);
        // "If the timeout is not fatal, override errorNum to RPC timeout."
        if !fatal {
            error_num = XID_GSP_RPC_TIMEOUT;
        }
    } else {
        // Periodic healthcheck: "Any errors detected during the periodic
        // healthcheck are fatal, except that the regkey can override heartbeat
        // failures to be non-fatal."
        if error_num == XID_GSP_ERROR && !state.classification_active {
            fatal = false;
        } else {
            fatal = true;
        }
    }

    TimeoutVerdict {
        error_type,
        error_num,
        fatal,
        containment_code,
    }
}

/// `_kgspIsRpcTimeoutFatal` (`kernel_gsp.c:3881-3907`).
///
/// 1. "Timeout threshold reached - always fatal";
/// 2. a heartbeat `GSP_ERROR` is non-fatal when classification is inactive, so
///    the caller can downgrade it to `GSP_RPC_TIMEOUT`;
/// 3. "all other errors would be fatal, such as HW errors";
/// 4. a plain `GSP_RPC_TIMEOUT` is not fatal.
#[cfg(test)]
pub fn is_rpc_timeout_fatal(state: &TimeoutState, error_num: u32) -> bool {
    if state.rpc_timeout_count == state.rpc_timeout_reset_threshold {
        return true;
    }
    if error_num == XID_GSP_ERROR && !state.classification_active {
        return false;
    }
    if error_num != XID_GSP_RPC_TIMEOUT {
        return true;
    }
    false
}

/// `_kgspHeartbeatIsInitialized` (`kernel_gsp.c:3767-3771`): both heartbeat
/// timeouts must be non-zero for the heartbeat path to be usable.
#[cfg(test)]
pub const fn heartbeat_is_initialized(
    rm_heartbeat_timeout_ms: u64,
    libos_heartbeat_timeout_ms: u64,
) -> bool {
    rm_heartbeat_timeout_ms != 0 && libos_heartbeat_timeout_ms != 0
}

/// The RM heartbeat timeout the driver picks: 2x the default timeout
/// ("Set the GSP-RM heartbeat timeout to 2x the default timeout. This is to
/// ensure that GSP-RM is confidently hung and that there are no slow RPCs.",
/// `kernel_gsp.c:2780-2790`), unless an override is present.
#[cfg(test)]
pub const fn rm_heartbeat_timeout_ms(default_timeout_ms: u64, override_ms: u64) -> u64 {
    if override_ms != 0 {
        override_ms
    } else {
        default_timeout_ms.saturating_mul(2)
    }
}

/// True for an event number in the `NV_VGPU_MSG_EVENT_*` range.
#[cfg(test)]
pub const fn is_event_number(function: u32) -> bool {
    function >= EVENT_FIRST_EVENT
}
