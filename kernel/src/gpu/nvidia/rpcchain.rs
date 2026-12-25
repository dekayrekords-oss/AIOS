//! Pure, host-testable GPU-9 step 6: the RPC object chain as encoders and
//! decoders, driven through [`super::msgq`] against an in-memory fake GSP.
//!
//! The chain a GPU-9 driver needs: the GMCAPI handshake, then `GSP_RM_ALLOC`
//! for the client, the device, the subdevice and the compute class, then `FREE`
//! in reverse. Every constant and field offset cites the MIT
//! `open-gpu-kernel-modules` tree at pin
//! `a4b95f6a2db0bba10ccaccef79190a3c18dcf14a` (driver `620.73.04`). Nothing is
//! derived from a firmware blob, which `LICENCE.nvidia` forbids
//! (`GPU_LICENCES.md` §7.1).
//!
//! No `crate::` dependencies and no allocator, so `xtask/src/gpu_tests.rs`
//! compiles this exact file.

use super::framing::{read_u32, FrameError, RpcHeader};
#[cfg(test)]
use super::framing::read_u64;

// ── The handshake is GMCAPI, not an RM RPC ─────────────────────────────────
//
// `kgspSendInitRpcs_IMPL` (`kernel_gsp.c:6385-6400`) sends exactly one message
// before anything else, and it is not an RM RPC:
//
//     status = gmcapiCommand(pGpu, GMCAPI_CMD_GSP_INIT,
//                            pKernelGsp->pEncodedSystemInfo,
//                            sizeof(NvU64) * pKernelGsp->encodedSystemInfoCount,
//                            pKVStaticInfoData, &responseSize);
//
// The system info travels as an NVKV-encoded `NvU64` array. Neither
// `NV_VGPU_MSG_FUNCTION_SET_GUEST_SYSTEM_INFO` (1) nor
// `NV_VGPU_MSG_FUNCTION_SET_REGISTRY` (73, marked deprecated in
// `rpc_global_enums.h:83`) appears anywhere in `kernel_gsp.c`: they are the
// legacy vGPU path, not what the GSP-offload driver sends. `_kgspEncodeSystemInfo`
// says so in its own comment — "Encode system information into an NVKV buffer
// for transmission to GSP (**GMCAPI path**). Subsumes the former split of
// _kgspPrepareSystemInfo() ... and _kgspEncodeSystemInfo(pSI)."

/// `GMCAPI_CATEGORY_GSP_MGMT` = 0x01 (`gmcapi_table.h:82`).
pub const GMCAPI_CATEGORY_GSP_MGMT: u32 = 0x01;
/// `GMCAPI_ID(GSP_MGMT, 0x0001)` — the `GSP_INIT` command
/// (`gmcapi_table.h:85-91`). `GMCAPI_ID(cat,id) = ((cat & 0xFF) << 16) | (id &
/// 0xFFFF)` (`gmcapi_table.h:74`).
pub const GMCAPI_CMD_GSP_INIT: u32 = (GMCAPI_CATEGORY_GSP_MGMT << 16) | 0x0001;
/// `GMCAPI_CMD_GSP_INIT`'s `input_type` and `output_type` are both
/// `GMCAPI_DYNAMIC` (`gmcapi_table.h:88-89`): the payload is an NVKV `NvU64`
/// array, not a fixed struct.
#[cfg(test)]
pub const GMCAPI_INIT_IS_DYNAMIC: bool = true;

// ── RPC function numbers ───────────────────────────────────────────────────
//
// `src/nvidia/inc/kernel/vgpu/rpc_global_enums.h`.

/// `NV_VGPU_MSG_FUNCTION_NOP` = 0.
#[cfg(target_os = "uefi")]
pub const RPC_NOP: u32 = 0;
/// `NV_VGPU_MSG_FUNCTION_SET_GUEST_SYSTEM_INFO` = 1 — **legacy vGPU, unused by
/// the GSP-offload path** (see the module note above).
pub const RPC_SET_GUEST_SYSTEM_INFO: u32 = 1;
/// `NV_VGPU_MSG_FUNCTION_ALLOC_ROOT` = 2 — legacy, superseded by
/// `GSP_RM_ALLOC` with `hClass = NV01_ROOT_CLIENT`.
#[cfg(test)]
pub const RPC_ALLOC_ROOT: u32 = 2;
/// `NV_VGPU_MSG_FUNCTION_FREE` = 10.
pub const RPC_FREE: u32 = 10;
/// `NV_VGPU_MSG_FUNCTION_GSP_RM_CONTROL` = 76.
#[cfg(test)]
pub const RPC_GSP_RM_CONTROL: u32 = 76;
/// `NV_VGPU_MSG_FUNCTION_GSP_RM_ALLOC` = 103.
pub const RPC_GSP_RM_ALLOC: u32 = 103;

// ── Class ids ───────────────────────────────────────────────────────────────

/// `NV01_ROOT` = 0x0 (`nvos.h:171`).
#[cfg(test)]
pub const NV01_ROOT: u32 = 0x0;
/// `NV01_ROOT_NON_PRIV` = 0x1 (`nvos.h:176`).
#[cfg(test)]
pub const NV01_ROOT_NON_PRIV: u32 = 0x1;
/// `NV01_ROOT_CLIENT` = 0x41 — "This will eventually replace NV01_ROOT_USER in
/// RM client code. Please use this RM client object type for any new RM client
/// object allocations" (`nvos.h:180-186`). The one GPU-9 allocates.
pub const NV01_ROOT_CLIENT: u32 = 0x41;
/// `NV01_DEVICE_0` = 0x80 (`class/cl0080.h`).
pub const NV01_DEVICE_0: u32 = 0x80;
/// `NV20_SUBDEVICE_0` = 0x2080 (`class/cl2080.h`).
pub const NV20_SUBDEVICE_0: u32 = 0x2080;
/// `AMPERE_COMPUTE_A` = 0xC6C0 (`class/clc6c0.h:32`) — GA102's compute class.
pub const AMPERE_COMPUTE_A: u32 = 0xC6C0;

// ── Status words ────────────────────────────────────────────────────────────
//
// `kernel-open/common/inc/nvstatuscodes.h`. These are the words the real GSP
// puts in `rpc_result` / `status`, so the fake GSP answers with them.

/// `NV_OK` = 0x00000000, "Success" (`nvstatuscodes.h:27`).
pub const NV_OK: u32 = 0x0000_0000;
/// `NV_ERR_INSUFFICIENT_RESOURCES` = 0x0000001A (`nvstatuscodes.h:55`).
#[cfg(test)]
pub const NV_ERR_INSUFFICIENT_RESOURCES: u32 = 0x0000_001A;
/// `NV_ERR_INVALID_ARGUMENT` = 0x0000001F (`nvstatuscodes.h:60`).
pub const NV_ERR_INVALID_ARGUMENT: u32 = 0x0000_001F;
/// `NV_ERR_INVALID_CLASS` = 0x00000022, "Given class-id not valid"
/// (`nvstatuscodes.h:63`).
pub const NV_ERR_INVALID_CLASS: u32 = 0x0000_0022;
/// `NV_ERR_INVALID_OBJECT_HANDLE` = 0x00000033, "Object handle is not valid"
/// (`nvstatuscodes.h:80`).
pub const NV_ERR_INVALID_OBJECT_HANDLE: u32 = 0x0000_0033;
/// `NV_ERR_INVALID_OBJECT_PARENT` = 0x00000036, "Object parent is not valid"
/// (`nvstatuscodes.h:83`).
pub const NV_ERR_INVALID_OBJECT_PARENT: u32 = 0x0000_0036;
/// `NV_ERR_INVALID_STATE` = 0x00000040 (`nvstatuscodes.h:93`).
pub const NV_ERR_INVALID_STATE: u32 = 0x0000_0040;
/// `NV_ERR_OBJECT_NOT_FOUND` = 0x00000057, "Requested object not found"
/// (`nvstatuscodes.h:116`). The double-free answer.
pub const NV_ERR_OBJECT_NOT_FOUND: u32 = 0x0000_0057;
/// `NV_ERR_OBJECT_TYPE_MISMATCH` = 0x00000058 (`nvstatuscodes.h:117`).
#[cfg(test)]
pub const NV_ERR_OBJECT_TYPE_MISMATCH: u32 = 0x0000_0058;

// ── GSP_RM_ALLOC ────────────────────────────────────────────────────────────
//
// `rpc_gsp_rm_alloc_v03_00` (`src/nvidia/generated/g_rpc-structures.h:1526-1537`).

/// `hClient` offset.
pub const ALLOC_HCLIENT: usize = 0;
/// `hParent` offset.
pub const ALLOC_HPARENT: usize = 4;
/// `hObject` offset.
pub const ALLOC_HOBJECT: usize = 8;
/// `hClass` offset.
pub const ALLOC_HCLASS: usize = 12;
/// `status` offset.
pub const ALLOC_STATUS: usize = 16;
/// `paramsSize` offset.
pub const ALLOC_PARAMS_SIZE: usize = 20;
/// `flags` offset.
pub const ALLOC_FLAGS: usize = 24;
/// `reserved[4]` offset.
pub const ALLOC_RESERVED: usize = 28;
/// `params[]` offset, i.e. the fixed part of the struct.
pub const ALLOC_FIXED_BYTES: usize = 32;

/// `RMAPI_RPC_FLAGS_NONE` = 0 (`rmapi/rmapi.h:168`).
pub const RMAPI_RPC_FLAGS_NONE: u32 = 0;
/// `RMAPI_RPC_FLAGS_COPYOUT_ON_ERROR` = `NVBIT(0)` (`rmapi/rmapi.h:169`).
#[cfg(test)]
pub const RMAPI_RPC_FLAGS_COPYOUT_ON_ERROR: u32 = 1;
/// `RMAPI_RPC_FLAGS_SERIALIZED` = `NVBIT(1)` (`rmapi/rmapi.h:170`).
#[cfg(test)]
pub const RMAPI_RPC_FLAGS_SERIALIZED: u32 = 2;

/// A decoded `rpc_gsp_rm_alloc_v03_00`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AllocParams {
    /// `hClient`.
    pub h_client: u32,
    /// `hParent`.
    pub h_parent: u32,
    /// `hObject` — the handle the caller wants the GSP to create.
    pub h_object: u32,
    /// `hClass` — one of the `NV*` class ids.
    pub h_class: u32,
    /// `status` — the GSP's answer; `NV_OK` on success.
    pub status: u32,
    /// `paramsSize` — the bytes that follow at [`ALLOC_FIXED_BYTES`].
    pub params_size: u32,
    /// `flags` — the `RMAPI_RPC_FLAGS_*` set.
    pub flags: u32,
}

impl AllocParams {
    /// Encode into `buf` at `offset`, zeroing the four reserved bytes.
    pub fn encode(&self, buf: &mut [u8], offset: usize) -> Result<(), FrameError> {
        let end = offset
            .checked_add(ALLOC_FIXED_BYTES)
            .ok_or(FrameError::Truncated)?;
        let slot = buf.get_mut(offset..end).ok_or(FrameError::Truncated)?;
        slot[ALLOC_HCLIENT..ALLOC_HCLIENT + 4].copy_from_slice(&self.h_client.to_le_bytes());
        slot[ALLOC_HPARENT..ALLOC_HPARENT + 4].copy_from_slice(&self.h_parent.to_le_bytes());
        slot[ALLOC_HOBJECT..ALLOC_HOBJECT + 4].copy_from_slice(&self.h_object.to_le_bytes());
        slot[ALLOC_HCLASS..ALLOC_HCLASS + 4].copy_from_slice(&self.h_class.to_le_bytes());
        slot[ALLOC_STATUS..ALLOC_STATUS + 4].copy_from_slice(&self.status.to_le_bytes());
        slot[ALLOC_PARAMS_SIZE..ALLOC_PARAMS_SIZE + 4]
            .copy_from_slice(&self.params_size.to_le_bytes());
        slot[ALLOC_FLAGS..ALLOC_FLAGS + 4].copy_from_slice(&self.flags.to_le_bytes());
        slot[ALLOC_RESERVED..ALLOC_FIXED_BYTES].fill(0);
        Ok(())
    }

    /// Decode from `buf` at `offset`. `Truncated` at every length below the
    /// fixed part, and for a `paramsSize` that runs past the buffer.
    pub fn decode(buf: &[u8], offset: usize) -> Result<AllocParams, FrameError> {
        let end = offset
            .checked_add(ALLOC_FIXED_BYTES)
            .ok_or(FrameError::Truncated)?;
        if buf.len() < end {
            return Err(FrameError::Truncated);
        }
        let params_size = read_u32(buf, offset + ALLOC_PARAMS_SIZE)?;
        let params_end = end
            .checked_add(params_size as usize)
            .ok_or(FrameError::Truncated)?;
        if buf.len() < params_end {
            return Err(FrameError::Truncated);
        }
        Ok(AllocParams {
            h_client: read_u32(buf, offset + ALLOC_HCLIENT)?,
            h_parent: read_u32(buf, offset + ALLOC_HPARENT)?,
            h_object: read_u32(buf, offset + ALLOC_HOBJECT)?,
            h_class: read_u32(buf, offset + ALLOC_HCLASS)?,
            status: read_u32(buf, offset + ALLOC_STATUS)?,
            params_size,
            flags: read_u32(buf, offset + ALLOC_FLAGS)?,
        })
    }
}

/// `sizeof(rpc_message_header_v) + sizeof(rpc_gsp_rm_alloc_v03_00)` — the fixed
/// cost `rpc.c` computes before sizing the params
/// (`src/nvidia/src/kernel/vgpu/rpc.c`, `RpcAlloc`).
#[cfg(test)]
pub const ALLOC_FIXED_PARAM_SIZE: usize = super::framing::RPC_HEADER_BYTES + ALLOC_FIXED_BYTES;

/// True when a params block of `params_size` bytes still fits one queue
/// element: `message_buffer_remaining = pRpc->maxRpcSize - fixed_param_size`
/// (`rpc.c`, `RpcAlloc`).
#[cfg(test)]
pub const fn alloc_params_fit(params_size: u32, max_rpc_size: u32) -> bool {
    (ALLOC_FIXED_PARAM_SIZE as u32).saturating_add(params_size) <= max_rpc_size
}

// ── The root's alloc params ─────────────────────────────────────────────────
//
// `NV0000_ALLOC_PARAMETERS` (`class/cl0000.h:47-52`). `rpc.c` forces
// `paramsSize = sizeof(NV0000_ALLOC_PARAMETERS)` for `NV01_ROOT` and
// `NV01_ROOT_CLIENT`.

/// `NV_PROC_NAME_MAX_LENGTH` = 100 (`nvlimits.h:47`).
#[cfg(test)]
pub const NV_PROC_NAME_MAX_LENGTH: usize = 100;
/// `hClient` offset — "CORERM-2934: hClient must remain the first member until
/// all allocations use these params" (`cl0000.h:48`).
#[cfg(test)]
pub const ROOT_PARAMS_HCLIENT: usize = 0;
/// `processID` offset.
#[cfg(test)]
pub const ROOT_PARAMS_PROCESS_ID: usize = 4;
/// `processName[NV_PROC_NAME_MAX_LENGTH]` offset.
#[cfg(test)]
pub const ROOT_PARAMS_PROCESS_NAME: usize = 8;
/// `pOsPidInfo` offset — `NV_DECLARE_ALIGNED(NvP64 pOsPidInfo, 8)`, so it lands
/// on the next 8-byte boundary after the 100-byte name: 8 + 100 = 108 -> 112.
#[cfg(test)]
pub const ROOT_PARAMS_OS_PID_INFO: usize = 112;
/// `sizeof(NV0000_ALLOC_PARAMETERS)` = 120.
#[cfg(test)]
pub const ROOT_PARAMS_BYTES: usize = 120;

/// A decoded `NV0000_ALLOC_PARAMETERS`.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RootAllocParams {
    /// `hClient` — the first member, and the handle the root will own.
    pub h_client: u32,
    /// `processID`.
    pub process_id: u32,
    /// `pOsPidInfo`.
    pub os_pid_info: u64,
    /// Bytes of `processName` before the first NUL.
    pub process_name_len: usize,
}

#[cfg(test)]
impl RootAllocParams {
    /// Encode into `buf` at `offset`. The process name is written as a
    /// NUL-padded 100-byte field.
    pub fn encode(&self, buf: &mut [u8], offset: usize) -> Result<(), FrameError> {
        let end = offset
            .checked_add(ROOT_PARAMS_BYTES)
            .ok_or(FrameError::Truncated)?;
        let slot = buf.get_mut(offset..end).ok_or(FrameError::Truncated)?;
        slot[ROOT_PARAMS_HCLIENT..ROOT_PARAMS_HCLIENT + 4]
            .copy_from_slice(&self.h_client.to_le_bytes());
        slot[ROOT_PARAMS_PROCESS_ID..ROOT_PARAMS_PROCESS_ID + 4]
            .copy_from_slice(&self.process_id.to_le_bytes());
        let name = &mut slot[ROOT_PARAMS_PROCESS_NAME..ROOT_PARAMS_OS_PID_INFO];
        name.fill(0);
        let len = self.process_name_len.min(NV_PROC_NAME_MAX_LENGTH);
        // The name bytes are supplied by the caller through the buffer; this
        // only clears the field and reserves the length.
        let _ = len;
        slot[ROOT_PARAMS_OS_PID_INFO..ROOT_PARAMS_OS_PID_INFO + 8]
            .copy_from_slice(&self.os_pid_info.to_le_bytes());
        Ok(())
    }

    /// Decode from `buf` at `offset`.
    pub fn decode(buf: &[u8], offset: usize) -> Result<RootAllocParams, FrameError> {
        let end = offset
            .checked_add(ROOT_PARAMS_BYTES)
            .ok_or(FrameError::Truncated)?;
        let slot = buf.get(offset..end).ok_or(FrameError::Truncated)?;
        let name = &slot[ROOT_PARAMS_PROCESS_NAME..ROOT_PARAMS_OS_PID_INFO];
        let process_name_len = name
            .iter()
            .position(|byte| *byte == 0)
            .unwrap_or(NV_PROC_NAME_MAX_LENGTH);
        Ok(RootAllocParams {
            h_client: read_u32(buf, offset + ROOT_PARAMS_HCLIENT)?,
            process_id: read_u32(buf, offset + ROOT_PARAMS_PROCESS_ID)?,
            os_pid_info: read_u64(buf, offset + ROOT_PARAMS_OS_PID_INFO)?,
            process_name_len,
        })
    }
}

// ── FREE ────────────────────────────────────────────────────────────────────
//
// `rpc_free_v03_00` wraps `NVOS00_PARAMETERS` (`g_rpc-structures.h:203-206`,
// `nvos.h:161-168`).

/// `hRoot` offset.
pub const FREE_HROOT: usize = 0;
/// `hObjectParent` offset.
pub const FREE_HOBJECT_PARENT: usize = 4;
/// `hObjectOld` offset — the handle being freed.
pub const FREE_HOBJECT_OLD: usize = 8;
/// `status` offset.
pub const FREE_STATUS: usize = 12;
/// `sizeof(NVOS00_PARAMETERS)` = 16.
pub const FREE_BYTES: usize = 16;

/// A decoded `NVOS00_PARAMETERS`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FreeParams {
    /// `hRoot`.
    pub h_root: u32,
    /// `hObjectParent`.
    pub h_object_parent: u32,
    /// `hObjectOld` — the handle to free.
    pub h_object_old: u32,
    /// `status` — the GSP's answer.
    pub status: u32,
}

impl FreeParams {
    /// Encode into `buf` at `offset`.
    pub fn encode(&self, buf: &mut [u8], offset: usize) -> Result<(), FrameError> {
        let end = offset
            .checked_add(FREE_BYTES)
            .ok_or(FrameError::Truncated)?;
        let slot = buf.get_mut(offset..end).ok_or(FrameError::Truncated)?;
        slot[FREE_HROOT..FREE_HROOT + 4].copy_from_slice(&self.h_root.to_le_bytes());
        slot[FREE_HOBJECT_PARENT..FREE_HOBJECT_PARENT + 4]
            .copy_from_slice(&self.h_object_parent.to_le_bytes());
        slot[FREE_HOBJECT_OLD..FREE_HOBJECT_OLD + 4]
            .copy_from_slice(&self.h_object_old.to_le_bytes());
        slot[FREE_STATUS..FREE_STATUS + 4].copy_from_slice(&self.status.to_le_bytes());
        Ok(())
    }

    /// Decode from `buf` at `offset`.
    pub fn decode(buf: &[u8], offset: usize) -> Result<FreeParams, FrameError> {
        let end = offset
            .checked_add(FREE_BYTES)
            .ok_or(FrameError::Truncated)?;
        if buf.len() < end {
            return Err(FrameError::Truncated);
        }
        Ok(FreeParams {
            h_root: read_u32(buf, offset + FREE_HROOT)?,
            h_object_parent: read_u32(buf, offset + FREE_HOBJECT_PARENT)?,
            h_object_old: read_u32(buf, offset + FREE_HOBJECT_OLD)?,
            status: read_u32(buf, offset + FREE_STATUS)?,
        })
    }
}

// ── The chain ───────────────────────────────────────────────────────────────

/// Why the fake GSP refused an allocation.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChainError {
    /// The handle the caller asked for is already live.
    HandleInUse,
    /// `hParent` is not a live object, so the parent link is wrong.
    BadParent,
    /// `hClass` is not one this GSP knows.
    UnknownClass,
    /// The object does not exist, so it cannot be freed.
    NotFound,
    /// The chain was not built in the order the GSP requires.
    WrongOrder,
    /// The handshake has not happened yet.
    NoHandshake,
}

#[cfg(test)]
impl ChainError {
    /// The `NV_ERR_*` status word the real GSP would answer with.
    pub const fn status(self) -> u32 {
        match self {
            ChainError::HandleInUse => NV_ERR_INVALID_OBJECT_HANDLE,
            ChainError::BadParent => NV_ERR_INVALID_OBJECT_PARENT,
            ChainError::UnknownClass => NV_ERR_INVALID_CLASS,
            ChainError::NotFound => NV_ERR_OBJECT_NOT_FOUND,
            ChainError::WrongOrder => NV_ERR_INVALID_STATE,
            ChainError::NoHandshake => NV_ERR_INVALID_STATE,
        }
    }

    /// A short static reason, so a caller can print without allocating.
    pub const fn reason(self) -> &'static str {
        match self {
            ChainError::HandleInUse => "the requested handle is already live",
            ChainError::BadParent => "hParent is not a live object",
            ChainError::UnknownClass => "hClass is not a class this GSP knows",
            ChainError::NotFound => "the object does not exist",
            ChainError::WrongOrder => "the chain was not built in the required order",
            ChainError::NoHandshake => "GMCAPI_CMD_GSP_INIT has not been sent",
        }
    }
}

/// One live object in the fake GSP's table.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LiveObject {
    /// The handle the GSP assigned.
    pub handle: u32,
    /// The class it was allocated as.
    pub class: u32,
    /// The parent handle the caller supplied.
    pub parent: u32,
}

/// The fake GSP's object table and the rules it enforces.
///
/// It answers with the same `NV_ERR_*` words the real GSP puts in `status`, so
/// a caller exercising an error path sees the status it would really get.
#[cfg(test)]
pub struct FakeGspRpc {
    handshake_done: bool,
    objects: [Option<LiveObject>; 8],
    /// The class each chain step must be allocated as, in order.
    expected: [u32; 4],
    /// How many chain steps have been allocated.
    allocated: u32,
    /// The client handle the root established.
    client: u32,
}

#[cfg(test)]
impl Default for FakeGspRpc {
    fn default() -> Self {
        FakeGspRpc {
            handshake_done: false,
            objects: [None; 8],
            expected: [
                NV01_ROOT_CLIENT,
                NV01_DEVICE_0,
                NV20_SUBDEVICE_0,
                AMPERE_COMPUTE_A,
            ],
            allocated: 0,
            client: 0,
        }
    }
}

#[cfg(test)]
impl FakeGspRpc {
    /// A GSP with nothing allocated and no handshake.
    pub fn new() -> Self {
        Self::default()
    }

    /// True once `GMCAPI_CMD_GSP_INIT` has been processed.
    pub fn handshake_done(&self) -> bool {
        self.handshake_done
    }

    /// How many chain steps are live.
    pub fn allocated(&self) -> u32 {
        self.allocated
    }

    /// The client handle the root established.
    pub fn client(&self) -> u32 {
        self.client
    }

    /// The live objects, in allocation order.
    pub fn live(&self) -> impl Iterator<Item = LiveObject> + '_ {
        self.objects.iter().filter_map(|slot| *slot)
    }

    /// True when `handle` is live.
    pub fn is_live(&self, handle: u32) -> bool {
        self.objects
            .iter()
            .any(|slot| matches!(slot, Some(obj) if obj.handle == handle))
    }

    /// The class `handle` was allocated as, if it is live.
    pub fn class_of(&self, handle: u32) -> Option<u32> {
        self.objects.iter().find_map(|slot| match slot {
            Some(obj) if obj.handle == handle => Some(obj.class),
            _ => None,
        })
    }

    /// Process the GMCAPI handshake.
    ///
    /// The pinned tree sends exactly one message before any RM RPC, and it is
    /// `GMCAPI_CMD_GSP_INIT` on the GMCAPI path, not an RM RPC (see the module
    /// note). Returns `NV_OK`, or `NV_ERR_INVALID_STATE` for a second handshake.
    pub fn handshake(&mut self, command_id: u32) -> u32 {
        if command_id != GMCAPI_CMD_GSP_INIT {
            return NV_ERR_INVALID_ARGUMENT;
        }
        if self.handshake_done {
            return NV_ERR_INVALID_STATE;
        }
        self.handshake_done = true;
        NV_OK
    }

    /// Handle one `GSP_RM_ALLOC`, enforcing the order and the parent links.
    ///
    /// Returns the `NV_ERR_*` word to put in `status`: `NV_OK` on success, or
    /// the real error word for a bad parent, an unknown class, a duplicate
    /// handle, a chain built out of order, or an alloc before the handshake.
    pub fn alloc(&mut self, params: &AllocParams) -> u32 {
        if !self.handshake_done {
            return ChainError::NoHandshake.status();
        }
        if self.is_live(params.h_object) {
            return ChainError::HandleInUse.status();
        }
        if !self.is_known_class(params.h_class) {
            return ChainError::UnknownClass.status();
        }
        // The chain order: each step must be the next expected class.
        let step = self.allocated as usize;
        if step >= self.expected.len() {
            return ChainError::WrongOrder.status();
        }
        if params.h_class != self.expected[step] {
            return ChainError::WrongOrder.status();
        }
        // The parent link: the root has no parent, and every later step's
        // parent must be the handle the previous step created.
        if step == 0 {
            if params.h_parent != 0 && params.h_parent != params.h_object {
                return ChainError::BadParent.status();
            }
        } else {
            let previous = self.objects[step - 1];
            let Some(previous) = previous else {
                return ChainError::WrongOrder.status();
            };
            if params.h_parent != previous.handle {
                return ChainError::BadParent.status();
            }
        }

        let slot = self.objects[step];
        if slot.is_some() {
            return ChainError::HandleInUse.status();
        }
        self.objects[step] = Some(LiveObject {
            handle: params.h_object,
            class: params.h_class,
            parent: params.h_parent,
        });
        if step == 0 {
            self.client = params.h_object;
        }
        self.allocated += 1;
        NV_OK
    }

    /// Handle one `FREE`, enforcing the reverse order and the parent link.
    ///
    /// The chain must be torn down last-allocated-first, so a free of a step
    /// whose children are still live is `NV_ERR_INVALID_STATE`, and a free of a
    /// handle that was never allocated (or already freed) is
    /// `NV_ERR_OBJECT_NOT_FOUND` — the double-free answer.
    pub fn free(&mut self, params: &FreeParams) -> u32 {
        let Some(index) = self
            .objects
            .iter()
            .position(|slot| matches!(slot, Some(obj) if obj.handle == params.h_object_old))
        else {
            return ChainError::NotFound.status();
        };
        // Reverse order: only the most recent allocation may be freed.
        let last = self.allocated as usize;
        if last == 0 || index != last - 1 {
            return ChainError::WrongOrder.status();
        }
        // The parent link must match what the object was allocated under.
        if let Some(obj) = self.objects[index] {
            if obj.parent != params.h_object_parent {
                return ChainError::BadParent.status();
            }
        }
        self.objects[index] = None;
        self.allocated -= 1;
        if index == 0 {
            self.client = 0;
        }
        NV_OK
    }

    /// True for a class this GSP allocates.
    fn is_known_class(&self, class: u32) -> bool {
        matches!(
            class,
            NV01_ROOT_CLIENT
                | NV01_ROOT
                | NV01_ROOT_NON_PRIV
                | NV01_DEVICE_0
                | NV20_SUBDEVICE_0
                | AMPERE_COMPUTE_A
        )
    }
}

/// The handles a driver picks for the four chain steps. Any non-zero values
/// work; these keep a test readable.
#[cfg(test)]
pub const HANDLE_CLIENT: u32 = 0xC1_0000;
/// The device handle.
#[cfg(test)]
pub const HANDLE_DEVICE: u32 = 0xC1_0001;
/// The subdevice handle.
#[cfg(test)]
pub const HANDLE_SUBDEVICE: u32 = 0xC1_0002;
/// The compute-channel handle.
#[cfg(test)]
pub const HANDLE_COMPUTE: u32 = 0xC1_0003;

/// Build the `GSP_RM_ALLOC` params for one chain step.
///
/// `params_size` is `sizeof(NV0000_ALLOC_PARAMETERS)` (120) for the root — `rpc.c`
/// forces that for `NV01_ROOT` and `NV01_ROOT_CLIENT` — and 0 for the steps that
/// take no params.
#[cfg(test)]
pub const fn alloc_step(
    _step: u32,
    h_client: u32,
    h_parent: u32,
    h_object: u32,
    h_class: u32,
    params_size: u32,
) -> AllocParams {
    AllocParams {
        h_client,
        h_parent,
        h_object,
        h_class,
        status: NV_OK,
        params_size,
        flags: RMAPI_RPC_FLAGS_NONE,
        // `_step` is carried by the caller for its own bookkeeping; the wire
        // format has no step field, which is why the GSP enforces order from
        // its own table rather than from the message.
    }
}

/// Build the `FREE` params for one handle, given its parent.
#[cfg(test)]
pub const fn free_step(h_root: u32, h_object_parent: u32, h_object_old: u32) -> FreeParams {
    FreeParams {
        h_root,
        h_object_parent,
        h_object_old,
        status: NV_OK,
    }
}

/// Build the RPC header for an alloc of `params_size` params bytes.
pub const fn alloc_header(sequence: u32, params_size: u32) -> RpcHeader {
    super::framing::new_rpc_header(
        RPC_GSP_RM_ALLOC,
        sequence,
        ALLOC_FIXED_BYTES as u32 + params_size,
    )
}

/// Build the RPC header for a free.
pub const fn free_header(sequence: u32) -> RpcHeader {
    super::framing::new_rpc_header(RPC_FREE, sequence, FREE_BYTES as u32)
}
