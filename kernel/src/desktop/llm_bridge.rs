//! DESKTOP-7 — the kernel↔helper shuttle for the assistant's LLM traffic.
//!
//! The panel ([`crate::desktop::assistant`]) consumes events; the rings
//! (`agent/llm/request`, `agent/llm/response`) are user-space. This module is
//! the middle: a **bounded, non-blocking** shared region the kernel owns and a
//! small user helper maps, so the kernel can submit requests and collect
//! streamed chunks without ever touching `sdk/bus`.
//!
//! ```text
//!   kernel                                   helper (user space)
//!   ------                                   --------------------
//!   submit()  --->  request ring  -------->  take_request()  --> agent/llm/request
//!   poll()    <---  response ring <--------  push_response() <-- agent/llm/response
//! ```
//!
//! Both rings are single-producer / single-consumer with monotonic counters
//! used modulo the slot count, so a full ring is `(head - tail) == SLOTS` and
//! an empty one is `head == tail`. Nothing waits: a full ring is a **refusal**
//! that increments a counter in the header and returns, which is what keeps one
//! request from ever blocking another (board.md, "LLM parallelism rule"). Every
//! request carries its own `req_id` and chunks are routed by it, so any number
//! of requests can be in flight at once.
//!
//! The module is pure — plain structs, no device, no `crate::` item, no global
//! — so `xtask` host-tests the exact file through `#[path]`. The kernel side
//! reaches the region through a raw pointer (see `llm_bridge_glue`), and every
//! access there is volatile; here the accessors take `&mut`/`&` and the tests
//! drive both sides in one thread.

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

/// 4 KiB pages the region needs.
pub const REGION_PAGES: u64 = (REGION_BYTES as u64).div_ceil(4096);

/// Status values a response can carry, mirroring `LlmResponse::status`.
pub const STATUS_RUNNING: u32 = 1;
/// The reply is complete.
pub const STATUS_DONE: u32 = 2;
/// The request failed.
pub const STATUS_ERROR: u32 = 3;
/// The request was abandoned.
pub const STATUS_ABORTED: u32 = 4;
/// The request was understood and refused: the prompt does not fit the model's
/// context. `text` names the requirement and the limit, so the panel can show
/// why instead of a generic failure. Never reported as [`STATUS_ERROR`].
pub const STATUS_PROMPT_TOO_LONG: u32 = 5;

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

/// Why a bridge call refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BridgeError {
    /// The region was not initialised by this module, or is another version.
    BadRegion,
    /// The request ring is full. The submission was not queued; the caller may
    /// retry later — nothing waited and nothing else was disturbed.
    RequestsFull,
}

/// A snapshot of the counters, for a status line or a test.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg(test)]
pub struct BridgeStatus {
    /// Requests queued for the helper.
    pub requests_queued: u32,
    /// Chunks queued for the kernel.
    pub responses_queued: u32,
    /// Submissions refused because the request ring was full.
    pub req_full_refusals: u32,
    /// Chunks the helper could not queue.
    pub resp_full_refusals: u32,
    /// Requests forwarded to the bus.
    pub requests_published: u32,
    /// Chunks forwarded from the bus.
    pub responses_forwarded: u32,
    /// The helper's liveness counter.
    pub helper_alive: u32,
    /// Whether the helper has been asked to exit.
    pub stop: bool,
}

/// Initialise a region the kernel just allocated. Zeroes everything, then
/// stamps the magic and version.
pub fn init(region: &mut BridgeRegion) {
    *region = BridgeRegion {
        header: BridgeHeader {
            magic: BRIDGE_MAGIC,
            version: BRIDGE_VERSION,
            ..BridgeHeader::default()
        },
        reqs: [BridgeRequest::EMPTY; REQ_SLOTS],
        resps: [BridgeResponse::EMPTY; RESP_SLOTS],
    };
}

/// Whether `region` was initialised by this version of the module.
#[cfg(test)]
pub fn is_ready(region: &BridgeRegion) -> bool {
    region.header.magic == BRIDGE_MAGIC && region.header.version == BRIDGE_VERSION
}

/// Queue a request for the helper. Non-blocking: a full ring is
/// [`BridgeError::RequestsFull`] and increments `req_full_refusals`.
///
/// `req_id` is the caller's; this module never allocates ids, so the panel's
/// "one id per message" rule holds across the bridge.
#[cfg(test)]
pub fn submit(
    region: &mut BridgeRegion,
    req_id: u64,
    prompt: &str,
    max_tokens: u32,
    flags: u32,
) -> Result<(), BridgeError> {
    if !is_ready(region) {
        return Err(BridgeError::BadRegion);
    }
    let queued = region.header.req_head.wrapping_sub(region.header.req_tail);
    if queued as usize >= REQ_SLOTS {
        region.header.req_full_refusals = region.header.req_full_refusals.wrapping_add(1);
        return Err(BridgeError::RequestsFull);
    }
    let slot = (region.header.req_head as usize) % REQ_SLOTS;
    let mut request = BridgeRequest::EMPTY;
    request.req_id = req_id;
    request.max_tokens = max_tokens;
    request.flags = flags;
    let bytes = prompt.as_bytes();
    let len = bytes.len().min(PROMPT_CAP);
    request.prompt[..len].copy_from_slice(&bytes[..len]);
    request.prompt_len = len as u32;
    region.reqs[slot] = request;
    region.header.req_head = region.header.req_head.wrapping_add(1);
    Ok(())
}

/// Take the oldest queued request, or `None` when the ring is empty. The
/// helper's half of the request ring.
#[cfg(test)]
pub fn take_request(region: &mut BridgeRegion) -> Option<BridgeRequest> {
    if !is_ready(region) || region.header.req_head == region.header.req_tail {
        return None;
    }
    let slot = (region.header.req_tail as usize) % REQ_SLOTS;
    let request = region.reqs[slot];
    region.header.req_tail = region.header.req_tail.wrapping_add(1);
    Some(request)
}

/// Queue a chunk for the kernel. Returns `false` — and increments
/// `resp_full_refusals` — when the response ring is full; the caller keeps the
/// chunk and retries, because dropping a chunk loses tokens.
#[cfg(test)]
pub fn push_response(region: &mut BridgeRegion, response: &BridgeResponse) -> bool {
    if !is_ready(region) {
        return false;
    }
    let queued = region
        .header
        .resp_head
        .wrapping_sub(region.header.resp_tail);
    if queued as usize >= RESP_SLOTS {
        region.header.resp_full_refusals = region.header.resp_full_refusals.wrapping_add(1);
        return false;
    }
    let slot = (region.header.resp_head as usize) % RESP_SLOTS;
    let mut record = *response;
    if record.text_len as usize > TEXT_CAP {
        record.text_len = TEXT_CAP as u32;
    }
    region.resps[slot] = record;
    region.header.resp_head = region.header.resp_head.wrapping_add(1);
    true
}

/// Take the oldest queued chunk, or `None` when the ring is empty. The kernel's
/// half of the response ring.
#[cfg(test)]
pub fn poll_response(region: &mut BridgeRegion) -> Option<BridgeResponse> {
    if !is_ready(region) || region.header.resp_head == region.header.resp_tail {
        return None;
    }
    let slot = (region.header.resp_tail as usize) % RESP_SLOTS;
    let response = region.resps[slot];
    region.header.resp_tail = region.header.resp_tail.wrapping_add(1);
    Some(response)
}

/// The counters, for a status line or a test.
#[cfg(test)]
pub fn status(region: &BridgeRegion) -> BridgeStatus {
    BridgeStatus {
        requests_queued: region.header.req_head.wrapping_sub(region.header.req_tail),
        responses_queued: region
            .header
            .resp_head
            .wrapping_sub(region.header.resp_tail),
        req_full_refusals: region.header.req_full_refusals,
        resp_full_refusals: region.header.resp_full_refusals,
        requests_published: region.header.requests_published,
        responses_forwarded: region.header.responses_forwarded,
        helper_alive: region.header.helper_alive,
        stop: region.header.stop != 0,
    }
}

/// The prompt bytes of a request, clamped to what it claims.
///
/// The helper binary (`x86_64-unknown-none`) reads these bytes. The UEFI
/// kernel writes the prompt in [`raw::submit`] and does not call this.
#[cfg(not(target_os = "uefi"))]
pub fn request_prompt(request: &BridgeRequest) -> &[u8] {
    let len = (request.prompt_len as usize).min(PROMPT_CAP);
    &request.prompt[..len]
}

/// The text bytes of a chunk, clamped to what it claims.
pub fn response_text(response: &BridgeResponse) -> &[u8] {
    let len = (response.text_len as usize).min(TEXT_CAP);
    &response.text[..len]
}

/// The same protocol through **raw pointers**, for the two sides that share the
/// region while both are alive.
///
/// The accessors above take `&mut`/`&` and are for a single owner: the host
/// tests drive both halves in one thread. A live bridge has two owners on two
/// CPUs, and a `&mut BridgeRegion` over memory another CPU writes is `noalias`
/// to the compiler — it may keep the other side's fields in registers across a
/// loop that never passes the pointer into a call, and it may reorder a slot
/// store against the index that publishes it. x86 TSO repairs neither.
///
/// So every access here is a `read_volatile`/`write_volatile` on a place
/// expression (no intermediate reference is formed), and every publish writes
/// the **slot first, then the index**. [`init`] runs before the other side
/// exists and stays a plain store.
///
/// # Safety
///
/// Every function here takes a pointer to a live `BridgeRegion` that both sides
/// keep mapped for the duration of the call. The field split is the protocol's:
/// the kernel writes `req_head`, `resp_tail`, `req_full_refusals`, `stop` and
/// `reqs[]`; the helper writes `req_tail`, `resp_head`, `requests_published`,
/// `responses_forwarded`, `resp_full_refusals`, `helper_alive` and `resps[]`.
pub mod raw {
    use super::{
        BridgeError, BridgeHeader, BridgeRegion, BridgeRequest, BridgeResponse, BRIDGE_MAGIC,
        BRIDGE_VERSION, PROMPT_CAP, REQ_SLOTS, RESP_SLOTS, TEXT_CAP,
    };
    // `raw::status` (below) is test-only, and so is `BridgeStatus` itself: a
    // non-test build compiles this module (kernel `desktop::llm_bridge` and the
    // helper through `#[path]`), so the import is gated to match.
    #[cfg(test)]
    use super::BridgeStatus;

    /// A volatile snapshot of the whole header: one read per tick, so no
    /// decision can use a value the compiler cached earlier.
    ///
    /// # Safety
    ///
    /// `region` must point to a live `BridgeRegion`.
    pub unsafe fn header(region: *const BridgeRegion) -> BridgeHeader {
        core::ptr::read_volatile(core::ptr::addr_of!((*region).header))
    }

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

    /// Ask the other side to exit, or clear the request.
    ///
    /// # Safety
    ///
    /// `region` must point to a live `BridgeRegion`.
    pub unsafe fn set_stop(region: *mut BridgeRegion, stop: bool) {
        core::ptr::write_volatile(
            core::ptr::addr_of_mut!((*region).header.stop),
            u32::from(stop),
        );
    }

    /// Whether the other side has asked this one to exit.
    ///
    /// The helper polls this. The UEFI kernel sets the flag with `set_stop`.
    ///
    /// # Safety
    ///
    /// `region` must point to a live `BridgeRegion`.
    #[cfg(not(target_os = "uefi"))]
    pub unsafe fn stop_requested(region: *const BridgeRegion) -> bool {
        core::ptr::read_volatile(core::ptr::addr_of!((*region).header.stop)) != 0
    }

    /// Which counter [`bump`] increments. The kernel owns `ReqFullRefusals`;
    /// the helper owns the other four.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Counter {
        /// Submissions refused because the request ring was full.
        ReqFullRefusals,
        /// Requests the helper forwarded to the bus.
        RequestsPublished,
        /// Chunks the helper forwarded from the bus.
        ResponsesForwarded,
        /// Chunks the helper could not queue.
        RespFullRefusals,
        /// The helper's liveness counter.
        HelperAlive,
    }

    /// Increment one counter as a volatile read-modify-write.
    ///
    /// # Safety
    ///
    /// `region` must point to a live `BridgeRegion`, and the caller must own
    /// the counter it bumps.
    pub unsafe fn bump(region: *mut BridgeRegion, counter: Counter) {
        let field = match counter {
            Counter::ReqFullRefusals => {
                core::ptr::addr_of_mut!((*region).header.req_full_refusals)
            }
            Counter::RequestsPublished => {
                core::ptr::addr_of_mut!((*region).header.requests_published)
            }
            Counter::ResponsesForwarded => {
                core::ptr::addr_of_mut!((*region).header.responses_forwarded)
            }
            Counter::RespFullRefusals => {
                core::ptr::addr_of_mut!((*region).header.resp_full_refusals)
            }
            Counter::HelperAlive => core::ptr::addr_of_mut!((*region).header.helper_alive),
        };
        let value = core::ptr::read_volatile(field);
        core::ptr::write_volatile(field, value.wrapping_add(1));
    }

    /// Queue a request for the helper. Same contract as [`super::submit`]: a
    /// full ring is [`BridgeError::RequestsFull`] and counts a refusal.
    ///
    /// # Safety
    ///
    /// `region` must point to a live `BridgeRegion`, and the caller must be the
    /// request ring's only producer.
    pub unsafe fn submit(
        region: *mut BridgeRegion,
        req_id: u64,
        prompt: &str,
        max_tokens: u32,
        flags: u32,
    ) -> Result<(), BridgeError> {
        if !is_ready(region) {
            return Err(BridgeError::BadRegion);
        }
        let head = core::ptr::read_volatile(core::ptr::addr_of!((*region).header.req_head));
        let tail = core::ptr::read_volatile(core::ptr::addr_of!((*region).header.req_tail));
        if head.wrapping_sub(tail) as usize >= REQ_SLOTS {
            bump(region, Counter::ReqFullRefusals);
            return Err(BridgeError::RequestsFull);
        }
        let slot = (head as usize) % REQ_SLOTS;
        let mut request = BridgeRequest::EMPTY;
        request.req_id = req_id;
        request.max_tokens = max_tokens;
        request.flags = flags;
        let bytes = prompt.as_bytes();
        let len = bytes.len().min(PROMPT_CAP);
        request.prompt[..len].copy_from_slice(&bytes[..len]);
        request.prompt_len = len as u32;
        // The slot first, then the index that publishes it.
        let slots = core::ptr::addr_of_mut!((*region).reqs) as *mut BridgeRequest;
        core::ptr::write_volatile(slots.add(slot), request);
        core::ptr::write_volatile(
            core::ptr::addr_of_mut!((*region).header.req_head),
            head.wrapping_add(1),
        );
        Ok(())
    }

    /// Take the oldest queued request. The helper's half of the request ring.
    ///
    /// The helper is that consumer. The UEFI kernel is the producer.
    ///
    /// # Safety
    ///
    /// `region` must point to a live `BridgeRegion`, and the caller must be the
    /// request ring's only consumer.
    #[cfg(not(target_os = "uefi"))]
    pub unsafe fn take_request(region: *mut BridgeRegion) -> Option<BridgeRequest> {
        if !is_ready(region) {
            return None;
        }
        let head = core::ptr::read_volatile(core::ptr::addr_of!((*region).header.req_head));
        let tail = core::ptr::read_volatile(core::ptr::addr_of!((*region).header.req_tail));
        if head == tail {
            return None;
        }
        let slot = (tail as usize) % REQ_SLOTS;
        let slots = core::ptr::addr_of!((*region).reqs) as *const BridgeRequest;
        let request = core::ptr::read_volatile(slots.add(slot));
        core::ptr::write_volatile(
            core::ptr::addr_of_mut!((*region).header.req_tail),
            tail.wrapping_add(1),
        );
        Some(request)
    }

    /// Queue a chunk for the kernel. `false` when the response ring is full;
    /// the caller keeps the chunk and retries.
    ///
    /// The helper is that producer. The UEFI kernel drains the ring with
    /// `poll_response`.
    ///
    /// # Safety
    ///
    /// `region` must point to a live `BridgeRegion`, and the caller must be the
    /// response ring's only producer.
    #[cfg(not(target_os = "uefi"))]
    pub unsafe fn push_response(region: *mut BridgeRegion, response: &BridgeResponse) -> bool {
        if !is_ready(region) {
            return false;
        }
        let head = core::ptr::read_volatile(core::ptr::addr_of!((*region).header.resp_head));
        let tail = core::ptr::read_volatile(core::ptr::addr_of!((*region).header.resp_tail));
        if head.wrapping_sub(tail) as usize >= RESP_SLOTS {
            bump(region, Counter::RespFullRefusals);
            return false;
        }
        let slot = (head as usize) % RESP_SLOTS;
        let mut record = *response;
        if record.text_len as usize > TEXT_CAP {
            record.text_len = TEXT_CAP as u32;
        }
        let slots = core::ptr::addr_of_mut!((*region).resps) as *mut BridgeResponse;
        core::ptr::write_volatile(slots.add(slot), record);
        core::ptr::write_volatile(
            core::ptr::addr_of_mut!((*region).header.resp_head),
            head.wrapping_add(1),
        );
        true
    }

    /// Take the oldest queued chunk. The kernel's half of the response ring.
    ///
    /// # Safety
    ///
    /// `region` must point to a live `BridgeRegion`, and the caller must be the
    /// response ring's only consumer.
    pub unsafe fn poll_response(region: *mut BridgeRegion) -> Option<BridgeResponse> {
        if !is_ready(region) {
            return None;
        }
        let head = core::ptr::read_volatile(core::ptr::addr_of!((*region).header.resp_head));
        let tail = core::ptr::read_volatile(core::ptr::addr_of!((*region).header.resp_tail));
        if head == tail {
            return None;
        }
        let slot = (tail as usize) % RESP_SLOTS;
        let slots = core::ptr::addr_of!((*region).resps) as *const BridgeResponse;
        let response = core::ptr::read_volatile(slots.add(slot));
        core::ptr::write_volatile(
            core::ptr::addr_of_mut!((*region).header.resp_tail),
            tail.wrapping_add(1),
        );
        Some(response)
    }

    /// The counters, read from a volatile snapshot of the header.
    ///
    /// # Safety
    ///
    /// `region` must point to a live `BridgeRegion`.
    #[cfg(test)]
    pub unsafe fn status(region: *const BridgeRegion) -> BridgeStatus {
        let header = header(region);
        BridgeStatus {
            requests_queued: header.req_head.wrapping_sub(header.req_tail),
            responses_queued: header.resp_head.wrapping_sub(header.resp_tail),
            req_full_refusals: header.req_full_refusals,
            resp_full_refusals: header.resp_full_refusals,
            requests_published: header.requests_published,
            responses_forwarded: header.responses_forwarded,
            helper_alive: header.helper_alive,
            stop: header.stop != 0,
        }
    }
}
