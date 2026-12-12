//! Host tests for the DESKTOP-7 kernel↔helper shuttle.
//!
//! `kernel/src/desktop/llm_bridge.rs` is pure — plain structs, no device, no
//! `crate::` item — so the exact file compiles here through `#[path]`. The
//! tests drive both sides in one thread, which is what the two single-producer
//! rings allow, and they pin the properties the LLM parallelism rule depends
//! on: nothing waits, a full ring refuses and counts, and chunks are routed by
//! `req_id` so any number of requests can be in flight at once.

#![cfg(test)]
#![allow(dead_code)]

#[path = "../../kernel/src/desktop/llm_bridge.rs"]
pub mod llm_bridge;

use llm_bridge::{
    init, is_ready, poll_response, push_response, request_prompt, response_text, status, submit,
    take_request, BridgeError, BridgeRegion, BridgeRequest, BridgeResponse, PROMPT_CAP,
    REGION_BYTES, REGION_PAGES, REQ_SLOTS, RESP_SLOTS, STATUS_DONE, STATUS_RUNNING, TEXT_CAP,
};

fn region() -> BridgeRegion {
    let mut r: BridgeRegion = unsafe { core::mem::zeroed() };
    init(&mut r);
    r
}

fn chunk(req_id: u64, index: u32, status: u32, text: &str) -> BridgeResponse {
    let mut c = BridgeResponse::EMPTY;
    c.req_id = req_id;
    c.chunk_index = index;
    c.status = status;
    let bytes = text.as_bytes();
    c.text[..bytes.len()].copy_from_slice(bytes);
    c.text_len = bytes.len() as u32;
    c
}

#[test]
fn region_fits_its_pages_and_is_fully_defined() {
    assert_eq!(core::mem::size_of::<BridgeRegion>(), REGION_BYTES);
    assert!(
        REGION_BYTES as u64 <= REGION_PAGES * 4096,
        "{REGION_BYTES} bytes do not fit {REGION_PAGES} pages"
    );
    assert_eq!(REGION_PAGES, 2, "two pages is the whole budget");
    let r = region();
    assert!(is_ready(&r));
    assert_eq!(r.reqs.len(), REQ_SLOTS);
    assert_eq!(r.resps.len(), RESP_SLOTS);
    // Nothing is left uninitialised: every slot reads as its EMPTY value.
    assert_eq!(r.reqs[0], BridgeRequest::EMPTY);
    assert_eq!(r.resps[0], BridgeResponse::EMPTY);
}

#[test]
fn an_uninitialised_region_is_refused_not_used() {
    let mut r: BridgeRegion = unsafe { core::mem::zeroed() };
    assert!(!is_ready(&r));
    assert_eq!(
        submit(&mut r, 1, "hi", 8, 0),
        Err(BridgeError::BadRegion),
        "a region without the magic must not be written"
    );
    assert_eq!(take_request(&mut r), None);
    assert_eq!(poll_response(&mut r), None);
    assert!(!push_response(&mut r, &chunk(1, 0, STATUS_RUNNING, "x")));
}

#[test]
fn requests_flow_in_order_and_keep_their_ids_and_prompt() {
    let mut r = region();
    for (id, prompt) in [(7u64, "first"), (8, "second"), (9, "third")] {
        assert_eq!(submit(&mut r, id, prompt, 16, 0), Ok(()));
    }
    assert_eq!(status(&r).requests_queued, 3);

    for (id, prompt) in [(7u64, "first"), (8, "second"), (9, "third")] {
        let request = take_request(&mut r).expect("queued");
        assert_eq!(request.req_id, id);
        assert_eq!(request.max_tokens, 16);
        assert_eq!(request_prompt(&request), prompt.as_bytes());
    }
    assert_eq!(take_request(&mut r), None, "the ring is drained");
    assert_eq!(status(&r).requests_queued, 0);
}

#[test]
fn a_full_request_ring_refuses_and_counts_without_overwriting() {
    let mut r = region();
    for id in 0..REQ_SLOTS as u64 {
        assert_eq!(submit(&mut r, id, "p", 4, 0), Ok(()));
    }
    assert_eq!(
        submit(&mut r, 99, "overflow", 4, 0),
        Err(BridgeError::RequestsFull),
        "a full ring refuses instead of waiting"
    );
    assert_eq!(status(&r).req_full_refusals, 1);
    assert_eq!(status(&r).requests_queued, REQ_SLOTS as u32);

    // The refused submission did not overwrite the oldest slot.
    let first = take_request(&mut r).expect("queued");
    assert_eq!(first.req_id, 0);
    // One slot freed, one submission fits again.
    assert_eq!(submit(&mut r, 100, "later", 4, 0), Ok(()));
}

#[test]
fn the_request_ring_wraps_without_losing_or_duplicating() {
    let mut r = region();
    let mut sent = 0u64;
    let mut received = 0u64;
    // Two full laps plus a remainder, taking one for each submit.
    for _ in 0..(REQ_SLOTS * 2 + 3) {
        assert_eq!(submit(&mut r, sent, "p", 1, 0), Ok(()));
        sent += 1;
        let request = take_request(&mut r).expect("queued");
        assert_eq!(request.req_id, received, "order survives the wrap");
        received += 1;
    }
    assert_eq!(sent, received);
    assert_eq!(status(&r).requests_queued, 0);
}

#[test]
fn a_full_response_ring_refuses_and_counts() {
    let mut r = region();
    for i in 0..RESP_SLOTS as u32 {
        assert!(push_response(&mut r, &chunk(1, i, STATUS_RUNNING, "t")));
    }
    assert!(
        !push_response(&mut r, &chunk(1, 99, STATUS_RUNNING, "late")),
        "a full response ring refuses instead of waiting"
    );
    assert_eq!(status(&r).resp_full_refusals, 1);
    assert_eq!(status(&r).responses_queued, RESP_SLOTS as u32);

    for i in 0..RESP_SLOTS as u32 {
        let got = poll_response(&mut r).expect("queued");
        assert_eq!(got.chunk_index, i, "chunks come back in order");
    }
    assert_eq!(poll_response(&mut r), None);
}

#[test]
fn many_requests_in_flight_interleave_by_id() {
    let mut r = region();
    let ids = [101u64, 102, 103, 104];
    for &id in &ids {
        assert_eq!(submit(&mut r, id, "q", 8, 0), Ok(()));
    }
    for &id in &ids {
        assert_eq!(take_request(&mut r).expect("queued").req_id, id);
    }

    // Chunks arrive interleaved across requests, as they do when several are
    // in one continuous batch. Each keeps its own id and text.
    let stream = [
        (101u64, 0u32, "a0"),
        (102, 0, "b0"),
        (103, 0, "c0"),
        (101, 1, "a1"),
        (104, 0, "d0"),
        (102, 1, "b1"),
    ];
    for (id, index, text) in stream {
        assert!(push_response(
            &mut r,
            &chunk(id, index, STATUS_RUNNING, text)
        ));
    }
    assert!(push_response(&mut r, &chunk(101, 2, STATUS_DONE, "")));

    let mut assembled = [String::new(), String::new(), String::new(), String::new()];
    let mut done = [false; 4];
    while let Some(got) = poll_response(&mut r) {
        let slot = ids
            .iter()
            .position(|&id| id == got.req_id)
            .expect("known id");
        assembled[slot].push_str(core::str::from_utf8(response_text(&got)).unwrap());
        if got.status == STATUS_DONE {
            done[slot] = true;
        }
    }
    assert_eq!(assembled[0], "a0a1");
    assert_eq!(assembled[1], "b0b1");
    assert_eq!(assembled[2], "c0");
    assert_eq!(assembled[3], "d0");
    assert!(
        done[0] && !done[1] && !done[2] && !done[3],
        "only 101 finished"
    );
    assert_eq!(
        status(&r).responses_forwarded,
        0,
        "the kernel side does not bump it"
    );
}

#[test]
fn prompt_and_text_are_clamped_to_their_caps() {
    let mut r = region();
    let long = "x".repeat(PROMPT_CAP + 50);
    assert_eq!(submit(&mut r, 1, &long, 1, 0), Ok(()));
    let request = take_request(&mut r).expect("queued");
    assert_eq!(request.prompt_len as usize, PROMPT_CAP);
    assert_eq!(request_prompt(&request).len(), PROMPT_CAP);

    // A lying length is clamped rather than read past the buffer.
    let mut lying = BridgeRequest::EMPTY;
    lying.prompt_len = (PROMPT_CAP + 10) as u32;
    assert_eq!(request_prompt(&lying).len(), PROMPT_CAP);

    let mut over = chunk(1, 0, STATUS_RUNNING, "y");
    over.text_len = (TEXT_CAP + 10) as u32;
    assert!(push_response(&mut r, &over));
    let got = poll_response(&mut r).expect("queued");
    assert_eq!(
        got.text_len as usize, TEXT_CAP,
        "the record is clamped on the way in"
    );
    assert_eq!(response_text(&got).len(), TEXT_CAP);
}

#[test]
fn status_reports_queues_counters_and_the_stop_flag() {
    let mut r = region();
    assert_eq!(submit(&mut r, 1, "p", 1, 0), Ok(()));
    assert!(push_response(&mut r, &chunk(1, 0, STATUS_RUNNING, "t")));
    r.header.requests_published = 5;
    r.header.responses_forwarded = 9;
    r.header.helper_alive = 42;
    let s = status(&r);
    assert_eq!(s.requests_queued, 1);
    assert_eq!(s.responses_queued, 1);
    assert_eq!(s.requests_published, 5);
    assert_eq!(s.responses_forwarded, 9);
    assert_eq!(s.helper_alive, 42);
    assert!(!s.stop);
    r.header.stop = 1;
    assert!(status(&r).stop, "the kernel asks the helper to exit");
}

/// The live path: two owners on two CPUs go through `raw`, every field
/// volatilely and the slot before the index. These tests drive both sides in
/// one thread, so they pin the *behaviour* the two halves must agree on — the
/// volatile discipline itself is what the code review checks.
#[test]
fn the_raw_half_behaves_like_the_single_owner_half() {
    use llm_bridge::raw;

    let mut owned = region();
    let mut shared = region();
    let owned_ptr: *mut BridgeRegion = &mut owned;
    let shared_ptr: *mut BridgeRegion = &mut shared;

    // SAFETY: both pointers are to live regions in this thread, and each call
    // is the side of the protocol it is written for.
    unsafe {
        // Three requests in, ids and prompts preserved, in order.
        for (id, prompt) in [(1u64, "first"), (2, "second"), (3, "third")] {
            assert_eq!(submit(&mut owned, id, prompt, 8, 0), Ok(()));
            assert_eq!(raw::submit(shared_ptr, id, prompt, 8, 0), Ok(()));
        }
        for (id, prompt) in [(1u64, "first"), (2, "second"), (3, "third")] {
            let a = take_request(&mut owned).expect("queued");
            let b = raw::take_request(shared_ptr).expect("queued");
            assert_eq!(a, b, "the two halves must hand back the same record");
            assert_eq!(a.req_id, id);
            assert_eq!(request_prompt(&a), prompt.as_bytes());
        }
        assert!(take_request(&mut owned).is_none());
        assert!(raw::take_request(shared_ptr).is_none());

        // A full ring refuses and counts on both halves.
        for id in 0..REQ_SLOTS as u64 {
            assert_eq!(submit(&mut owned, id, "p", 1, 0), Ok(()));
            assert_eq!(raw::submit(shared_ptr, id, "p", 1, 0), Ok(()));
        }
        assert_eq!(
            submit(&mut owned, 99, "p", 1, 0),
            Err(BridgeError::RequestsFull)
        );
        assert_eq!(
            raw::submit(shared_ptr, 99, "p", 1, 0),
            Err(BridgeError::RequestsFull)
        );

        // Responses: streamed chunks routed by id, then a full ring.
        for index in 0..3u32 {
            let c = chunk(7, index, STATUS_RUNNING, "tok");
            assert!(push_response(&mut owned, &c));
            assert!(raw::push_response(shared_ptr, &c));
        }
        for index in 0..3u32 {
            let a = poll_response(&mut owned).expect("chunk");
            let b = raw::poll_response(shared_ptr).expect("chunk");
            assert_eq!(a, b);
            assert_eq!(a.chunk_index, index);
            assert_eq!(response_text(&a), b"tok");
        }
        assert!(poll_response(&mut owned).is_none());
        assert!(raw::poll_response(shared_ptr).is_none());

        assert_eq!(status(&owned), raw::status(shared_ptr));
        assert_eq!(raw::header(shared_ptr), owned.header);
    }
}

#[test]
fn the_raw_half_owns_its_counters_and_the_stop_flag() {
    use llm_bridge::raw::{self, Counter};

    let mut r = region();
    let ptr: *mut BridgeRegion = &mut r;
    // SAFETY: a live region in this thread.
    unsafe {
        for counter in [
            Counter::ReqFullRefusals,
            Counter::RequestsPublished,
            Counter::ResponsesForwarded,
            Counter::RespFullRefusals,
            Counter::HelperAlive,
        ] {
            raw::bump(ptr, counter);
            raw::bump(ptr, counter);
        }
        let s = raw::status(ptr);
        assert_eq!(s.req_full_refusals, 2);
        assert_eq!(s.requests_published, 2);
        assert_eq!(s.responses_forwarded, 2);
        assert_eq!(s.resp_full_refusals, 2);
        assert_eq!(s.helper_alive, 2);

        assert!(!raw::stop_requested(ptr));
        raw::set_stop(ptr, true);
        assert!(
            raw::stop_requested(ptr),
            "the kernel asks the helper to exit"
        );
        assert!(raw::status(ptr).stop);
        raw::set_stop(ptr, false);
        assert!(!raw::stop_requested(ptr));
    }

    // A region this module did not initialise is refused by the raw half too.
    let mut blank: BridgeRegion = unsafe { core::mem::zeroed() };
    let blank_ptr: *mut BridgeRegion = &mut blank;
    // SAFETY: a live region in this thread.
    unsafe {
        assert!(!raw::is_ready(blank_ptr));
        assert_eq!(
            raw::submit(blank_ptr, 1, "p", 1, 0),
            Err(BridgeError::BadRegion)
        );
        assert!(raw::take_request(blank_ptr).is_none());
        assert!(raw::poll_response(blank_ptr).is_none());
        assert!(!raw::push_response(
            blank_ptr,
            &chunk(1, 0, STATUS_DONE, "t")
        ));
    }
}
