//! Shared bridge wire layout and region admission. Both binaries compile this file.

/// `"LLMB"` — a region that was not initialised by this module fails the check.
pub const BRIDGE_MAGIC: u32 = 0x4C4C_4D42;

/// Layout version. A helper built against another version refuses the region.
pub const BRIDGE_VERSION: u32 = 1;

/// Requests that can be queued for the helper at once.
pub const REQ_SLOTS: usize = 8;

/// Streamed chunks that can be queued for the kernel at once. Larger than the
/// request ring because several requests stream at the same time.
pub const RESP_SLOTS: usize = 32;

/// Prompt bytes carried per request. Matches `LlmRequest::prompt`.
pub const PROMPT_CAP: usize = 192;

/// Text bytes carried per chunk. Matches `LlmResponse::text`.
pub const TEXT_CAP: usize = 160;

/// Bytes the region occupies, including the struct's own tail padding.
pub const REGION_BYTES: usize = core::mem::size_of::<BridgeRegion>();

/// The region's counters and ring positions.
///
/// `req_head`/`resp_tail` are written by the kernel, `req_tail`/`resp_head` by
/// the helper. Every counter is monotonic and never reset, so a reader can
/// tell "nothing happened" from "the ring wrapped".
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BridgeHeader {
    /// [`BRIDGE_MAGIC`] once initialised.
    pub magic: u32,
    /// [`BRIDGE_VERSION`].
    pub version: u32,
    /// The kernel sets this to ask the helper to exit.
    pub stop: u32,
    /// Requests written by the kernel.
    pub req_head: u32,
    /// Requests consumed by the helper.
    pub req_tail: u32,
    /// Chunks written by the helper.
    pub resp_head: u32,
    /// Chunks consumed by the kernel.
    pub resp_tail: u32,
    /// Submissions refused because the request ring was full.
    pub req_full_refusals: u32,
    /// Chunks the helper could not queue because the response ring was full.
    pub resp_full_refusals: u32,
    /// Requests the helper forwarded to the bus.
    pub requests_published: u32,
    /// Chunks the helper forwarded from the bus.
    pub responses_forwarded: u32,
    /// Bumped by the helper every loop, so the kernel can see it is alive.
    pub helper_alive: u32,
    /// Padding to a multiple of 8 so the rings start aligned.
    pub _pad: u32,
}

/// One request travelling kernel → helper.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BridgeRequest {
    /// The id the panel allocated; the reply comes back under it.
    pub req_id: u64,
    /// Generation budget.
    pub max_tokens: u32,
    /// Mirrors `LlmRequest::flags`.
    pub flags: u32,
    /// Bytes used in `prompt`.
    pub prompt_len: u32,
    /// Padding, always zero.
    pub _pad: u32,
    /// The prompt, UTF-8, not NUL-terminated.
    pub prompt: [u8; PROMPT_CAP],
}

impl BridgeRequest {
    /// An empty request with every byte defined.
    pub const EMPTY: BridgeRequest = BridgeRequest {
        req_id: 0,
        max_tokens: 0,
        flags: 0,
        prompt_len: 0,
        _pad: 0,
        prompt: [0; PROMPT_CAP],
    };
}

/// One streamed chunk travelling helper → kernel.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BridgeResponse {
    /// Which request this belongs to.
    pub req_id: u64,
    /// Position in that request's stream.
    pub chunk_index: u32,
    /// One of the `STATUS_*` values.
    pub status: u32,
    /// Tokens generated so far, when the worker reports it.
    pub tokens: u32,
    /// Bytes used in `text`.
    pub text_len: u32,
    /// The chunk text.
    pub text: [u8; TEXT_CAP],
}

impl BridgeResponse {
    /// An empty chunk with every byte defined.
    pub const EMPTY: BridgeResponse = BridgeResponse {
        req_id: 0,
        chunk_index: 0,
        status: 0,
        tokens: 0,
        text_len: 0,
        text: [0; TEXT_CAP],
    };
}

/// The whole shared region.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BridgeRegion {
    /// Counters and ring positions.
    pub header: BridgeHeader,
    /// Kernel → helper.
    pub reqs: [BridgeRequest; REQ_SLOTS],
    /// Helper → kernel.
    pub resps: [BridgeResponse; RESP_SLOTS],
}

/// Common volatile admission check; it does not read either ring payload.
pub mod raw {
    use super::{BridgeRegion, BRIDGE_MAGIC, BRIDGE_VERSION};

    /// Whether the region was initialised by this version of the module.
    ///
    /// # Safety
    ///
    /// `region` must point to a live `BridgeRegion`.
    pub unsafe fn is_ready(region: *const BridgeRegion) -> bool {
        core::ptr::read_volatile(core::ptr::addr_of!((*region).header.magic)) == BRIDGE_MAGIC
            && core::ptr::read_volatile(core::ptr::addr_of!((*region).header.version))
                == BRIDGE_VERSION
    }
}
