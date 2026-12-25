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

// Both production halves share the kernel entry's exact wire types here.
use llm_bridge::protocol as llm_bridge_protocol;
#[path = "../../kernel/src/desktop/llm_bridge/helper.rs"]
mod llm_bridge_helper;
use llm_bridge_helper::request_prompt;

use llm_bridge::{
    init, is_ready, poll_response, push_response, response_text, status, submit,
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
            let b = llm_bridge_helper::raw::take_request(shared_ptr).expect("queued");
            assert_eq!(a, b, "the two halves must hand back the same record");
            assert_eq!(a.req_id, id);
            assert_eq!(request_prompt(&a), prompt.as_bytes());
        }
        assert!(take_request(&mut owned).is_none());
        assert!(llm_bridge_helper::raw::take_request(shared_ptr).is_none());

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
            assert!(llm_bridge_helper::raw::push_response(shared_ptr, &c));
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
        raw::bump(ptr, Counter::ReqFullRefusals);
        raw::bump(ptr, Counter::ReqFullRefusals);
        use llm_bridge_helper::raw::{bump as helper_bump, Counter as HelperCounter};
        for counter in [
            HelperCounter::RequestsPublished,
            HelperCounter::ResponsesForwarded,
            HelperCounter::RespFullRefusals,
            HelperCounter::HelperAlive,
        ] {
            helper_bump(ptr, counter);
            helper_bump(ptr, counter);
        }
        let s = raw::status(ptr);
        assert_eq!(s.req_full_refusals, 2);
        assert_eq!(s.requests_published, 2);
        assert_eq!(s.responses_forwarded, 2);
        assert_eq!(s.resp_full_refusals, 2);
        assert_eq!(s.helper_alive, 2);

        assert!(!llm_bridge_helper::raw::stop_requested(ptr));
        raw::set_stop(ptr, true);
        assert!(
            llm_bridge_helper::raw::stop_requested(ptr),
            "the kernel asks the helper to exit"
        );
        assert!(raw::status(ptr).stop);
        raw::set_stop(ptr, false);
        assert!(!llm_bridge_helper::raw::stop_requested(ptr));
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
        assert!(llm_bridge_helper::raw::take_request(blank_ptr).is_none());
        assert!(raw::poll_response(blank_ptr).is_none());
        assert!(!llm_bridge_helper::raw::push_response(
            blank_ptr,
            &chunk(1, 0, STATUS_DONE, "t")
        ));
    }
}


// The production exit/reply policy, with a fake non-blocking process reaper.
#[path = "../../kernel/src/desktop/llm_bridge_recovery.rs"]
mod recovery;

fn assert_helper_exit_fails_requests(heartbeat: u32, published: usize, exit_code: i64) {
    let mut r = region();
    let mut ids = [101, 202, 303];
    let mut len = ids.len();
    for req_id in ids {
        submit(&mut r, req_id, "pending prompt", 32, 0).unwrap();
    }
    for _ in 0..published {
        take_request(&mut r).expect("helper takes a queued request");
        r.header.requests_published += 1;
    }
    r.header.helper_alive = heartbeat;
    assert_eq!(status(&r).requests_queued as usize, ids.len() - published);
    assert_eq!(status(&r).requests_published as usize, published);

    let mut pid = 19;
    let mut failed = false;
    let mut reaped = Vec::new();
    recovery::reap_helper(&mut pid, &mut failed, |child| {
        reaped.push(child);
        Some(exit_code)
    });
    assert_eq!(reaped, vec![19]);
    assert_eq!(pid, 0);
    assert!(failed);

    let mut errors = Vec::new();
    assert_eq!(
        recovery::fail_if_dead(failed, &mut ids, &mut len, |req_id, reason| {
            errors.push((req_id, reason));
        }),
        Some(3)
    );
    assert_eq!(len, 0);
    assert_eq!(
        errors,
        vec![
            (101, recovery::HELPER_EXITED_REASON),
            (202, recovery::HELPER_EXITED_REASON),
            (303, recovery::HELPER_EXITED_REASON),
        ]
    );
}

#[test]
fn helper_exit_before_first_heartbeat_fails_all_outstanding() {
    // A successful spawn followed by a clean exit is still transport death.
    assert_helper_exit_fails_requests(0, 0, 0);
}

#[test]
fn helper_exit_after_heartbeat_fails_queued_and_published_requests() {
    // Two requests left the shuttle; the third is still queued. A stale
    // heartbeat cannot exempt any of them from the confirmed-exit error.
    assert_helper_exit_fails_requests(42, 2, -17);
}

#[test]
fn helper_running_without_heartbeat_does_not_fail_requests() {
    let mut pid = 19;
    let mut failed = false;
    let mut calls = 0;
    recovery::reap_helper(&mut pid, &mut failed, |child| {
        assert_eq!(child, 19);
        calls += 1;
        None
    });
    let mut ids = [101, 202];
    let mut len = ids.len();
    assert_eq!(
        recovery::fail_if_dead(failed, &mut ids, &mut len, |_, _| {
            panic!("a running helper must keep its requests")
        }),
        None
    );
    assert_eq!(calls, 1);
    assert_eq!(pid, 19);
    assert!(!failed);
    assert_eq!(len, 2);
    assert_eq!(ids, [101, 202]);
}

#[test]
fn helper_exit_is_latched_and_request_errors_are_not_repeated() {
    let mut pid = 19;
    let mut failed = false;
    recovery::reap_helper(&mut pid, &mut failed, |_| Some(0));
    let mut ids = [101];
    let mut len = 1;
    let mut errors = Vec::new();
    assert_eq!(
        recovery::fail_if_dead(failed, &mut ids, &mut len, |id, _| errors.push(id)),
        Some(1)
    );
    recovery::reap_helper(&mut pid, &mut failed, |_| {
        panic!("a reaped PID must not be polled or reused")
    });
    assert!(failed);
    assert_eq!(
        recovery::fail_if_dead(failed, &mut ids, &mut len, |id, _| errors.push(id)),
        Some(0)
    );
    assert_eq!(errors, vec![101]);
}

fn glue_body<'a>(source: &'a str, name: &str) -> &'a str {
    let signature = format!("fn {name}");
    let start = source.find(&signature).expect("glue function exists");
    let open = start + source[start..].find('{').expect("function body");
    let mut depth = 0;
    for (offset, &byte) in source.as_bytes()[open..].iter().enumerate() {
        match byte {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return &source[open..=open + offset];
                }
            }
            _ => {}
        }
    }
    panic!("unterminated glue function");
}

#[test]
fn glue_helper_recovery_precedes_heartbeat_gate_and_preserves_cleanup() {
    // This pins the kernel-only wiring as well as the shared behavioral tests:
    // removing the helper poll or leaving it behind the old zero-heartbeat
    // return must fail even if the pure recovery helpers still pass.
    let source = include_str!("../../kernel/src/desktop/llm_bridge_glue.rs");
    assert!(glue_body(source, "reap_children").contains(
        "recovery::reap_helper(&mut g.helper_pid, &mut g.helper_failed, proc::reap)"
    ));
    let service = glue_body(source, "service");
    let reap = service.find("reap_children(g)").unwrap();
    let drain = service.find("drain(g, apply)").unwrap();
    let fail = service.find("recovery::fail_if_dead(").unwrap();
    let supervise = service.find("supervise(g, &header)").unwrap();
    assert!(reap < drain && drain < fail && fail < supervise);
    assert!(service.contains("LlmEvent::Error { req_id, reason }"));
    let supervise = glue_body(source, "supervise");
    assert!(supervise.find("g.helper_failed").unwrap()
        < supervise.find("header.helper_alive").unwrap());
    assert!(glue_body(source, "gave_up").contains("g.start.gave_up() || g.helper_failed"));
    let ensure = glue_body(source, "ensure_started");
    assert!(ensure.find("g.helper_failed").unwrap()
        < ensure.find("g.start.is_started()").unwrap());
    let submit = glue_body(source, "submit");
    assert!(submit.find("g.outstanding_len >= OUTSTANDING_CAP").unwrap()
        < submit.find("llm_bridge::raw::submit").unwrap());
    assert!(!submit.contains("copy_within"));
    // A terminal transport still owns its allocations until the window closes.
    let stop = glue_body(source, "stop");
    assert!(stop.contains("g.start.is_started()"));
    assert!(stop.contains("shared_channel::release_handle_ref"));
    assert!(stop.contains("*g = Glue::new()"));
}

// Compile the actual transport control flow with fake OS services. Tests using
// its desktop-thread global are serialized; no process, hardware or clock runs.
#[path = "llm_bridge_test_support.rs"]
mod llm_bridge_test_support;
#[path = "../../kernel/src/desktop/llm_start_gate.rs"]
mod llm_start_gate;
use crate::assistant_tests::assistant;
#[path = "../../kernel/src/desktop/llm_bridge_glue.rs"]
mod llm_bridge_glue;

static TRANSPORT_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
struct TransportFixture(std::sync::MutexGuard<'static, ()>);
impl TransportFixture {
    fn open() -> Self {
        let fixture = Self::open_without_heartbeat();
        llm_bridge_test_support::heartbeat();
        fixture
    }

    fn open_without_heartbeat() -> Self {
        let fixture = Self::unstarted();
        assert!(llm_bridge_glue::start_transport());
        fixture
    }

    fn unstarted() -> Self {
        let lock = TRANSPORT_TEST_LOCK.lock().unwrap();
        llm_bridge_glue::stop();
        llm_bridge_test_support::reset();
        Self(lock)
    }
}
impl Drop for TransportFixture {
    fn drop(&mut self) {
        llm_bridge_glue::stop();
    }
}

fn service_panel(panel: &mut assistant::Assistant) {
    llm_bridge_glue::service(&mut |event| { panel.on_event(event); });
}

#[test]
fn projector_deadline_uses_elapsed_time_with_slow_healthy_startup() {
    let _fixture = TransportFixture::open();
    let mut panel = assistant::Assistant::new(40, 10);
    let id = panel.submit("hello");
    assert!(llm_bridge_glue::submit("hello", id));
    service_panel(&mut panel); // Arms at zero; zero is a valid clock sample.
    // Many fast passes do not exhaust an elapsed-time budget.
    for _ in 0..5000 { service_panel(&mut panel); }
    assert_eq!(panel.pending(), 1);
    llm_bridge_test_support::set_time(recovery::PROJECTOR_WAIT_NS - 1);
    service_panel(&mut panel);
    assert_eq!(panel.pending(), 1);
    llm_bridge_test_support::exit("world_projector", 0);
    // Completion and deadline observed together: completion wins.
    llm_bridge_test_support::set_time(recovery::PROJECTOR_WAIT_NS);
    service_panel(&mut panel);
    assert!(!llm_bridge_glue::gave_up());
    assert_eq!(llm_bridge_glue::stats().worker_spawns, 1);
    llm_bridge_test_support::reply(&chunk(id, 0, STATUS_DONE, "ready"));
    service_panel(&mut panel);
    assert_eq!(panel.pending(), 0);
    assert_eq!(panel.reply_text(id), Some("ready"));
}

#[test]
fn projector_deadline_arms_only_for_outstanding_requests() {
    let _fixture = TransportFixture::open();
    let mut panel = assistant::Assistant::new(40, 10);
    service_panel(&mut panel);
    llm_bridge_test_support::set_time(10 * recovery::PROJECTOR_WAIT_NS);
    service_panel(&mut panel);
    assert!(!llm_bridge_glue::gave_up());
    let id = panel.submit("first after idle");
    assert!(llm_bridge_glue::submit("first after idle", id));
    service_panel(&mut panel);
    llm_bridge_test_support::set_time(11 * recovery::PROJECTOR_WAIT_NS - 1);
    service_panel(&mut panel);
    assert_eq!(panel.pending(), 1);
    assert!(!llm_bridge_glue::gave_up());
    llm_bridge_test_support::set_time(11 * recovery::PROJECTOR_WAIT_NS);
    service_panel(&mut panel);
    assert_eq!(panel.pending(), 0);
    assert_eq!(panel.reply_text(id), Some(recovery::PROJECTOR_STALLED_REASON));
}

#[test]
fn projector_timeout_recovers_after_late_completion_without_reopen() {
    let _fixture = TransportFixture::open();
    let mut panel = assistant::Assistant::new(40, 10);
    let id = panel.submit("old");
    assert!(llm_bridge_glue::submit("old", id));
    service_panel(&mut panel);
    llm_bridge_test_support::set_time(recovery::PROJECTOR_WAIT_NS);
    service_panel(&mut panel);
    assert!(llm_bridge_glue::gave_up());
    assert_eq!(panel.reply_text(id), Some(recovery::PROJECTOR_STALLED_REASON));
    assert!(!llm_bridge_glue::submit("not ready", 99));
    llm_bridge_test_support::exit("world_projector", 0);
    service_panel(&mut panel);
    assert!(!llm_bridge_glue::gave_up());
    let fresh = panel.submit("new");
    assert!(llm_bridge_glue::submit("new", fresh));
    service_panel(&mut panel);
    assert_eq!(llm_bridge_glue::stats().worker_spawns, 1);
    llm_bridge_test_support::reply(&chunk(fresh, 0, STATUS_DONE, "recovered"));
    service_panel(&mut panel);
    assert_eq!(panel.pending(), 0);
    assert_eq!(panel.reply_text(fresh), Some("recovered"));
    assert_eq!(panel.reply_text(id), Some(recovery::PROJECTOR_STALLED_REASON));
}

#[test]
fn simultaneous_helper_death_and_projector_deadline_fail_each_request_once() {
    let _fixture = TransportFixture::open();
    let mut panel = assistant::Assistant::new(40, 10);
    let id = panel.submit("racing failures");
    assert!(llm_bridge_glue::submit("racing failures", id));
    service_panel(&mut panel);
    llm_bridge_test_support::exit("llm_bridge", -1);
    llm_bridge_test_support::set_time(recovery::PROJECTOR_WAIT_NS);
    service_panel(&mut panel);
    assert_eq!(panel.reply_text(id), Some(recovery::HELPER_EXITED_REASON));
    assert_eq!(llm_bridge_glue::stats().completed, 1);
    service_panel(&mut panel);
    assert_eq!(panel.dropped_events(), 0);
    assert_eq!(llm_bridge_glue::stats().completed, 1);
    assert_eq!(llm_bridge_glue::stats().worker_spawns, 0);
    // A late projector completion cannot revive a dead helper.
    llm_bridge_test_support::exit("world_projector", 0);
    service_panel(&mut panel);
    assert!(llm_bridge_glue::gave_up());
}

#[test]
fn buffered_completion_precedes_projector_deadline_and_disarms_empty_backlog() {
    let _fixture = TransportFixture::open();
    let mut panel = assistant::Assistant::new(40, 10);
    let id = panel.submit("buffered");
    assert!(llm_bridge_glue::submit("buffered", id));
    service_panel(&mut panel);
    llm_bridge_test_support::reply(&chunk(id, 0, STATUS_DONE, "already done"));
    llm_bridge_test_support::set_time(recovery::PROJECTOR_WAIT_NS);
    service_panel(&mut panel);
    assert_eq!(panel.reply_text(id), Some("already done"));
    assert!(!llm_bridge_glue::gave_up());
    llm_bridge_test_support::set_time(2 * recovery::PROJECTOR_WAIT_NS);
    let fresh = panel.submit("fresh budget");
    assert!(llm_bridge_glue::submit("fresh budget", fresh));
    service_panel(&mut panel);
    assert!(!llm_bridge_glue::gave_up());
    assert_eq!(panel.pending(), 1);
}

#[test]
fn projector_timeout_close_reopen_uses_production_cleanup_and_resets_deadline() {
    let _fixture = TransportFixture::open();
    let mut panel = assistant::Assistant::new(40, 10);
    let id = panel.submit("timeout then close");
    assert!(llm_bridge_glue::submit("timeout then close", id));
    service_panel(&mut panel);
    llm_bridge_test_support::set_time(recovery::PROJECTOR_WAIT_NS);
    service_panel(&mut panel);
    assert!(llm_bridge_glue::gave_up());
    assert_eq!(llm_bridge_test_support::live_regions(), 8);
    llm_bridge_glue::stop();
    assert_eq!(llm_bridge_test_support::live_regions(), 0);
    let events = llm_bridge_test_support::events();
    let last_wait = events.iter().rposition(|e| e.starts_with("wait:")).unwrap();
    let first_free = events.iter().position(|e| e.starts_with("release:")).unwrap();
    assert!(last_wait < first_free);
    assert!(!llm_bridge_glue::gave_up());
    assert!(llm_bridge_glue::start_transport());
    llm_bridge_test_support::heartbeat();
    let fresh = panel.submit("after reopen");
    assert!(llm_bridge_glue::submit("after reopen", fresh));
    service_panel(&mut panel);
    assert_eq!(panel.pending(), 1);
    assert!(!llm_bridge_glue::gave_up());
    llm_bridge_test_support::exit("world_projector", 0);
    service_panel(&mut panel);
    llm_bridge_test_support::reply(&chunk(fresh, 0, STATUS_DONE, "new transport"));
    service_panel(&mut panel);
    assert_eq!(panel.pending(), 0);
    assert_eq!(panel.reply_text(fresh), Some("new transport"));
}

#[test]
fn stale_terminal_after_projector_timeout_does_not_suppress_worker_replacement() {
    for terminal in [STATUS_DONE, llm_bridge::STATUS_ERROR,
        llm_bridge::STATUS_ABORTED, llm_bridge::STATUS_PROMPT_TOO_LONG] {
        let _fixture = TransportFixture::open();
        let mut panel = assistant::Assistant::new(40, 10);
        let old = panel.submit("old");
        assert!(llm_bridge_glue::submit("old", old));
        service_panel(&mut panel);
        llm_bridge_test_support::set_time(recovery::PROJECTOR_WAIT_NS);
        service_panel(&mut panel);
        assert_eq!(llm_bridge_glue::stats().completed, 1);
        llm_bridge_test_support::exit("world_projector", 0);
        service_panel(&mut panel);
        let fresh = panel.submit("fresh");
        assert!(llm_bridge_glue::submit("fresh", fresh));
        service_panel(&mut panel);
        assert_eq!(llm_bridge_glue::stats().worker_spawns, 1);
        // Timed-out work remains on the bus and can reply after recovery.
        // Neither a stale chunk nor any stale terminal status is new progress.
        llm_bridge_test_support::reply(&chunk(old, 0, STATUS_RUNNING, "late chunk"));
        llm_bridge_test_support::reply(&chunk(old, 1, terminal, "late terminal"));
        service_panel(&mut panel);
        assert_eq!(llm_bridge_glue::stats().completed, 1);
        assert_eq!(llm_bridge_glue::stats().received, 0);
        assert_eq!(panel.pending(), 1);
        assert_eq!(panel.dropped_events(), 0);
        assert_eq!(panel.reply_text(old), Some(recovery::PROJECTOR_STALLED_REASON));
        llm_bridge_test_support::exit("m2_llm_worker", 0);
        llm_bridge_test_support::set_time(recovery::PROJECTOR_WAIT_NS + 1_000_000_000);
        service_panel(&mut panel);
        assert_eq!(llm_bridge_glue::stats().worker_exits, 1);
        assert_eq!(llm_bridge_glue::stats().worker_spawns, 2);
        assert_eq!(panel.pending(), 1);
        llm_bridge_test_support::reply(&chunk(fresh, 0, STATUS_DONE, "replacement answered"));
        service_panel(&mut panel);
        assert_eq!(panel.pending(), 0);
        assert_eq!(llm_bridge_glue::stats().completed, 2);
        assert_eq!(panel.reply_text(fresh), Some("replacement answered"));
    }
}

#[test]
fn uncalibrated_clock_refuses_transport_before_allocating() {
    let lock = TRANSPORT_TEST_LOCK.lock().unwrap();
    llm_bridge_glue::stop();
    llm_bridge_test_support::reset();
    let _fixture = TransportFixture(lock);
    llm_bridge_test_support::set_clock_available(false);
    assert_eq!(llm_bridge_test_support::syscall::clock_ns_now(), 0);
    assert!(!llm_bridge_glue::start_transport());
    assert!(!llm_bridge_glue::submit("cannot wait", 101));
    assert!(llm_bridge_glue::gave_up());
    assert_eq!(llm_bridge_test_support::live_regions(), 0);
    assert!(!llm_bridge_glue::stats().started);
}

#[test]
fn unavailable_clock_fails_accepted_requests_even_with_projector_done() {
    for projector_done in [false, true] {
        let _fixture = TransportFixture::open();
        let mut panel = assistant::Assistant::new(40, 10);
        let id = panel.submit("accepted before clock loss");
        assert!(llm_bridge_glue::submit("accepted before clock loss", id));
        service_panel(&mut panel);
        if projector_done { llm_bridge_test_support::exit("world_projector", 0); }
        llm_bridge_test_support::set_clock_available(false);
        service_panel(&mut panel);
        assert_eq!(panel.pending(), 0);
        assert_eq!(panel.reply_text(id), Some(llm_bridge_glue::CLOCK_UNAVAILABLE_REASON));
        assert_eq!(llm_bridge_glue::stats().completed, 1);
        assert_eq!(llm_bridge_glue::stats().worker_spawns, 0);
        assert!(llm_bridge_glue::gave_up());
        service_panel(&mut panel);
        assert_eq!(llm_bridge_glue::stats().completed, 1);
        assert_eq!(panel.dropped_events(), 0);
        // A working clock restores service and any new backlog's full budget;
        // old failures remain final even if the projector is still running.
        llm_bridge_test_support::set_clock_available(true);
        llm_bridge_test_support::set_time(2 * recovery::PROJECTOR_WAIT_NS);
        service_panel(&mut panel);
        assert!(!llm_bridge_glue::gave_up());
        let fresh = panel.submit("clock restored");
        assert!(llm_bridge_glue::submit("clock restored", fresh));
        service_panel(&mut panel);
        assert_eq!(panel.pending(), 1);
        assert!(!llm_bridge_glue::gave_up());
        if !projector_done {
            assert_eq!(llm_bridge_glue::stats().worker_spawns, 0);
            llm_bridge_test_support::exit("world_projector", 0);
            service_panel(&mut panel);
        }
        assert_eq!(llm_bridge_glue::stats().worker_spawns, 1);
        llm_bridge_test_support::reply(&chunk(fresh, 0, STATUS_DONE, "clock works"));
        service_panel(&mut panel);
        assert_eq!(panel.pending(), 0);
        assert_eq!(llm_bridge_glue::stats().completed, 2);
    }
}

// Compile the production window service body against the real panel and glue.
// Only key polling and painting are inert; transport OS services use the same
// serialized fake clock/children/allocation fixture as the other recovery tests.
mod window_service {
    use core::cell::UnsafeCell;
    use super::assistant::{Assistant, LlmEvent, Role};
    use super::{chunk, llm_bridge_glue, llm_bridge_test_support as os, TransportFixture, STATUS_DONE, STATUS_RUNNING};

    const MAX_PENDING: usize = 8;
    struct Pending {
        text: String,
        req_id: u64,
    }
    struct State {
        win: u16,
        panel: Assistant,
        pending: Vec<Pending>,
    }
    struct StateCell(UnsafeCell<Option<State>>);
    // The containing test holds TRANSPORT_TEST_LOCK for this state's lifetime.
    unsafe impl Sync for StateCell {}
    static STATE: StateCell = StateCell(UnsafeCell::new(None));

    fn state() -> Option<&'static mut State> {
        // SAFETY: only the serialized window fixture accesses this state.
        unsafe { (*STATE.0.get()).as_mut() }
    }
    mod wm {
        pub fn poll_key(_win: u16) -> Option<aios_ps2kbd::KeyEvent> { None }
    }
    fn render(_s: &mut State, _win: u16) {}
    fn note_dropped_keys(_s: &mut State, _win: u16) {}
    fn drop_oldest(_s: &mut State) {
        panic!("this fixture supplies no keys; backlog eviction has its own coverage");
    }

    include!("../../kernel/src/desktop/assistant_window_service.rs");

    struct WindowFixture;
    impl WindowFixture {
        fn open() -> Self {
            // SAFETY: TransportFixture owns the lock and no state borrow exists.
            unsafe {
                assert!((*STATE.0.get()).is_none());
                *STATE.0.get() = Some(State {
                    win: 1,
                    panel: Assistant::new(40, 10),
                    pending: Vec::new(),
                });
            }
            Self
        }
    }
    impl Drop for WindowFixture {
        fn drop(&mut self) {
            // SAFETY: still under the transport lock; service has returned.
            unsafe { *STATE.0.get() = None; }
        }
    }
    fn queue(prompt: &str) -> u64 {
        let s = state().unwrap();
        let req_id = s.panel.submit(prompt);
        s.pending.push(Pending { text: prompt.into(), req_id });
        req_id
    }
    fn assert_reply(id: u64, role: Role, text: &str, chunks: u32) {
        let s = state().unwrap();
        let reply = s.panel.messages().iter()
            .find(|m| m.req_id == id && m.role != Role::User).unwrap();
        assert_eq!(reply.role, role);
        assert_eq!(reply.text, text);
        assert!(!reply.streaming, "Done or Error settled this reply");
        assert_eq!(reply.next_chunk, chunks, "each chunk was delivered once");
        assert_eq!(s.panel.dropped_events(), 0, "no duplicate or refused event");
        assert_eq!(s.panel.reordered_chunks(), 0);
    }

    #[test]
    fn helper_readiness_wait_ignores_idle_time_and_accepts_slow_healthy_start() {
        let _transport = TransportFixture::open_without_heartbeat();
        let _window = WindowFixture::open();
        os::exit("world_projector", 0);
        let idle = 10 * super::recovery::PROJECTOR_WAIT_NS;
        os::set_time(idle);
        service();
        assert_eq!(llm_bridge_glue::failure_reason(), None);
        assert_eq!(llm_bridge_glue::stats().worker_spawns, 0);
        let id = queue("slow helper");
        service();
        for _ in 0..5000 { service(); }
        os::set_time(idle + super::recovery::PROJECTOR_WAIT_NS - 1);
        service();
        assert_eq!(state().unwrap().panel.pending(), 1);
        assert_eq!(llm_bridge_glue::failure_reason(), None);
        os::set_time(idle + super::recovery::PROJECTOR_WAIT_NS);
        os::heartbeat(); // Readiness wins when observed at the deadline.
        service();
        assert_eq!(llm_bridge_glue::stats().worker_spawns, 1);
        os::reply(&chunk(id, 0, STATUS_DONE, "ready"));
        service();
        assert_reply(id, Role::Assistant, "ready", 1);
        assert_eq!(state().unwrap().panel.pending(), 0);
        assert_eq!(llm_bridge_glue::stats().completed, 1);
    }

    #[test]
    fn helper_readiness_timeout_drains_success_and_fails_full_backlog_once() {
        let _transport = TransportFixture::open_without_heartbeat();
        let _window = WindowFixture::open();
        os::exit("world_projector", 0);
        let ids: Vec<_> = (0..super::REQ_SLOTS).map(|_| queue("waiting")).collect();
        service();
        assert_eq!(state().unwrap().pending.len(), 0);
        assert_eq!(llm_bridge_glue::stats().submitted, super::REQ_SLOTS as u64);
        let unsubmitted = queue("still window owned");
        os::reply(&chunk(ids[0], 0, STATUS_DONE, "buffered"));
        os::set_time(super::recovery::PROJECTOR_WAIT_NS);
        service();
        assert_reply(ids[0], Role::Assistant, "buffered", 1);
        for &id in ids.iter().skip(1).chain(core::iter::once(&unsubmitted)) {
            assert_reply(id, Role::Error, llm_bridge_glue::HELPER_NOT_READY_REASON, 0);
        }
        assert_eq!(state().unwrap().panel.pending(), 0);
        assert_eq!(state().unwrap().pending.len(), 0);
        assert_eq!(llm_bridge_glue::stats().worker_spawns, 0);
        assert_eq!(llm_bridge_glue::stats().completed, super::REQ_SLOTS as u64);
        assert_eq!(llm_bridge_glue::failure_reason(), Some(llm_bridge_glue::HELPER_NOT_READY_REASON));
        os::reply(&chunk(ids[0], 0, STATUS_DONE, "duplicate"));
        service();
        assert_reply(ids[0], Role::Assistant, "buffered", 1);
        assert_eq!(llm_bridge_glue::stats().completed, super::REQ_SLOTS as u64);
        assert_eq!(state().unwrap().panel.dropped_events(), 0);
        llm_bridge_glue::stop();
        assert_eq!(os::live_regions(), 0);
        let events = os::events();
        let last_wait = events.iter().rposition(|e| e.starts_with("wait:")).unwrap();
        let first_free = events.iter().position(|e| e.starts_with("release:")).unwrap();
        assert!(last_wait < first_free, "children leave before region release");
        assert_eq!(llm_bridge_glue::failure_reason(), None);
        assert!(llm_bridge_glue::start_transport());
        os::heartbeat();
        os::exit("world_projector", 0);
        let reopened = queue("after close and reopen");
        service();
        os::reply(&chunk(reopened, 0, STATUS_DONE, "reopened"));
        service();
        assert_reply(reopened, Role::Assistant, "reopened", 1);
        assert_eq!(llm_bridge_glue::stats().submitted, 1);
        assert_eq!(llm_bridge_glue::stats().completed, 1);
    }

    #[test]
    fn late_helper_readiness_recovers_without_reopen_or_duplicate_completion() {
        let _transport = TransportFixture::open_without_heartbeat();
        let _window = WindowFixture::open();
        os::exit("world_projector", 0);
        let old = queue("timeout");
        service();
        os::set_time(super::recovery::PROJECTOR_WAIT_NS);
        service();
        assert_reply(old, Role::Error, llm_bridge_glue::HELPER_NOT_READY_REASON, 0);
        assert_eq!(llm_bridge_glue::stats().completed, 1);
        os::heartbeat();
        service();
        assert_eq!(llm_bridge_glue::failure_reason(), None);
        let fresh = queue("late ready");
        assert!(fresh > old);
        service();
        assert_eq!(llm_bridge_glue::stats().worker_spawns, 1);
        os::reply(&chunk(old, 0, STATUS_DONE, "stale"));
        os::exit("m2_llm_worker", 0);
        os::set_time(super::recovery::PROJECTOR_WAIT_NS + 250_000_000);
        service();
        assert_reply(old, Role::Error, llm_bridge_glue::HELPER_NOT_READY_REASON, 0);
        assert_eq!(llm_bridge_glue::stats().completed, 1);
        assert_eq!(llm_bridge_glue::stats().worker_spawns, 2);
        os::reply(&chunk(fresh, 0, STATUS_DONE, "recovered"));
        service();
        assert_reply(fresh, Role::Assistant, "recovered", 1);
        assert_eq!(state().unwrap().panel.pending(), 0);
        assert_eq!(llm_bridge_glue::stats().submitted, 2);
        assert_eq!(llm_bridge_glue::stats().completed, 2);
    }

    #[test]
    fn helper_exit_before_first_heartbeat_wins_over_readiness_deadline() {
        let _transport = TransportFixture::open_without_heartbeat();
        let _window = WindowFixture::open();
        os::exit("world_projector", 0);
        let id = queue("helper exited");
        service();
        os::exit("llm_bridge", -1);
        os::set_time(super::recovery::PROJECTOR_WAIT_NS);
        service();
        assert_reply(id, Role::Error, super::recovery::HELPER_EXITED_REASON, 0);
        assert_eq!(llm_bridge_glue::stats().completed, 1);
        service();
        assert_eq!(llm_bridge_glue::stats().completed, 1);
        assert_eq!(llm_bridge_glue::stats().worker_spawns, 0);
    }

    #[test]
    fn buffered_success_survives_clock_loss_before_window_service() {
        let _transport = TransportFixture::open();
        let _window = WindowFixture::open();
        os::set_time(1_000_000_000);
        os::exit("world_projector", 0);
        let first = queue("accepted before clock loss");
        service();
        assert_eq!(state().unwrap().pending.len(), 0);
        assert_eq!(llm_bridge_glue::stats().submitted, 1);
        assert_eq!(llm_bridge_glue::stats().completed, 0);
        assert_eq!(llm_bridge_glue::stats().worker_spawns, 1);

        // A complete successful response is on the real bridge ring before
        // the next pass. The second prompt is still owned by the window.
        os::reply(&chunk(first, 0, STATUS_DONE, "buffered answer"));
        let second = queue("not submitted before clock loss");
        assert!(second > first);
        assert_eq!(state().unwrap().pending.len(), 1);
        assert_eq!(llm_bridge_glue::stats().submitted, 1);
        os::set_clock_available(false);
        service();
        assert_reply(first, Role::Assistant, "buffered answer", 1);
        assert_reply(second, Role::Error, llm_bridge_glue::CLOCK_UNAVAILABLE_REASON, 0);
        assert_eq!(state().unwrap().pending.len(), 0);
        assert_eq!(state().unwrap().panel.pending(), 0);
        assert_eq!(llm_bridge_glue::stats().submitted, 1);
        assert_eq!(llm_bridge_glue::stats().received, 1);
        assert_eq!(llm_bridge_glue::stats().completed, 1);
        assert_eq!(llm_bridge_glue::failure_reason(), Some(llm_bridge_glue::CLOCK_UNAVAILABLE_REASON));

        // Repeated service and a duplicate terminal response cannot count or
        // deliver Done a second time, or overwrite the successful transcript.
        os::reply(&chunk(first, 0, STATUS_DONE, "duplicate"));
        service();
        assert_reply(first, Role::Assistant, "buffered answer", 1);
        assert_reply(second, Role::Error, llm_bridge_glue::CLOCK_UNAVAILABLE_REASON, 0);
        assert_eq!(llm_bridge_glue::stats().received, 1);
        assert_eq!(llm_bridge_glue::stats().completed, 1);

        // Restored calibration accepts a new ID without reopening. The failed
        // unsubmitted ID never enters the transport's completion accounting.
        os::set_clock_available(true);
        os::set_time(2_000_000_000);
        let third = queue("after recovery");
        assert!(third > second);
        service();
        assert_eq!(llm_bridge_glue::failure_reason(), None);
        assert_eq!(state().unwrap().pending.len(), 0);
        assert_eq!(state().unwrap().panel.pending(), 1);
        assert_eq!(llm_bridge_glue::stats().submitted, 2);
        os::reply(&chunk(third, 0, STATUS_DONE, "recovered answer"));
        service();
        assert_reply(first, Role::Assistant, "buffered answer", 1);
        assert_reply(second, Role::Error, llm_bridge_glue::CLOCK_UNAVAILABLE_REASON, 0);
        assert_reply(third, Role::Assistant, "recovered answer", 1);
        assert_eq!(state().unwrap().panel.pending(), 0);
        assert_eq!(state().unwrap().pending.len(), 0);
        assert_eq!(llm_bridge_glue::stats().received, 2);
        assert_eq!(llm_bridge_glue::stats().completed, 2);

        llm_bridge_glue::stop();
        assert_eq!(os::live_regions(), 0);
        let events = os::events();
        let last_wait = events.iter().rposition(|e| e.starts_with("wait:")).unwrap();
        let first_free = events.iter().position(|e| e.starts_with("release:")).unwrap();
        assert!(last_wait < first_free, "children leave before region release");
        assert!(!llm_bridge_glue::stats().started);
        assert_eq!(llm_bridge_glue::stats().submitted, 0);
        assert_eq!(llm_bridge_glue::stats().completed, 0);
        assert_eq!(llm_bridge_glue::failure_reason(), None);
    }

    #[test]
    fn projector_nonzero_exit_fails_requests_blocks_worker_and_recovers_on_reopen() {
        for code in [3_i64, 4, 5] {
            let _transport = TransportFixture::open();
            let _window = WindowFixture::open();
            os::set_time(1_000_000_000);
            let first = queue("buffered before projector fail");
            let second = queue("still waiting on projector");
            service();
            assert_eq!(state().unwrap().pending.len(), 0);
            assert_eq!(state().unwrap().panel.pending(), 2);
            assert_eq!(llm_bridge_glue::stats().submitted, 2);
            assert_eq!(llm_bridge_glue::stats().worker_spawns, 0);

            // A buffered terminal reply survives; remaining accepted requests
            // fail immediately on the non-zero projector exit without spawning
            // a worker or waiting for PROJECTOR_WAIT_NS.
            os::reply(&chunk(first, 0, STATUS_DONE, "buffered"));
            os::exit("world_projector", code);
            service();
            assert_reply(first, Role::Assistant, "buffered", 1);
            assert_reply(second, Role::Error, super::recovery::PROJECTOR_STALLED_REASON, 0);
            assert_eq!(state().unwrap().panel.pending(), 0);
            assert_eq!(state().unwrap().pending.len(), 0);
            assert_eq!(llm_bridge_glue::stats().worker_spawns, 0);
            assert_eq!(llm_bridge_glue::stats().submitted, 2);
            assert_eq!(llm_bridge_glue::stats().received, 1);
            assert_eq!(llm_bridge_glue::stats().completed, 2);
            assert!(llm_bridge_glue::gave_up());
            assert_eq!(
                llm_bridge_glue::failure_reason(),
                Some(super::recovery::PROJECTOR_STALLED_REASON)
            );

            // Repeated ticks and duplicate replies stay silent; new prompts are
            // rejected before queueing and failed via the existing window path.
            os::reply(&chunk(first, 0, STATUS_DONE, "duplicate"));
            service();
            assert_reply(first, Role::Assistant, "buffered", 1);
            assert_eq!(llm_bridge_glue::stats().received, 1);
            assert_eq!(llm_bridge_glue::stats().completed, 2);
            assert_eq!(llm_bridge_glue::stats().worker_spawns, 0);
            let after_fail = queue("typed after projector exit");
            service();
            assert_reply(after_fail, Role::Error, super::recovery::PROJECTOR_STALLED_REASON, 0);
            assert_eq!(state().unwrap().panel.pending(), 0);
            assert_eq!(state().unwrap().pending.len(), 0);
            assert_eq!(llm_bridge_glue::stats().submitted, 2);
            assert_eq!(llm_bridge_glue::stats().refusals, 0);
            assert_eq!(llm_bridge_glue::stats().completed, 2);
            assert_eq!(llm_bridge_glue::stats().worker_spawns, 0);

            // Closing cleans up the remaining live helper before releasing regions,
            // and reopening with a healthy exit-0 projector spawns the worker.
            llm_bridge_glue::stop();
            assert_eq!(os::live_regions(), 0);
            let events = os::events();
            let last_wait = events.iter().rposition(|e| e.starts_with("wait:")).unwrap();
            let first_free = events.iter().position(|e| e.starts_with("release:")).unwrap();
            assert!(last_wait < first_free, "children leave before region release");
            assert!(!llm_bridge_glue::stats().started);
            assert!(!llm_bridge_glue::gave_up());
            assert_eq!(llm_bridge_glue::failure_reason(), None);

            assert!(llm_bridge_glue::start_transport());
            os::heartbeat();
            os::exit("world_projector", 0);
            let reopened = queue("after close and reopen");
            service();
            assert!(!llm_bridge_glue::gave_up());
            assert_eq!(llm_bridge_glue::failure_reason(), None);
            assert_eq!(llm_bridge_glue::stats().worker_spawns, 1);
            assert_eq!(llm_bridge_glue::stats().submitted, 1);
            os::reply(&chunk(reopened, 0, STATUS_DONE, "reopened"));
            service();
            assert_reply(reopened, Role::Assistant, "reopened", 1);
            assert_eq!(state().unwrap().panel.pending(), 0);
            assert_eq!(llm_bridge_glue::stats().completed, 1);
        }
    }

    #[test]
    fn projector_nonzero_exit_when_idle_after_timeout_or_with_helper_exit() {
        // 1. Non-zero exit while idle latches immediately before any prompt arrives.
        {
            let _transport = TransportFixture::open();
            let _window = WindowFixture::open();
            os::set_time(1_000_000_000);
            os::exit("world_projector", 3);
            service();
            assert!(llm_bridge_glue::gave_up());
            assert_eq!(
                llm_bridge_glue::failure_reason(),
                Some(super::recovery::PROJECTOR_STALLED_REASON)
            );
            assert_eq!(llm_bridge_glue::stats().worker_spawns, 0);
            assert_eq!(llm_bridge_glue::stats().completed, 0);

            let id = queue("prompt after idle projector failure");
            service();
            assert_reply(id, Role::Error, super::recovery::PROJECTOR_STALLED_REASON, 0);
            assert_eq!(llm_bridge_glue::stats().submitted, 0);
            assert_eq!(llm_bridge_glue::stats().completed, 0);
            assert_eq!(llm_bridge_glue::stats().worker_spawns, 0);
        }

        // 2. A late non-zero projector exit after timeout stays terminal (unlike exit 0).
        {
            let _transport = TransportFixture::open();
            let _window = WindowFixture::open();
            let old = queue("timed out waiting for projector");
            service();
            os::set_time(super::recovery::PROJECTOR_WAIT_NS);
            service();
            assert_reply(old, Role::Error, super::recovery::PROJECTOR_STALLED_REASON, 0);
            assert!(llm_bridge_glue::gave_up());

            os::exit("world_projector", 5);
            service();
            assert!(llm_bridge_glue::gave_up());
            assert_eq!(
                llm_bridge_glue::failure_reason(),
                Some(super::recovery::PROJECTOR_STALLED_REASON)
            );
            assert!(!llm_bridge_glue::submit("must not recover on non-zero exit", 99));
            assert_eq!(llm_bridge_glue::stats().worker_spawns, 0);
        }

        // 3. Simultaneous helper exit and non-zero projector exit: helper exit wins once.
        {
            let _transport = TransportFixture::open();
            let _window = WindowFixture::open();
            os::set_time(1_000_000_000);
            let id = queue("simultaneous exits");
            service();
            os::exit("llm_bridge", -1);
            os::exit("world_projector", 4);
            service();
            assert_reply(id, Role::Error, super::recovery::HELPER_EXITED_REASON, 0);
            assert_eq!(
                llm_bridge_glue::failure_reason(),
                Some(super::recovery::HELPER_EXITED_REASON)
            );
            assert_eq!(llm_bridge_glue::stats().completed, 1);
            assert_eq!(llm_bridge_glue::stats().worker_spawns, 0);
            service();
            assert_eq!(llm_bridge_glue::stats().completed, 1);
            assert_eq!(state().unwrap().panel.dropped_events(), 0);
        }
    }

    #[test]
    fn start_missing_embedded_binary_releases_nothing_and_gives_up() {
        for binary in ["world_projector", "llm_bridge", "m2_llm_worker"] {
            let _transport = TransportFixture::unstarted();
            let _window = WindowFixture::open();
            os::set_missing_binary(Some(binary));

            for _ in 1..super::llm_start_gate::MAX_START_ATTEMPTS {
                assert!(!llm_bridge_glue::start_transport());
                assert_eq!(os::live_regions(), 0);
                assert_eq!(os::live_children(), 0);
                assert!(os::events().is_empty());
                assert!(!llm_bridge_glue::stats().started);
                assert!(!llm_bridge_glue::gave_up());
                assert_eq!(llm_bridge_glue::failure_reason(), None);
            }

            let id = queue("missing embedded binary");
            service();
            assert_reply(id, Role::Error, llm_bridge_glue::START_FAILED_REASON, 0);
            assert_eq!(state().unwrap().pending.len(), 0);
            assert_eq!(state().unwrap().panel.pending(), 0);
            assert_eq!(os::live_regions(), 0);
            assert_eq!(os::live_children(), 0);
            assert!(os::events().is_empty());
            assert!(!llm_bridge_glue::stats().started);
            assert_eq!(llm_bridge_glue::stats().submitted, 0);
            assert!(llm_bridge_glue::gave_up());
            assert_eq!(
                llm_bridge_glue::failure_reason(),
                Some(llm_bridge_glue::START_FAILED_REASON)
            );

            assert!(!llm_bridge_glue::start_transport());
            assert!(os::events().is_empty());

            llm_bridge_glue::stop();
            os::set_missing_binary(None);
            assert!(!llm_bridge_glue::gave_up());
            assert_eq!(llm_bridge_glue::failure_reason(), None);
            assert!(llm_bridge_glue::start_transport());
            assert_eq!(os::live_regions(), 8);
            assert_eq!(os::live_children(), 2);
        }
    }

    #[test]
    fn start_partial_region_create_refusal_releases_allocated_regions_and_gives_up() {
        for created_before_fail in [0_usize, 4, 7] {
            let _transport = TransportFixture::unstarted();
            let _window = WindowFixture::open();
            os::set_max_regions(Some(created_before_fail));

            for attempt in 1..super::llm_start_gate::MAX_START_ATTEMPTS {
                assert!(!llm_bridge_glue::start_transport());
                assert_eq!(os::live_regions(), 0);
                assert_eq!(os::live_children(), 0);
                assert!(!llm_bridge_glue::stats().started);
                assert!(!llm_bridge_glue::gave_up());
                assert_eq!(llm_bridge_glue::failure_reason(), None);
                let events = os::events();
                assert_eq!(
                    events.iter().filter(|e| e.starts_with("release:")).count(),
                    created_before_fail * attempt as usize
                );
                assert!(!events.iter().any(|e| e.starts_with("spawn:")));
            }

            let id = queue("region create refused");
            service();
            assert_reply(id, Role::Error, llm_bridge_glue::START_FAILED_REASON, 0);
            assert_eq!(state().unwrap().pending.len(), 0);
            assert_eq!(state().unwrap().panel.pending(), 0);
            assert_eq!(os::live_regions(), 0);
            assert_eq!(os::live_children(), 0);
            assert!(!llm_bridge_glue::stats().started);
            assert!(llm_bridge_glue::gave_up());
            assert_eq!(
                llm_bridge_glue::failure_reason(),
                Some(llm_bridge_glue::START_FAILED_REASON)
            );
            let events = os::events();
            let expected_releases =
                created_before_fail * super::llm_start_gate::MAX_START_ATTEMPTS as usize;
            assert_eq!(
                events.iter().filter(|e| e.starts_with("release:")).count(),
                expected_releases
            );
            assert!(!events.iter().any(|e| e.starts_with("spawn:")));

            // After give-up, no further start attempt allocates or releases regions.
            assert!(!llm_bridge_glue::start_transport());
            assert_eq!(os::events().len(), events.len());

            llm_bridge_glue::stop();
            os::set_max_regions(None);
            assert!(llm_bridge_glue::start_transport());
            assert_eq!(os::live_regions(), 8);
            assert_eq!(os::live_children(), 2);
        }
    }

    #[test]
    fn start_missing_phys_base_releases_all_regions_and_gives_up() {
        let _transport = TransportFixture::unstarted();
        let _window = WindowFixture::open();
        os::set_phys_base_available(false);

        for attempt in 1..super::llm_start_gate::MAX_START_ATTEMPTS {
            assert!(!llm_bridge_glue::start_transport());
            assert_eq!(os::live_regions(), 0);
            assert_eq!(os::live_children(), 0);
            assert!(!llm_bridge_glue::stats().started);
            assert!(!llm_bridge_glue::gave_up());
            assert_eq!(llm_bridge_glue::failure_reason(), None);
            let events = os::events();
            assert_eq!(
                events.iter().filter(|e| e.starts_with("release:")).count(),
                8 * attempt as usize
            );
            assert!(!events.iter().any(|e| e.starts_with("spawn:")));
        }

        let id = queue("missing phys_base");
        service();
        assert_reply(id, Role::Error, llm_bridge_glue::START_FAILED_REASON, 0);
        assert_eq!(state().unwrap().pending.len(), 0);
        assert_eq!(state().unwrap().panel.pending(), 0);
        assert_eq!(os::live_regions(), 0);
        assert_eq!(os::live_children(), 0);
        assert!(!llm_bridge_glue::stats().started);
        assert!(llm_bridge_glue::gave_up());
        assert_eq!(
            llm_bridge_glue::failure_reason(),
            Some(llm_bridge_glue::START_FAILED_REASON)
        );
        let events = os::events();
        assert_eq!(
            events.iter().filter(|e| e.starts_with("release:")).count(),
            8 * super::llm_start_gate::MAX_START_ATTEMPTS as usize
        );
        assert!(!events.iter().any(|e| e.starts_with("spawn:")));

        assert!(!llm_bridge_glue::start_transport());
        assert_eq!(os::events().len(), events.len());

        llm_bridge_glue::stop();
        os::set_phys_base_available(true);
        assert!(llm_bridge_glue::start_transport());
        assert_eq!(os::live_regions(), 8);
        assert_eq!(os::live_children(), 2);
    }

    #[test]
    fn start_projector_spawn_refusal_releases_all_regions_and_gives_up() {
        let _transport = TransportFixture::unstarted();
        let _window = WindowFixture::open();
        os::set_refuse_spawn(Some("world_projector"));

        for attempt in 1..super::llm_start_gate::MAX_START_ATTEMPTS {
            assert!(!llm_bridge_glue::start_transport());
            assert_eq!(os::live_regions(), 0);
            assert_eq!(os::live_children(), 0);
            assert!(!llm_bridge_glue::stats().started);
            assert!(!llm_bridge_glue::gave_up());
            assert_eq!(llm_bridge_glue::failure_reason(), None);
            let events = os::events();
            assert_eq!(
                events.iter().filter(|e| e.starts_with("release:")).count(),
                8 * attempt as usize
            );
            assert!(!events.iter().any(|e| e.starts_with("spawn:")));
        }

        let id = queue("projector spawn refused");
        service();
        assert_reply(id, Role::Error, llm_bridge_glue::START_FAILED_REASON, 0);
        assert_eq!(state().unwrap().pending.len(), 0);
        assert_eq!(state().unwrap().panel.pending(), 0);
        assert_eq!(os::live_regions(), 0);
        assert_eq!(os::live_children(), 0);
        assert!(!llm_bridge_glue::stats().started);
        assert!(llm_bridge_glue::gave_up());
        assert_eq!(
            llm_bridge_glue::failure_reason(),
            Some(llm_bridge_glue::START_FAILED_REASON)
        );
        let events = os::events();
        assert_eq!(
            events.iter().filter(|e| e.starts_with("release:")).count(),
            8 * super::llm_start_gate::MAX_START_ATTEMPTS as usize
        );
        assert!(!events.iter().any(|e| e.starts_with("spawn:")));

        assert!(!llm_bridge_glue::start_transport());
        assert_eq!(os::events().len(), events.len());

        llm_bridge_glue::stop();
        os::set_refuse_spawn(None);
        assert!(llm_bridge_glue::start_transport());
        assert_eq!(os::live_regions(), 8);
        assert_eq!(os::live_children(), 2);
    }

    #[test]
    fn start_helper_spawn_refusal_terminates_waits_projector_releases_regions_and_gives_up() {
        // 1. Exhaust all StartGate retries: each attempt must terminate and wait
        //    the already-spawned projector before releasing all 8 regions.
        {
            let _transport = TransportFixture::unstarted();
            let _window = WindowFixture::open();
            os::set_refuse_spawn(Some("llm_bridge"));

            for attempt in 1..super::llm_start_gate::MAX_START_ATTEMPTS {
                assert!(!llm_bridge_glue::start_transport());
                assert_eq!(os::live_regions(), 0);
                assert_eq!(os::live_children(), 0);
                assert!(!llm_bridge_glue::stats().started);
                assert!(!llm_bridge_glue::gave_up());
                assert_eq!(llm_bridge_glue::failure_reason(), None);
                let events = os::events();
                let base = (attempt as usize - 1) * 11;
                assert_eq!(events.len(), attempt as usize * 11);
                assert_eq!(events[base], "spawn:world_projector");
                assert_eq!(events[base + 1], format!("terminate:{attempt}"));
                assert_eq!(events[base + 2], format!("wait:{attempt}"));
                assert!(events[base + 3..base + 11].iter().all(|e| e.starts_with("release:")));
            }

            let id = queue("helper spawn refused");
            service();
            assert_reply(id, Role::Error, llm_bridge_glue::START_FAILED_REASON, 0);
            assert_eq!(state().unwrap().pending.len(), 0);
            assert_eq!(state().unwrap().panel.pending(), 0);
            assert_eq!(os::live_regions(), 0);
            assert_eq!(os::live_children(), 0);
            assert!(!llm_bridge_glue::stats().started);
            assert!(llm_bridge_glue::gave_up());
            assert_eq!(
                llm_bridge_glue::failure_reason(),
                Some(llm_bridge_glue::START_FAILED_REASON)
            );
            let attempts = super::llm_start_gate::MAX_START_ATTEMPTS as usize;
            let events = os::events();
            assert_eq!(events.len(), attempts * 11);
            let base = (attempts - 1) * 11;
            assert_eq!(events[base], "spawn:world_projector");
            assert_eq!(events[base + 1], format!("terminate:{attempts}"));
            assert_eq!(events[base + 2], format!("wait:{attempts}"));
            assert!(events[base + 3..base + 11].iter().all(|e| e.starts_with("release:")));
            assert!(!events.iter().any(|e| e.as_str() == "spawn:llm_bridge"));

            // No further projector spawn or region wave after StartGate gives up.
            assert!(!llm_bridge_glue::start_transport());
            assert_eq!(os::events().len(), events.len());

            llm_bridge_glue::stop();
            os::set_refuse_spawn(None);
            assert!(llm_bridge_glue::start_transport());
            assert_eq!(os::live_regions(), 8);
            assert_eq!(os::live_children(), 2);
        }

        // 2. Transient refusal cleared before the final retry starts cleanly and
        //    delivers the queued prompt without reopening the window.
        {
            let _transport = TransportFixture::unstarted();
            let _window = WindowFixture::open();
            os::set_time(1_000_000_000);
            os::set_refuse_spawn(Some("llm_bridge"));

            assert!(!llm_bridge_glue::start_transport());
            let id = queue("succeeds on third attempt");
            service();
            assert_eq!(os::live_regions(), 0);
            assert_eq!(os::live_children(), 0);
            assert!(!llm_bridge_glue::stats().started);
            assert!(!llm_bridge_glue::gave_up());
            assert_eq!(llm_bridge_glue::failure_reason(), None);
            assert_eq!(state().unwrap().pending.len(), 1);
            assert_eq!(state().unwrap().panel.pending(), 1);

            os::set_refuse_spawn(None);
            service();
            assert!(llm_bridge_glue::stats().started);
            assert!(!llm_bridge_glue::gave_up());
            assert_eq!(os::live_regions(), 8);
            assert_eq!(os::live_children(), 2);
            assert_eq!(state().unwrap().pending.len(), 0);
            assert_eq!(llm_bridge_glue::stats().submitted, 1);

            os::heartbeat();
            os::exit("world_projector", 0);
            service();
            assert_eq!(llm_bridge_glue::stats().worker_spawns, 1);
            os::reply(&chunk(id, 0, STATUS_DONE, "third try worked"));
            service();
            assert_reply(id, Role::Assistant, "third try worked", 1);
            assert_eq!(state().unwrap().panel.pending(), 0);
            assert_eq!(llm_bridge_glue::stats().completed, 1);
        }
    }

    #[test]
    fn worker_nonzero_exit_arms_and_settles_after_quiet_ticks_then_recovers() {
        let _transport = TransportFixture::open();
        let _window = WindowFixture::open();
        os::set_time(1_000_000_000);
        os::exit("world_projector", 0);

        let buffered = queue("buffered before crash");
        let unanswered = queue("unanswered after crash");
        service();
        assert_eq!(llm_bridge_glue::stats().submitted, 2);
        assert_eq!(llm_bridge_glue::stats().worker_spawns, 1);
        assert_eq!(os::live_children(), 2);
        assert_eq!(state().unwrap().panel.pending(), 2);

        // Non-zero worker exit with zero delivered chunks arms failure rather
        // than firing immediately, so a helper-buffered reply is preserved.
        os::exit("m2_llm_worker", 9);
        service();
        assert_eq!(llm_bridge_glue::stats().worker_exits, 1);
        assert_eq!(llm_bridge_glue::stats().last_worker_code, 9);
        assert_eq!(llm_bridge_glue::stats().worker_spawns, 1);
        assert_eq!(os::live_children(), 1);
        assert_eq!(state().unwrap().panel.pending(), 2);
        assert_eq!(llm_bridge_glue::stats().completed, 0);

        // A helper-buffered terminal reply arriving while armed is delivered intact.
        os::forward_reply(&chunk(buffered, 0, STATUS_DONE, "helper buffered"));
        service();
        assert_reply(buffered, Role::Assistant, "helper buffered", 1);
        assert_eq!(llm_bridge_glue::stats().completed, 1);
        assert_eq!(state().unwrap().panel.pending(), 1);
        assert_eq!(llm_bridge_glue::stats().worker_spawns, 1);

        // Bounded quiet ticks settle the remaining unanswered request without
        // respawning, leaving no prompt stuck on "ai> ...".
        os::set_time(1_250_000_000);
        for _ in 0..4 {
            if state().unwrap().panel.pending() == 0 {
                break;
            }
            service();
        }
        assert_reply(buffered, Role::Assistant, "helper buffered", 1);
        assert_reply(unanswered, Role::Error, "the model could not answer this request", 0);
        assert_eq!(state().unwrap().panel.pending(), 0);
        assert_eq!(state().unwrap().pending.len(), 0);
        assert_eq!(llm_bridge_glue::stats().completed, 2);
        assert_eq!(llm_bridge_glue::stats().worker_spawns, 1);
        assert!(!llm_bridge_glue::gave_up());
        assert_eq!(llm_bridge_glue::failure_reason(), None);

        // Once settled, a subsequent prompt spawns a fresh worker without reopening.
        os::set_time(1_500_000_000);
        let third = queue("after worker crash settled");
        service();
        assert_eq!(llm_bridge_glue::stats().worker_spawns, 2);
        assert_eq!(os::live_children(), 2);
        os::forward_reply(&chunk(third, 0, STATUS_DONE, "worker recovered"));
        service();
        assert_reply(third, Role::Assistant, "worker recovered", 1);
        assert_eq!(state().unwrap().panel.pending(), 0);
        assert_eq!(llm_bridge_glue::stats().completed, 3);
        assert_eq!(llm_bridge_glue::stats().responses_forwarded, 2);
    }

    #[test]
    fn worker_nonzero_exit_preserves_helper_buffered_multi_chunk_reply() {
        let _transport = TransportFixture::open();
        let _window = WindowFixture::open();
        os::set_time(1_000_000_000);
        os::exit("world_projector", 0);

        let first = queue("buffered in helper");
        let second = queue("never answered");
        service();
        assert_eq!(llm_bridge_glue::stats().worker_spawns, 1);
        assert_eq!(state().unwrap().panel.pending(), 2);

        // Tick 1: worker exits non-zero before the helper forwards its chunks.
        // Failure is armed (fail_quiet = 1), preserving both pending replies.
        os::exit("m2_llm_worker", 1);
        service();
        assert_eq!(llm_bridge_glue::stats().worker_exits, 1);
        assert_eq!(llm_bridge_glue::stats().last_worker_code, 1);
        assert_eq!(state().unwrap().panel.pending(), 2);
        assert_eq!(llm_bridge_glue::stats().completed, 0);

        // Tick 2: helper forwards chunk 0 and bumps responses_forwarded (0 -> 1);
        // drain delivers chunk 0 and settle_failure resets fail_quiet to 0.
        os::forward_reply(&chunk(first, 0, STATUS_RUNNING, "part 1 "));
        service();
        assert_eq!(llm_bridge_glue::stats().received, 1);
        assert_eq!(llm_bridge_glue::stats().responses_forwarded, 1);
        assert_eq!(state().unwrap().panel.pending(), 2);
        assert_eq!(llm_bridge_glue::stats().completed, 0);
        assert_eq!(llm_bridge_glue::stats().worker_spawns, 1);

        // Tick 3: one quiet tick advances fail_quiet from 0 to 1 without firing,
        // proving responses_forwarded reset the quiet counter.
        service();
        assert_eq!(state().unwrap().panel.pending(), 2);
        assert_eq!(llm_bridge_glue::stats().completed, 0);

        // Tick 4: helper forwards final chunk 1 (STATUS_DONE, responses_forwarded 1 -> 2).
        // First request completes intact; second remains pending until two quiet ticks.
        os::forward_reply(&chunk(first, 1, STATUS_DONE, "part 2"));
        service();
        assert_reply(first, Role::Assistant, "part 1 part 2", 2);
        assert_eq!(llm_bridge_glue::stats().received, 2);
        assert_eq!(llm_bridge_glue::stats().completed, 1);
        assert_eq!(llm_bridge_glue::stats().responses_forwarded, 2);
        assert_eq!(state().unwrap().panel.pending(), 1);

        // Tick 5 (fail_quiet = 1) keeps second pending; Tick 6 (fail_quiet = 2) fails it.
        service();
        assert_eq!(state().unwrap().panel.pending(), 1);
        assert_eq!(llm_bridge_glue::stats().completed, 1);
        service();
        assert_reply(first, Role::Assistant, "part 1 part 2", 2);
        assert_reply(second, Role::Error, "the model could not answer this request", 0);
        assert_eq!(state().unwrap().panel.pending(), 0);
        assert_eq!(llm_bridge_glue::stats().completed, 2);
        assert_eq!(llm_bridge_glue::stats().worker_spawns, 1);
    }

    #[test]
    fn worker_spawn_refusal_exhausts_idle_spawns_and_fails_without_spawning() {
        let _transport = TransportFixture::open();
        let _window = WindowFixture::open();
        os::exit("world_projector", 0);
        os::set_refuse_spawn(Some("m2_llm_worker"));

        let first = queue("worker refused 1");
        let second = queue("worker refused 2");

        // Eight refused spawn attempts spaced by RESPAWN_GAP_NS (250 ms) exhaust
        // MAX_IDLE_SPAWNS without spawning any worker; sub-gap ticks do not count.
        let mut now = 1_000_000_000_u64;
        for attempt in 0..8_u32 {
            os::set_time(now);
            service();
            assert_eq!(llm_bridge_glue::stats().worker_spawns, 0);
            assert_eq!(llm_bridge_glue::stats().worker_exits, 0);
            assert_eq!(os::live_children(), 1);
            assert_eq!(state().unwrap().panel.pending(), 2);
            assert_eq!(llm_bridge_glue::stats().completed, 0);
            if attempt < 7 {
                os::set_time(now + 250_000_000 - 1);
                service();
                assert_eq!(state().unwrap().panel.pending(), 2);
                now += 250_000_000;
            }
        }

        // Next tick sees spawns_since_progress >= MAX_IDLE_SPAWNS (before RESPAWN_GAP_NS)
        // and arms "no worker could answer this request" (fail_quiet = 1).
        service();
        assert_eq!(state().unwrap().panel.pending(), 2);
        assert_eq!(llm_bridge_glue::stats().completed, 0);

        // Second quiet tick settles and fails both outstanding requests.
        service();
        assert_reply(first, Role::Error, "no worker could answer this request", 0);
        assert_reply(second, Role::Error, "no worker could answer this request", 0);
        assert_eq!(state().unwrap().panel.pending(), 0);
        assert_eq!(llm_bridge_glue::stats().completed, 2);
        assert_eq!(llm_bridge_glue::stats().worker_spawns, 0);
        assert_eq!(llm_bridge_glue::stats().worker_exits, 0);
        assert!(!llm_bridge_glue::gave_up());
        assert_eq!(llm_bridge_glue::failure_reason(), None);
        assert!(!os::events().iter().any(|e| e.as_str() == "spawn:m2_llm_worker"));

        // Clearing the refusal lets a fresh prompt spawn a worker and succeed.
        os::set_refuse_spawn(None);
        os::set_time(now + 250_000_000);
        let third = queue("spawn allowed again");
        service();
        assert_eq!(llm_bridge_glue::stats().worker_spawns, 1);
        assert_eq!(os::live_children(), 2);
        os::forward_reply(&chunk(third, 0, STATUS_DONE, "spawn allowed"));
        service();
        assert_reply(third, Role::Assistant, "spawn allowed", 1);
        assert_eq!(state().unwrap().panel.pending(), 0);
        assert_eq!(llm_bridge_glue::stats().completed, 3);
    }

    #[test]
    fn worker_idle_zero_exits_exhaust_max_idle_spawns_and_fail_requests() {
        // 1. Eight consecutive exit-0 workers with zero replies exhaust MAX_IDLE_SPAWNS
        //    and fail every outstanding request with "no worker could answer this request".
        {
            let _transport = TransportFixture::open();
            let _window = WindowFixture::open();
            os::exit("world_projector", 0);

            let first = queue("zero-exit worker 1");
            let second = queue("zero-exit worker 2");

            let mut now = 1_000_000_000_u64;
            for n in 1..=8_u32 {
                os::set_time(now);
                service();
                assert_eq!(llm_bridge_glue::stats().worker_spawns, n);
                assert_eq!(os::live_children(), 2);

                os::exit("m2_llm_worker", 0);
                service();
                assert_eq!(llm_bridge_glue::stats().worker_exits, n);
                assert_eq!(llm_bridge_glue::stats().last_worker_code, 0);
                assert_eq!(os::live_children(), 1);
                assert_eq!(state().unwrap().panel.pending(), 2);
                assert_eq!(llm_bridge_glue::stats().completed, 0);
                if n < 8 {
                    now += 250_000_000;
                }
            }

            // Reaping the 8th worker already saw spawns_since_progress == 8, armed
            // failure, and counted fail_quiet = 1; one more quiet tick fires it.
            service();
            assert_reply(first, Role::Error, "no worker could answer this request", 0);
            assert_reply(second, Role::Error, "no worker could answer this request", 0);
            assert_eq!(state().unwrap().panel.pending(), 0);
            assert_eq!(llm_bridge_glue::stats().completed, 2);
            assert_eq!(llm_bridge_glue::stats().worker_spawns, 8);
            assert_eq!(llm_bridge_glue::stats().worker_exits, 8);
            assert!(!llm_bridge_glue::gave_up());
            assert_eq!(llm_bridge_glue::failure_reason(), None);

            // fail_outstanding reset spawns_since_progress, so a fresh prompt spawns #9.
            os::set_time(now + 250_000_000);
            let third = queue("after idle spawn exhaustion");
            service();
            assert_eq!(llm_bridge_glue::stats().worker_spawns, 9);
            os::forward_reply(&chunk(third, 0, STATUS_DONE, "fresh worker"));
            service();
            assert_reply(third, Role::Assistant, "fresh worker", 1);
            assert_eq!(state().unwrap().panel.pending(), 0);
            assert_eq!(llm_bridge_glue::stats().completed, 3);
        }

        // 2. A non-zero exit after delivering a partial STATUS_RUNNING chunk does not
        //    immediately arm failure (received != received_at_spawn); a replacement
        //    worker spawns after RESPAWN_GAP_NS, and only a subsequent zero-progress
        //    non-zero exit arms and settles failure so the prompt cannot hang forever.
        {
            let _transport = TransportFixture::open();
            let _window = WindowFixture::open();
            os::set_time(1_000_000_000);
            os::exit("world_projector", 0);

            let id = queue("partial chunk then crash");
            service();
            assert_eq!(llm_bridge_glue::stats().worker_spawns, 1);

            os::forward_reply(&chunk(id, 0, STATUS_RUNNING, "partial "));
            service();
            assert_eq!(llm_bridge_glue::stats().received, 1);
            assert_eq!(state().unwrap().panel.pending(), 1);

            os::exit("m2_llm_worker", 2);
            service();
            service();
            service();
            assert_eq!(llm_bridge_glue::stats().worker_exits, 1);
            assert_eq!(llm_bridge_glue::stats().last_worker_code, 2);
            assert_eq!(llm_bridge_glue::stats().worker_spawns, 1);
            assert_eq!(state().unwrap().panel.pending(), 1);
            assert_eq!(llm_bridge_glue::stats().completed, 0);

            os::set_time(1_250_000_000);
            service();
            assert_eq!(llm_bridge_glue::stats().worker_spawns, 2);
            assert_eq!(os::live_children(), 2);

            os::exit("m2_llm_worker", 2);
            service();
            assert_eq!(state().unwrap().panel.pending(), 1);
            service();
            assert_reply(id, Role::Error, "the model could not answer this request", 1);
            assert_eq!(state().unwrap().panel.pending(), 0);
            assert_eq!(llm_bridge_glue::stats().completed, 1);
            assert_eq!(llm_bridge_glue::stats().worker_spawns, 2);
            assert_eq!(llm_bridge_glue::stats().worker_exits, 2);
        }
    }

    #[test]
    fn worker_armed_failure_disarms_after_buffered_completion_and_fresh_prompt_succeeds() {
        let _transport = TransportFixture::open();
        let _window = WindowFixture::open();
        os::set_time(1_000_000_000);
        os::exit("world_projector", 0);

        let first = queue("answered in helper buffer");
        service();
        assert_eq!(llm_bridge_glue::stats().worker_spawns, 1);

        // Worker exits non-zero and arms failure before the helper forwards its reply.
        os::exit("m2_llm_worker", 1);
        service();
        assert_eq!(llm_bridge_glue::stats().completed, 0);
        assert_eq!(state().unwrap().panel.pending(), 1);

        // Helper delivers the buffered STATUS_DONE for `first`, emptying outstanding;
        // every request covered by the armed failure has completed, so fail_armed disarms.
        os::forward_reply(&chunk(first, 0, STATUS_DONE, "buffered ok"));
        service();
        assert_reply(first, Role::Assistant, "buffered ok", 1);
        assert_eq!(llm_bridge_glue::stats().completed, 1);
        assert_eq!(state().unwrap().panel.pending(), 0);

        // A fresh prompt queued on the next tick must spawn a new worker and succeed
        // rather than being blocked by stale fail_armed and failed without a spawn.
        os::set_time(2_000_000_000);
        let fresh = queue("new prompt after buffered completion");
        service();
        assert_eq!(llm_bridge_glue::stats().submitted, 2);
        assert_eq!(llm_bridge_glue::stats().worker_spawns, 2);
        assert_eq!(os::live_children(), 2);
        assert_eq!(state().unwrap().panel.pending(), 1);

        os::forward_reply(&chunk(fresh, 0, STATUS_DONE, "fresh answered"));
        service();
        assert_reply(first, Role::Assistant, "buffered ok", 1);
        assert_reply(fresh, Role::Assistant, "fresh answered", 1);
        assert_eq!(state().unwrap().panel.pending(), 0);
        assert_eq!(llm_bridge_glue::stats().completed, 2);
        assert_eq!(llm_bridge_glue::stats().worker_spawns, 2);
    }
}

#[test]
fn split_protocol_preserves_wire_layout_and_values() {
    use core::mem::{align_of, offset_of, size_of};
    use llm_bridge::{BridgeHeader, BRIDGE_MAGIC, BRIDGE_VERSION};

    assert_eq!((BRIDGE_MAGIC, BRIDGE_VERSION), (0x4C4C_4D42, 1));
    assert_eq!((REQ_SLOTS, RESP_SLOTS, PROMPT_CAP, TEXT_CAP), (8, 32, 192, 160));
    assert_eq!((size_of::<BridgeHeader>(), align_of::<BridgeHeader>()), (52, 4));
    assert_eq!([
        offset_of!(BridgeHeader, magic), offset_of!(BridgeHeader, version),
        offset_of!(BridgeHeader, stop), offset_of!(BridgeHeader, req_head),
        offset_of!(BridgeHeader, req_tail), offset_of!(BridgeHeader, resp_head),
        offset_of!(BridgeHeader, resp_tail), offset_of!(BridgeHeader, req_full_refusals),
        offset_of!(BridgeHeader, resp_full_refusals), offset_of!(BridgeHeader, requests_published),
        offset_of!(BridgeHeader, responses_forwarded), offset_of!(BridgeHeader, helper_alive),
        offset_of!(BridgeHeader, _pad),
    ], [0, 4, 8, 12, 16, 20, 24, 28, 32, 36, 40, 44, 48]);
    assert_eq!((size_of::<BridgeRequest>(), align_of::<BridgeRequest>()), (216, 8));
    assert_eq!([
        offset_of!(BridgeRequest, req_id), offset_of!(BridgeRequest, max_tokens),
        offset_of!(BridgeRequest, flags), offset_of!(BridgeRequest, prompt_len),
        offset_of!(BridgeRequest, _pad), offset_of!(BridgeRequest, prompt),
    ], [0, 8, 12, 16, 20, 24]);
    assert_eq!((size_of::<BridgeResponse>(), align_of::<BridgeResponse>()), (184, 8));
    assert_eq!([
        offset_of!(BridgeResponse, req_id), offset_of!(BridgeResponse, chunk_index),
        offset_of!(BridgeResponse, status), offset_of!(BridgeResponse, tokens),
        offset_of!(BridgeResponse, text_len), offset_of!(BridgeResponse, text),
    ], [0, 8, 12, 16, 20, 24]);
    assert_eq!((size_of::<BridgeRegion>(), align_of::<BridgeRegion>()), (7672, 8));
    assert_eq!([
        offset_of!(BridgeRegion, header), offset_of!(BridgeRegion, reqs),
        offset_of!(BridgeRegion, resps),
    ], [0, 56, 1784]);
    assert_eq!([
        STATUS_RUNNING, STATUS_DONE, llm_bridge::STATUS_ERROR,
        llm_bridge::STATUS_ABORTED, llm_bridge::STATUS_PROMPT_TOO_LONG,
    ], [1, 2, 3, 4, 5]);
}
