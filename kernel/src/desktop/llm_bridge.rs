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
//! This entry compiles only kernel-owned operations and the shared wire layout
//! in `llm_bridge/protocol.rs`. The helper compiles `llm_bridge/helper.rs`
//! instead. Host tests import both sides against one instance of the protocol
//! types and retain the safe, single-owner reference operations below.
//! Live-region accesses use raw pointers and volatile reads/writes.

#[path = "llm_bridge/protocol.rs"]
pub mod protocol;
pub use protocol::{
    BridgeHeader, BridgeRegion, BridgeRequest, BridgeResponse, BRIDGE_MAGIC, BRIDGE_VERSION,
    PROMPT_CAP, REGION_BYTES, REQ_SLOTS, RESP_SLOTS, TEXT_CAP,
};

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
        BridgeError, BridgeHeader, BridgeRegion, BridgeRequest, BridgeResponse, PROMPT_CAP,
        REQ_SLOTS, RESP_SLOTS,
    };
    // `raw::status` (below) is test-only, and so is `BridgeStatus` itself: a
    // kernel build compiles this module without the host-only snapshot type,
    // so the import is gated to match.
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

    pub use super::protocol::raw::is_ready;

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

    /// Which kernel-owned counter [`bump`] increments.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Counter {
        /// Submissions refused because the request ring was full.
        ReqFullRefusals,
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
        };
        let value = core::ptr::read_volatile(field);
        core::ptr::write_volatile(field, value.wrapping_add(1));
    }

    /// Queue a request for the helper. A full ring is
    /// [`BridgeError::RequestsFull`] and counts a refusal.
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
