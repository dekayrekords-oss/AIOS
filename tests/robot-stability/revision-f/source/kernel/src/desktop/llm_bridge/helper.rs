//! Helper-owned bridge operations. The parent supplies the shared wire module.
//!
//! The helper consumes requests and publishes responses; it never compiles the
//! kernel producer/consumer implementation. Host tests import this same file
//! next to the kernel side, sharing one `llm_bridge_protocol` module.

use super::llm_bridge_protocol::{
    BridgeRegion, BridgeRequest, BridgeResponse, PROMPT_CAP, REQ_SLOTS, RESP_SLOTS, TEXT_CAP,
};

/// The prompt bytes of a request, clamped to what it claims.
///
/// The helper binary (`x86_64-unknown-none`) reads these bytes. The UEFI
/// kernel writes the prompt in its `raw::submit` and does not call this.
#[cfg(not(target_os = "uefi"))]
pub fn request_prompt(request: &BridgeRequest) -> &[u8] {
    let len = (request.prompt_len as usize).min(PROMPT_CAP);
    &request.prompt[..len]
}

/// Responses can arrive in a burst while the helper is attaching. Keep
/// publication in bus order, including the final DONE/ERROR for each request.
/// A blocked output must never let a later completion overtake its text.
pub struct ResponseQueue {
    batch: [BridgeResponse; 8],
    len: usize,
}

impl ResponseQueue {
    pub const fn new() -> Self {
        Self {
            batch: [BridgeResponse::EMPTY; 8],
            len: 0,
        }
    }

    /// Pull at most one batch per turn. A successful read consumes the bus
    /// slot, so only read when we have room. Never remove an unsent record.
    pub fn pump(
        &mut self,
        mut receive: impl FnMut() -> Option<BridgeResponse>,
        mut publish: impl FnMut(&BridgeResponse) -> bool,
    ) {
        while self.len < self.batch.len() {
            let Some(record) = receive() else { break };
            self.batch[self.len] = record;
            self.len += 1;
        }

        let mut sent = 0;
        while sent < self.len && publish(&self.batch[sent]) {
            sent += 1;
        }
        if sent != 0 {
            self.batch.copy_within(sent..self.len, 0);
            self.len -= sent;
        }
    }
}

/// Volatile helper access to the live region. The field ownership and
/// slot-before-index publication rules are the same as the kernel's raw API.
/// Each pointer must name a live, mapped `BridgeRegion` for the whole call.
pub mod raw {
    use super::{BridgeRegion, BridgeRequest, BridgeResponse, REQ_SLOTS, RESP_SLOTS, TEXT_CAP};
    pub use super::super::llm_bridge_protocol::raw::is_ready;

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

    /// Which helper-owned counter [`bump`] increments. These local selectors
    /// keep their original discriminants; they are not part of the wire layout.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Counter {
        /// Requests the helper forwarded to the bus.
        RequestsPublished = 1,
        /// Chunks the helper forwarded from the bus.
        ResponsesForwarded = 2,
        /// Chunks the helper could not queue.
        RespFullRefusals = 3,
        /// The helper's liveness counter.
        HelperAlive = 4,
    }

    /// Increment one counter as a volatile read-modify-write.
    ///
    /// # Safety
    ///
    /// `region` must point to a live `BridgeRegion`, and the caller must own
    /// the counter it bumps.
    pub unsafe fn bump(region: *mut BridgeRegion, counter: Counter) {
        let field = match counter {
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

}
