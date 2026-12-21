#![no_std]
#![no_main]

//! DESKTOP-7 — the assistant's LLM bridge helper.
//!
//! The kernel owns a bounded shuttle region (the shared `llm_bridge_protocol`
//! layout and the helper operations in [`llm_bridge`]). This process owns
//! the two bus topics:
//!
//! ```text
//!   kernel  --BridgeRequest-->  helper  --> agent/llm/request
//!   kernel  <--BridgeResponse--  helper  <-- agent/llm/response
//! ```
//!
//! Nothing here ever waits. Requests are forwarded the moment they appear; a
//! publish that the ring refuses is held and retried on the next loop; response
//! chunks are pushed the same way, and a full response ring is a refusal that
//! keeps the chunk rather than losing it. Every request keeps its own
//! `req_id`, so a slow one cannot hold up another — the LLM parallelism rule
//! applied to the transport.
//!
//! `run <req_data_h> <req_tail_h> <resp_data_h> <resp_tail_h> <bridge_h>`: the
//! four topic handles are kernel-created regions granted to this process; the
//! bridge handle is the shuttle. The helper opens the request topic as its
//! publisher and attaches to the response topic as its subscriber, retrying the
//! attach while no worker has initialised that topic yet — a desktop with no
//! LLM worker still forwards requests and stays alive.
//!
//! It exits when the kernel sets `stop` in the bridge header.

use aios_bus::m2::{
    topic_config, LlmRequest, LlmResponse, NO_STOP_TOKEN, REQ_FLAG_STOP_ON_EOS, TOPIC_LLM_REQUEST,
    TOPIC_LLM_RESPONSE,
};
use aios_bus::schema::SchemaExpectation;
use aios_bus::sys::{RingPublisher, RingSubscriber};
use userlib::{clock_ns, out, shm_map, shm_unmap, yield_, SHM_PROT_RW};

#[path = "../../../kernel/src/desktop/llm_bridge/protocol.rs"]
mod llm_bridge_protocol;
#[path = "../../../kernel/src/desktop/llm_bridge/helper.rs"]
mod llm_bridge;
#[path = "../../../kernel/src/desktop/llm_bridge/stop.rs"]
mod bridge_stop;

use llm_bridge::raw::{self, Counter};
use llm_bridge::request_prompt;
use llm_bridge_protocol::{
    BridgeRegion, BridgeRequest, BridgeResponse, PROMPT_CAP, REGION_BYTES, TEXT_CAP,
};

/// Requests held because the bus ring refused them. Small on purpose: a held
/// request is retried every loop, so this only has to cover one busy period.
const HOLD_REQUESTS: usize = 4;

/// Chunks held because the kernel has not drained the response ring yet.
const HOLD_RESPONSES: usize = 8;

/// How many loops between attempts to attach to the response topic while no
/// worker has initialised it.
const ATTACH_EVERY: u32 = 64;

unsafe fn arg_str<'a>(argv: *const *const u8, idx: usize) -> &'a str {
    if argv.is_null() {
        return "";
    }
    let p = *argv.add(idx);
    if p.is_null() {
        return "";
    }
    let mut n = 0usize;
    while n < 128 && *p.add(n) != 0 {
        n += 1;
    }
    core::str::from_utf8(core::slice::from_raw_parts(p, n)).unwrap_or("")
}

fn parse_u64(s: &str, default: u64) -> u64 {
    let mut value = 0u64;
    let mut seen = false;
    for b in s.bytes() {
        if !b.is_ascii_digit() {
            return default;
        }
        value = value.saturating_mul(10).saturating_add((b - b'0') as u64);
        seen = true;
    }
    if seen {
        value
    } else {
        default
    }
}

/// Build the bus record for a shuttle request. The prompt is bytes, so it
/// travels as UTF-8 with `REQ_FLAG_STOP_ON_EOS` and no prompt-token ids.
///
/// `LlmRequest` keeps the *used* prompt length in the high 16 bits of `flags`,
/// so the bytes have to be installed with `set_prompt_text`: a record whose
/// length field is zero reads back as an empty prompt, the worker tokenizes
/// nothing, and it exits 9 without serving — which looks exactly like a
/// transport failure and is not one.
fn to_bus_request(request: &BridgeRequest) -> Option<LlmRequest> {
    let mut bus = LlmRequest {
        req_id: request.req_id,
        trace_id: request.req_id,
        max_tokens: request.max_tokens,
        flags: request.flags | REQ_FLAG_STOP_ON_EOS,
        prompt: [0; 192],
        seq_id: 0,
        stop_token: NO_STOP_TOKEN,
    };
    let prompt = request_prompt(request);
    let len = prompt.len().min(PROMPT_CAP).min(bus.prompt.len());
    bus.set_prompt_text(&prompt[..len]).ok()?;
    Some(bus)
}

/// Turn a bus response into a shuttle chunk, keeping the text bytes as they
/// arrived.
fn to_bridge_response(bus: &LlmResponse) -> BridgeResponse {
    let mut chunk = BridgeResponse::EMPTY;
    chunk.req_id = bus.req_id;
    chunk.chunk_index = bus.chunk_index;
    chunk.status = bus.status;
    chunk.tokens = bus.tokens_generated;
    // `LlmResponse.text` is a fixed buffer with no length field: the text
    // ends at the first NUL, exactly as the ring's own decoder treats it.
    let len = bus
        .text
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(TEXT_CAP)
        .min(TEXT_CAP)
        .min(bus.text.len());
    chunk.text[..len].copy_from_slice(&bus.text[..len]);
    chunk.text_len = len as u32;
    chunk
}

#[no_mangle]
pub extern "C" fn prog_main(argc: isize, argv: *const *const u8) -> isize {
    if argc < 7 {
        out("llm_bridge: usage: run <req_data> <req_tail> <resp_data> <resp_tail> <bridge>\n");
        return 2;
    }
    let mode = unsafe { arg_str(argv, 1) };
    if mode != "run" {
        out("llm_bridge: unknown mode\n");
        return 2;
    }
    let req_data = parse_u64(unsafe { arg_str(argv, 2) }, 0);
    let req_tail = parse_u64(unsafe { arg_str(argv, 3) }, 0);
    let resp_data = parse_u64(unsafe { arg_str(argv, 4) }, 0);
    let resp_tail = parse_u64(unsafe { arg_str(argv, 5) }, 0);
    let bridge_h = parse_u64(unsafe { arg_str(argv, 6) }, 0);
    run(req_data, req_tail, resp_data, resp_tail, bridge_h)
}

fn run(req_data: u64, req_tail: u64, resp_data: u64, resp_tail: u64, bridge_h: u64) -> isize {
    let Some(req_cfg) = topic_config(TOPIC_LLM_REQUEST) else {
        out("llm_bridge: no request topic config\n");
        return 3;
    };
    let Ok(req_len) = req_cfg.required_bytes() else {
        return 3;
    };
    let mut requests = match RingPublisher::open(req_data, req_len, req_tail, req_cfg) {
        Ok(p) => p,
        Err(_) => {
            out("llm_bridge: cannot open the request topic\n");
            return 4;
        }
    };

    let Some(base) = shm_map(bridge_h, 0, SHM_PROT_RW) else {
        out("llm_bridge: cannot map the bridge region\n");
        return 5;
    };
    if (base as usize) % core::mem::align_of::<BridgeRegion>() != 0 {
        out("llm_bridge: bridge region is misaligned\n");
        return 5;
    }
    // The region is shared with the kernel, so it stays a raw pointer and every
    // access goes through the volatile half of the protocol: a `&mut` here would
    // be `noalias` over memory another CPU writes.
    let region = base as *mut BridgeRegion;
    // SAFETY: the region is the kernel's `BridgeRegion`, granted read-write and
    // at least REGION_BYTES long; each side writes only its own ring half and
    // its own counters, which is the discipline the protocol is written for.
    if !unsafe { raw::is_ready(region) }
        || (REGION_BYTES > 0 && core::mem::size_of::<BridgeRegion>() > REGION_BYTES)
    {
        out("llm_bridge: bridge region is not ours\n");
        return 6;
    }

    let resp_cfg = topic_config(TOPIC_LLM_RESPONSE);
    let mut responses: Option<RingSubscriber> = None;
    let mut hold_req = [BridgeRequest::EMPTY; HOLD_REQUESTS];
    let mut hold_req_len = 0usize;
    let mut hold_resp = [BridgeResponse::EMPTY; HOLD_RESPONSES];
    let mut hold_resp_len = 0usize;
    let mut loops = 0u32;
    let mut raw = [0u8; LlmResponse::BYTES];
    let mut logged_attached = false;
    let mut logged_waiting = false;

    loop {
        loops = loops.wrapping_add(1);
        // SAFETY: see the region note above; these are this side's counters.
        unsafe {
            raw::bump(region, Counter::HelperAlive);
            if raw::stop_requested(region) {
                return bridge_stop::stop_bridge(bridge_h, shm_unmap, out);
            }
        }

        // Attach to the response topic once a worker has initialised it. The
        // borrowed path matters here: an attach that fails because the topic is
        // not initialised yet must not close the granted handles, or every later
        // attempt would fail at `shm_info` and the reply path would be dead for
        // the life of the process.
        if responses.is_none() && loops % ATTACH_EVERY == 0 {
            if let Some(cfg) = resp_cfg {
                if let Ok(len) = cfg.required_bytes() {
                    let attached = unsafe {
                        RingSubscriber::open_sized_borrowed(
                            resp_data,
                            len,
                            resp_tail,
                            Some(SchemaExpectation::new(
                                aios_bus::m2::LLM_RESPONSE_SCHEMA_ID,
                                aios_bus::m2::SCHEMA_VERSION,
                            )),
                        )
                    };
                    match attached {
                        Ok(sub) => {
                            responses = Some(sub);
                            if !logged_attached {
                                out("llm_bridge: attached to the response topic\n");
                                logged_attached = true;
                            }
                        }
                        // One line per state change, never one per attempt: a
                        // desktop with no worker retries for ever.
                        Err(_) => {
                            if !logged_waiting {
                                out("llm_bridge: no response topic yet; will keep trying\n");
                                logged_waiting = true;
                            }
                        }
                    }
                }
            }
        }

        // Requests out: held ones first, then whatever the kernel queued.
        let mut i = 0usize;
        while i < hold_req_len {
            let mut bus_raw = [0u8; LlmRequest::BYTES];
            let Some(bus) = to_bus_request(&hold_req[i]) else {
                i += 1;
                continue;
            };
            if bus.to_bytes(&mut bus_raw).is_err() {
                i += 1;
                continue;
            }
            if requests.publish(&bus_raw, clock_ns(), bus.req_id).is_ok() {
                // SAFETY: see the region note above.
                unsafe { raw::bump(region, Counter::RequestsPublished) };
                hold_req[i] = hold_req[hold_req_len - 1];
                hold_req_len -= 1;
            } else {
                i += 1;
            }
        }
        while hold_req_len < HOLD_REQUESTS {
            // SAFETY: see the region note above; this side is the request
            // ring's only consumer.
            let Some(request) = (unsafe { raw::take_request(region) }) else {
                break;
            };
            let mut bus_raw = [0u8; LlmRequest::BYTES];
            let Some(bus) = to_bus_request(&request) else {
                continue;
            };
            if bus.to_bytes(&mut bus_raw).is_err() {
                continue;
            }
            if requests.publish(&bus_raw, clock_ns(), bus.req_id).is_ok() {
                // SAFETY: see the region note above.
                unsafe { raw::bump(region, Counter::RequestsPublished) };
            } else {
                hold_req[hold_req_len] = request;
                hold_req_len += 1;
            }
        }

        // Responses in: read whatever the bus has, push it, hold what the
        // kernel has not drained yet.
        if let Some(sub) = responses.as_ref() {
            loop {
                match sub.read(&mut raw) {
                    Ok(aios_bus::ring::Read::Sample(_)) => {}
                    // An empty ring is the ordinary case and MUST end the loop:
                    // `read` answers `Ok(Read::Empty)` rather than an error, so
                    // treating every `Ok` as a sample spins here forever and the
                    // helper never yields again.
                    Ok(aios_bus::ring::Read::Empty) => break,
                    Err(_) => break,
                }
                let Ok(bus) = LlmResponse::from_bytes(&raw) else {
                    continue;
                };
                if hold_resp_len < HOLD_RESPONSES {
                    hold_resp[hold_resp_len] = to_bridge_response(&bus);
                    hold_resp_len += 1;
                } else {
                    // The hold buffer is full too: refuse loudly in the header
                    // rather than block the loop on a stuck consumer.
                    // SAFETY: see the region note above.
                    unsafe { raw::bump(region, Counter::RespFullRefusals) };
                }
            }
        }
        let mut i = 0usize;
        while i < hold_resp_len {
            // SAFETY: see the region note above; this side is the response
            // ring's only producer.
            if unsafe { raw::push_response(region, &hold_resp[i]) } {
                // SAFETY: see the region note above.
                unsafe { raw::bump(region, Counter::ResponsesForwarded) };
                hold_resp[i] = hold_resp[hold_resp_len - 1];
                hold_resp_len -= 1;
            } else {
                i += 1;
            }
        }

        yield_();
    }
}
