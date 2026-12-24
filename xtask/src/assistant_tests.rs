//! Host tests for the DESKTOP-7 assistant chat panel.
//!
//! `kernel/src/desktop/assistant.rs` is pure — no device, no `crate::` item, no
//! global — so it compiles into this host crate through `#[path]`, and the
//! rules the kernel runs are the rules asserted here: one `req_id` per message,
//! interleaved streams routed by id, bounded text, an input line, and a render
//! that reports only the rows it changed.

#![cfg(test)]
#![allow(dead_code)]

#[path = "reap_tests.rs"]
mod reap_tests;

#[path = "../../kernel/src/desktop/assistant.rs"]
pub mod assistant;
#[path = "../../kernel/src/elf_region_records.rs"]
mod elf_region_records;
#[path = "elf_sections_tests.rs"]
mod elf_sections_tests;
#[path = "elf_plan_tests.rs"]
mod elf_plan_tests;
#[path = "../../kernel/src/spawn_refs.rs"]
mod spawn_grant_buffers;
#[path = "../../kernel/src/spawn_args.rs"]
mod spawn_argument_buffers;

use aios_text_render::{PixelFormat, Surface};

use assistant::{
    Assistant, LlmEvent, RenderDamage, Role, MAX_DAMAGE_ROWS, MAX_INPUT_BYTES, MAX_MESSAGE_BYTES,
    MAX_TRANSCRIPT_BYTES,
};

const COLS: usize = 40;
const ROWS: usize = 10;
const CW: usize = 8;
const CH: usize = 8;

fn panel() -> Assistant {
    Assistant::new(COLS, ROWS)
}

fn buffer() -> Vec<u32> {
    vec![0u32; COLS * CW * ROWS * CH]
}

fn render(a: &mut Assistant, b: &mut [u32]) -> RenderDamage {
    let mut s = Surface::new(b, COLS * CW, ROWS * CH, COLS * CW, PixelFormat::GOP_BGR).unwrap();
    a.render(&mut s, CW, CH)
}

fn chunk(req_id: u64, index: u32, text: &str) -> LlmEvent<'_> {
    LlmEvent::Chunk {
        req_id,
        chunk_index: index,
        text,
    }
}

fn reply(a: &Assistant, req_id: u64) -> &assistant::Message {
    a.messages()
        .iter()
        .rev()
        .find(|m| m.req_id == req_id && m.role != Role::User)
        .expect("reply present")
}

#[test]
fn every_message_gets_its_own_req_id() {
    let mut a = panel();
    let first = a.submit("hello");
    let second = a.submit("world");
    assert!(
        first < second && first != second,
        "ids are unique and monotonic"
    );
    assert_eq!(
        a.messages().len(),
        4,
        "a question and its pending reply each"
    );
    assert_eq!(a.messages()[0].role, Role::User);
    assert_eq!(a.messages()[0].text, "hello");
    assert_eq!(a.messages()[1].role, Role::Assistant);
    assert!(a.messages()[1].streaming && a.messages()[1].text.is_empty());
    assert_eq!(a.pending(), 2, "both are in flight at once");
    assert_eq!(a.reply_text(first), Some(""));
}

#[test]
fn the_newest_request_id_is_readable_after_enter() {
    let mut a = panel();
    assert_eq!(a.last_req_id(), None, "nothing has been submitted yet");

    let first = a.submit("typed");
    assert_eq!(a.last_req_id(), Some(first));

    // Enter submits through `input_byte`, which hands back only the prompt, so
    // this is how the caller that forwards that prompt learns the id the reply
    // will come back under.
    for byte in b"again\n" {
        a.input_byte(*byte);
    }
    let second = a.last_req_id().expect("Enter submitted a request");
    assert!(second > first, "ids never repeat");
    assert_eq!(a.messages()[2].role, Role::User);
    assert_eq!(a.messages()[2].text, "again");
    assert_eq!(a.messages()[2].req_id, second);

    // An empty line submits nothing and leaves the newest id alone.
    assert!(a.input_byte(b'\n').is_none());
    assert_eq!(a.last_req_id(), Some(second));
}

#[test]
fn interleaved_streams_land_in_their_own_message() {
    let mut a = panel();
    let x = a.submit("q1");
    let y = a.submit("q2");

    // The two requests' chunks arrive interleaved, as they will when both are
    // in the same continuous batch.
    assert!(a.on_event(chunk(x, 0, "a0")));
    assert!(a.on_event(chunk(y, 0, "b0")));
    assert!(a.on_event(chunk(x, 1, "a1")));
    assert!(a.on_event(chunk(y, 1, "b1")));
    assert!(a.on_event(LlmEvent::Done {
        req_id: x,
        tokens: 2
    }));

    assert_eq!(a.reply_text(x), Some("a0a1"));
    assert_eq!(a.reply_text(y), Some("b0b1"));
    assert_eq!(a.pending(), 1, "only y is still streaming");
    assert_eq!(a.reordered_chunks(), 0, "each stream arrived in order");
    assert_eq!(a.dropped_events(), 0);
    assert!(!reply(&a, x).streaming);
    assert!(reply(&a, y).streaming);
}

#[test]
fn a_token_that_decodes_to_nothing_leaves_no_chunk_gap() {
    // The worker numbers chunks by what it publishes, not by token position:
    // the middle token here is a `<|...|>` control token, which the tokenizer
    // drops, so the decoded prefix does not grow at that step. Numbering by
    // token position used to skip an index, and the panel then rejected every
    // later chunk and lost the tail of the reply while DONE still settled.
    let mut a = panel();
    let r = a.submit("q");
    let tokens: [&[u8]; 4] = [b"hel", b"", b"lo", b"!"];
    let mut text = Vec::new();
    let mut stream = aios_gguf::par::ChunkStream::new();
    for token in tokens {
        text.extend_from_slice(token);
        if let Some((index, new_text)) = stream.next(&text) {
            let new_text = std::str::from_utf8(new_text).expect("utf-8 chunk");
            assert!(
                a.on_event(chunk(r, index, new_text)),
                "chunk {index} must land"
            );
        }
    }
    assert_eq!(stream.published(), 3, "three chunks, not four token slots");
    assert_eq!(a.reordered_chunks(), 0, "no chunk arrived ahead of a gap");
    assert_eq!(a.dropped_events(), 0);
    assert!(a.on_event(LlmEvent::Done { req_id: r, tokens: 4 }));
    assert_eq!(a.reply_text(r), Some("hello!"));
}

#[test]
fn unknown_late_and_out_of_order_events_are_counted_not_applied() {
    let mut a = panel();
    let x = a.submit("q");

    // A chunk that arrives before its predecessor is counted, never appended
    // ahead of the missing one: the transcript is always in chunk order.
    assert!(!a.on_event(chunk(x, 3, "late")));
    assert_eq!(a.reordered_chunks(), 1);
    assert_eq!(a.reply_text(x), Some(""));

    // The missing chunks append in order; the retried late chunk then lands.
    assert!(a.on_event(chunk(x, 0, "first ")));
    assert!(a.on_event(chunk(x, 1, "second ")));
    assert!(a.on_event(chunk(x, 2, "third ")));
    assert!(a.on_event(chunk(x, 3, "late")));
    assert_eq!(a.reply_text(x), Some("first second third late"));

    // Unknown request.
    assert!(!a.on_event(chunk(999, 0, "ghost")));
    assert_eq!(a.dropped_events(), 1);

    // After Done, the request is finished and later events are refused.
    assert!(a.on_event(LlmEvent::Done {
        req_id: x,
        tokens: 4
    }));
    assert!(!a.on_event(chunk(x, 4, "after done")));
    assert!(!a.on_event(LlmEvent::Done {
        req_id: x,
        tokens: 1
    }));
    assert_eq!(a.dropped_events(), 3);
    assert_eq!(
        a.reply_text(x),
        Some("first second third late"),
        "a refused event changes nothing"
    );
}

#[test]
fn error_and_abort_replace_the_pending_reply() {
    let mut a = panel();
    let e = a.submit("q");
    assert!(a.on_event(LlmEvent::Error {
        req_id: e,
        reason: "no model configured"
    }));
    let m = reply(&a, e);
    assert_eq!(m.role, Role::Error);
    assert_eq!(m.text, "no model configured");
    assert!(!m.streaming);
    assert_eq!(a.pending(), 0);

    let b = a.submit("q2");
    assert!(a.on_event(LlmEvent::Aborted { req_id: b }));
    assert_eq!(a.reply_text(b), Some("(aborted)"));
    assert_eq!(reply(&a, b).role, Role::Error);

    // An abort after some tokens keeps them.
    let c = a.submit("q3");
    a.on_event(chunk(c, 0, "partial"));
    a.on_event(LlmEvent::Aborted { req_id: c });
    assert_eq!(a.reply_text(c), Some("partial"));
}

#[test]
fn a_transport_that_never_starts_fails_every_pending_prompt() {
    // The window owns these unaccepted IDs once startup attempts run out.
    // Fail each queued ID through the same per-request operation it uses;
    // accepted IDs remain the transport's responsibility.
    let mut a = panel();
    let x = a.submit("first question");
    let y = a.submit("second question");
    assert!(a.on_event(chunk(y, 0, "partial")));
    assert_eq!(a.pending(), 2);

    let reason = "the assistant transport could not start";
    for id in [x, y] {
        assert!(a.fail_request(id, reason));
    }
    assert_eq!(a.pending(), 0);
    for id in [x, y] {
        let m = reply(&a, id);
        assert_eq!(m.role, Role::Error);
        assert_eq!(m.text, reason);
        assert!(!m.streaming, "a failed reply is no longer in flight");
    }

    // Late events for failed requests are counted, never appended.
    assert!(!a.on_event(LlmEvent::Done { req_id: x, tokens: 1 }));
    assert!(!a.on_event(chunk(y, 1, "tail")));
    assert_eq!(a.reply_text(x), Some(reason));

    // A reply that finished before the give-up is left alone.
    let done = a.submit("answered");
    assert!(a.on_event(LlmEvent::Done {
        req_id: done,
        tokens: 1
    }));
    for id in [x, y, done] {
        assert!(!a.fail_request(id, "late give-up"));
    }
    assert_eq!(reply(&a, done).role, Role::Assistant);
}

#[test]
fn a_prompt_the_window_drops_fails_instead_of_streaming_for_ever() {
    // The window keeps one ring's worth of backlog; a prompt past that is
    // dropped and its transcript entry is failed on the same pass, so the
    // panel can never show an ellipsis nothing will answer.
    let mut a = panel();
    let kept = a.submit("kept");
    let dropped = a.submit("dropped");
    assert_eq!(a.pending(), 2);

    let reason = "not sent: the assistant's prompt backlog was full";
    assert!(a.fail_request(dropped, reason));
    let m = reply(&a, dropped);
    assert_eq!(m.role, Role::Error);
    assert_eq!(m.text, reason);
    assert!(!m.streaming, "the dropped prompt stops waiting");
    assert_eq!(a.pending(), 1, "the kept prompt still waits");
    assert_eq!(a.dropped_events(), 0, "a deliberate drop is not an anomaly");

    // Idempotent, and an unknown id changes nothing.
    assert!(!a.fail_request(dropped, reason));
    assert!(!a.fail_request(9_999, reason));
    assert_eq!(a.reply_text(dropped), Some(reason));

    // A reply that already finished is left alone.
    assert!(a.on_event(LlmEvent::Done { req_id: kept, tokens: 1 }));
    assert!(!a.fail_request(kept, "late"));
    assert_eq!(reply(&a, kept).role, Role::Assistant);
}

// ------------------------------------------------------------------------
// The window backlog, at the boundary this host crate can compile.
//
// `assistant_window.rs` is kernel glue: it reaches `crate::mm::heap`,
// `kprintln` and the kernel window manager, so it cannot be `#[path]`-included
// here the way the pure panel is. The three tests below therefore drive the
// **real panel** through the exact entry points the window uses, over a queue
// modelled on the window's own loop, and
// `the_window_backlog_fails_every_drop_at_both_entry_points` reads the kernel
// source as text and pins it to that same shape — so reverting either
// production call site to a bare removal that forgets the prompt fails a test.
// ------------------------------------------------------------------------

/// The window's queued-prompt cap (`MAX_PENDING`), mirrored for the model.
const WINDOW_MAX_PENDING: usize = 8;
/// The reason a dropped prompt shows, mirrored from the window's constant.
const DROP_REASON: &str = "not sent: the assistant's prompt backlog was full";

/// One window `service` pass over one prompt: the bridge either accepts it —
/// the prompt leaves the queue and can be answered — or refuses it, and a
/// queue already at its cap first drops, and fails, its oldest prompt. Mirrors
/// the submit loop plus the capacity eviction; returns the id the pass failed.
fn queue_prompt(
    a: &mut Assistant,
    queue: &mut Vec<u64>,
    req_id: u64,
    accepted: bool,
) -> Option<u64> {
    let mut failed = None;
    if queue.len() >= WINDOW_MAX_PENDING {
        let dropped = queue.remove(0);
        if a.fail_request(dropped, DROP_REASON) {
            failed = Some(dropped);
        }
    }
    if !accepted {
        queue.push(req_id);
    }
    failed
}

/// The transport's outstanding-request capacity, read from the glue that
/// enforces it, so the model below cannot drift from the number the
/// pre-publication backpressure actually uses.
fn outstanding_capacity() -> usize {
    let glue = include_str!("../../kernel/src/desktop/llm_bridge_glue.rs");
    let anchor = "const OUTSTANDING_CAP: usize = ";
    let at = glue
        .find(anchor)
        .expect("the glue pins its tracker capacity");
    glue[at + anchor.len()..]
        .split(';')
        .next()
        .expect("the constant ends")
        .trim()
        .parse()
        .expect("the capacity is a plain integer")
}

/// The `{ ... }` block that follows `anchor` in `source`, brace-matched, so a
/// caller can require a token to sit *inside* a branch rather than after it.
fn block_after<'a>(source: &'a str, anchor: &str) -> &'a str {
    let at = source
        .find(anchor)
        .unwrap_or_else(|| panic!("{anchor} exists"));
    let open = at + source[at..].find('{').expect("a block follows");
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
    panic!("unterminated block");
}

#[test]
fn the_typed_entry_point_fails_the_prompt_the_full_backlog_drops() {
    // Nine prompts typed while the transport refuses them all: the queue fills
    // to the window's cap and the ninth evicts the oldest, which is failed in
    // the transcript instead of streaming an ellipsis nothing can answer.
    let mut a = panel();
    let mut queue: Vec<u64> = Vec::new();
    let mut dropped_ids = Vec::new();
    for n in 0..(WINDOW_MAX_PENDING + 1) {
        for byte in format!("prompt {n}").bytes() {
            a.input_byte(byte);
        }
        let req_id = a
            .input_byte(b'\n')
            .map(|_| a.last_req_id().expect("the submit allocated an id"))
            .expect("Enter on a non-empty line submits");
        if let Some(dropped) = queue_prompt(&mut a, &mut queue, req_id, false) {
            dropped_ids.push(dropped);
        }
    }
    assert_eq!(queue.len(), WINDOW_MAX_PENDING, "the cap holds");
    assert_eq!(dropped_ids.len(), 1, "one prompt, the oldest, was dropped");

    let dropped = dropped_ids[0];
    assert_eq!(
        dropped,
        queue_nth_user_id(&a, 0),
        "the oldest prompt is the one dropped"
    );
    let m = reply(&a, dropped);
    assert_eq!(m.role, Role::Error);
    assert_eq!(m.text, DROP_REASON);
    assert!(!m.streaming, "the dropped prompt stops waiting");
    for &id in &queue {
        let m = reply(&a, id);
        assert_eq!(m.role, Role::Assistant, "the queued prompts are untouched");
        assert!(m.streaming, "a queued prompt still waits for its answer");
    }
    assert_eq!(a.pending(), WINDOW_MAX_PENDING);

    // The transport comes up: every queued prompt is answered and the only
    // loss is the one prompt that visibly failed.
    for (index, &id) in queue.iter().enumerate() {
        assert!(a.on_event(chunk(id, 0, &format!("answer {index}"))));
        assert!(a.on_event(LlmEvent::Done {
            req_id: id,
            tokens: 1
        }));
    }
    assert_eq!(a.pending(), 0, "no ellipsis is left on screen");
    assert_eq!(a.reply_text(dropped), Some(DROP_REASON));
}

#[test]
fn the_programmatic_entry_point_fails_the_prompt_the_full_backlog_drops() {
    // `say` submits as if typed, so it inherits the same queue and the same
    // fail-on-drop: the ninth unaccepted prompt fails the oldest, and every
    // queued prompt is left answerable.
    let mut a = panel();
    let mut queue: Vec<u64> = Vec::new();
    let mut dropped_ids = Vec::new();
    for n in 0..(WINDOW_MAX_PENDING + 1) {
        let req_id = a.submit(&format!("prompt {n}"));
        if let Some(dropped) = queue_prompt(&mut a, &mut queue, req_id, false) {
            dropped_ids.push(dropped);
        }
    }
    assert_eq!(queue.len(), WINDOW_MAX_PENDING, "the cap holds");
    assert_eq!(dropped_ids.len(), 1, "one prompt, the oldest, was dropped");

    let dropped = dropped_ids[0];
    assert_eq!(
        dropped,
        queue_nth_user_id(&a, 0),
        "the oldest prompt is the one dropped"
    );
    let m = reply(&a, dropped);
    assert_eq!(m.role, Role::Error);
    assert_eq!(m.text, DROP_REASON);
    for &id in &queue {
        let m = reply(&a, id);
        assert_eq!(m.role, Role::Assistant, "the queued prompts are untouched");
        assert!(m.streaming, "a queued prompt still waits for its answer");
    }
    assert_eq!(a.pending(), WINDOW_MAX_PENDING);
    assert_eq!(a.dropped_events(), 0, "a deliberate drop is not an anomaly");
}

#[test]
fn a_full_tracker_holds_prompts_and_the_backlog_still_fails_its_drop() {
    // The glue's own backpressure refuses a submit while its outstanding-id
    // tracker is full (the capacity is read from the glue, not restated), so
    // unsubmitted prompts accumulate in the window queue; the window's cap is
    // then what binds, and the prompt it drops still fails visibly. Once
    // tracker space frees, every queued prompt is answered.
    let tracker_cap = outstanding_capacity();
    let mut a = panel();
    let mut queue: Vec<u64> = Vec::new();
    let mut tracker: Vec<u64> = (1000..1000 + tracker_cap as u64).collect(); // starts full
    let mut dropped_ids = Vec::new();
    for n in 0..(WINDOW_MAX_PENDING + 1) {
        let req_id = a.submit(&format!("prompt {n}"));
        let accepted = tracker.len() < tracker_cap;
        if accepted {
            tracker.push(req_id);
        }
        if let Some(dropped) = queue_prompt(&mut a, &mut queue, req_id, accepted) {
            dropped_ids.push(dropped);
        }
    }
    assert_eq!(tracker.len(), tracker_cap, "the tracker stayed full");
    assert_eq!(dropped_ids.len(), 1, "the window cap dropped one prompt");

    let dropped = dropped_ids[0];
    assert_eq!(reply(&a, dropped).role, Role::Error);
    assert_eq!(a.reply_text(dropped), Some(DROP_REASON));

    // The tracked requests complete, the tracker frees, and a later pass is
    // accepted by the bridge: exactly the queued prompts get answers.
    tracker.clear();
    for id in core::mem::take(&mut queue) {
        assert!(a.on_event(chunk(id, 0, "answer")));
        assert!(a.on_event(LlmEvent::Done {
            req_id: id,
            tokens: 1
        }));
    }
    assert_eq!(a.pending(), 0, "the drop failed, the rest are answered");
}

#[test]
fn the_window_backlog_fails_every_drop_at_both_entry_points() {
    // The model above proves what the queue policy must do; this pins the
    // kernel glue to the same shape, including service's shared host fixture.
    // Reverting either production call site to a bare removal — or
    // wiring the eviction to the wrong id — fails this test.
    let window = include_str!("../../kernel/src/desktop/assistant_window.rs");
    let window_service = include_str!("../../kernel/src/desktop/assistant_window_service.rs");
    assert!(window.contains("include!(\"assistant_window_service.rs\")"));

    // The mirrored constants are the production ones.
    assert_eq!(WINDOW_MAX_PENDING, 8);
    assert!(window.contains(&format!("const MAX_PENDING: usize = {WINDOW_MAX_PENDING}")));
    assert!(window.contains(&format!("const DROP_REASON: &str = \"{DROP_REASON}\"")));

    // The eviction helper drops the oldest and fails that entry's own id.
    let drop = fn_body(window, "drop_oldest");
    assert!(drop.contains("s.pending.remove(0)"));
    assert!(drop.contains("s.panel.fail_request(dropped.req_id, DROP_REASON)"));

    // Both entry points: the cap check routes through the helper *inside its
    // own branch* — a call parked after the branch, or a bare removal, is a
    // queue that forgets a prompt.
    for entry in ["service", "say"] {
        let source = if entry == "service" { window_service } else { window };
        let body = fn_body(source, entry);
        let cap = body
            .find("s.pending.len() >= MAX_PENDING")
            .unwrap_or_else(|| panic!("{entry} checks the backlog cap"));
        let branch = block_after(&body[cap..], "s.pending.len() >= MAX_PENDING");
        assert!(
            branch.contains("drop_oldest(s)"),
            "{entry}: the drop-and-fail runs inside the cap check's own branch"
        );
        assert!(
            !branch.contains("s.pending.remove(0)"),
            "{entry}: a bare eviction inside the branch forgets the prompt"
        );
        assert!(
            !body.contains("s.pending.remove(0)"),
            "{entry}: a bare eviction anywhere in the entry point forgets the prompt"
        );
    }

    // The failure names the entry the removal took: the identifier bound by
    // `remove(0)` is the identifier `fail_request` passes, so a helper that
    // removes one entry and fails an unrelated id is caught.
    let drop = fn_body(window, "drop_oldest");
    let removal = drop
        .find("s.pending.remove(0)")
        .expect("the helper removes the oldest entry");
    let binding_at = drop[..removal]
        .rfind("let ")
        .expect("the removal binds the entry it took");
    assert!(
        binding_at < removal,
        "the binding precedes the removal it feeds"
    );
    let binding = &drop[binding_at + 4..];
    let equals = binding.find(" =").expect("the binding has a name");
    let name = &binding[..equals];
    assert!(
        drop.contains(&format!("fail_request({name}.req_id, DROP_REASON)")),
        "the fail must name the entry the removal took, not an unrelated id"
    );

    // The tracker backpressure this file models is the glue's: the capacity the
    // model reads, and the refuse-before-publish order that enforces it.
    let glue = include_str!("../../kernel/src/desktop/llm_bridge_glue.rs");
    assert_eq!(
        outstanding_capacity(),
        16,
        "the tracker this models is the glue's own capacity"
    );
    let submit = fn_body(glue, "submit");
    let full = submit
        .find("outstanding_len >= OUTSTANDING_CAP")
        .expect("the glue refuses when its tracker is full");
    let publish = submit
        .find("llm_bridge::raw::submit")
        .expect("then it publishes");
    assert!(
        full < publish,
        "a full tracker refuses before publication, not after"
    );

    // The remaining removals are the documented ones, not evictions: a submit
    // the bridge accepted leaves the queue, and the give-up clear empties it.
    let service = fn_body(window_service, "service");
    assert!(service.contains("llm_bridge_glue::submit(&s.pending[i].text, s.pending[i].req_id)"));
    assert!(service.contains("s.pending.remove(i)"));
    assert!(service.contains("s.pending.clear()"));
    let drain = service.find("llm_bridge_glue::service").expect("drains accepted IDs");
    let failure = service.find("llm_bridge_glue::failure_reason").expect("reads the current reason");
    assert!(drain < failure, "buffered replies precede queue failure");
    assert!(service.contains("s.panel.fail_request(pending.req_id, reason)"));
    assert!(!service.contains("fail_streaming"), "the queue must not settle accepted IDs");

    // Panel half: the failure this wiring depends on marks the reply Error,
    // stops the streaming and bounds the text, without touching the anomaly
    // counter a deliberate drop must not move.
    let fail = fn_body(
        include_str!("../../kernel/src/desktop/assistant.rs"),
        "fail_request",
    );
    assert!(fail.contains("Role::Error"));
    assert!(fail.contains("streaming = false"));
    assert!(fail.contains("replace_failure(&mut self.messages[idx].text, reason)"));
    let panel = include_str!("../../kernel/src/desktop/assistant.rs");
    let replace = fn_body(panel, "replace_failure");
    assert!(replace.contains("into.clear()"));
    assert!(replace.contains("into.push_str(bounded_prefix(reason, MAX_MESSAGE_BYTES))"));
    let submit = fn_body(panel, "try_submit_with");
    let reserve = submit.find("reserve.text(&mut reply, MAX_MESSAGE_BYTES)?").unwrap();
    let slots = submit.find("reserve.slots(&mut self.messages, 2)?").unwrap();
    let publish = submit.find("self.push_message(").unwrap();
    assert!(reserve < slots && slots < publish);
    assert!(!fail.contains("dropped_events"));
}

/// The id of the `index`-th prompt still in the transcript's user lines, so a
/// test can say which prompt is "the oldest" without duplicating the queue.
fn queue_nth_user_id(a: &Assistant, index: usize) -> u64 {
    a.messages()
        .iter()
        .filter(|m| m.role == Role::User)
        .nth(index)
        .expect("that prompt was submitted")
        .req_id
}

#[test]
fn the_desktop_launch_refusal_logs_the_real_reason() {
    // The launch audit's G2: the compositor's own refusal reason must reach the
    // boot log, so a frame allocator that cannot serve the back buffer is no
    // longer reported as the screen the firmware chose. `compositor.rs`,
    // `session.rs` and `main.rs` are kernel glue — they reach the frame
    // allocator, the logger and the boot sequence — so this pins the wiring as
    // text, the way the glue guard above does.
    let compositor = include_str!("../../kernel/src/desktop/compositor.rs");
    let init = fn_body(compositor, "init_from_graphics");
    assert!(
        init.contains("map_err"),
        "the compositor's own error must map to a reason"
    );
    // The association, not just the tokens: the arm that catches OutOfMemory
    // is the arm whose message names the back buffer.
    let oom = init
        .find("wm::WmError::OutOfMemory =>")
        .unwrap_or_else(|| panic!("the back-buffer refusal has its own arm"));
    let back = init[oom..]
        .find("back buffer")
        .expect("the OutOfMemory arm names the back buffer");
    let arm_end = init[oom..].find(',').expect("the arm ends at its comma");
    assert!(
        back < arm_end,
        "the back-buffer message is the OutOfMemory arm's own message"
    );

    let session = include_str!("../../kernel/src/desktop/session.rs");
    let boot = fn_body(session, "boot");
    let cap = boot
        .find("init_from_graphics()")
        .expect("the session asks the compositor to start");
    let reason = boot
        .find("Err(reason)")
        .unwrap_or_else(|| panic!("the refusal reason must be carried, not discarded"));
    let logged = reason
        + boot[reason..]
            .find("crate::kprintln!")
            .expect("the refusal is logged");
    assert!(
        cap < reason && reason < logged,
        "the compositor's refusal reason is logged, not swallowed"
    );
    // The log prints the reason it was given: the invocation's own format
    // string interpolates `reason`, so a fixed string beside the carried one
    // is not enough.
    let after = &boot[logged..];
    let quote = after.find('"').expect("the log takes a format string");
    let literal_end = quote
        + 1
        + after[quote + 1..]
            .find('"')
            .expect("the format string ends");
    assert!(
        after[quote..literal_end].contains("{reason}"),
        "the log must interpolate the reason it was given"
    );

    let main_source = include_str!("../../kernel/src/main.rs");
    assert!(
        !main_source.contains("session refused this screen"),
        "the boot must not blame the screen for every refusal"
    );

    // G5: the refusals that used to roll back silently now log their cause
    // first — the screen query, and each of the three windows the session
    // creates — so reverting any of those lines, or resealing an arm as
    // `Err(_)`, fails this guard.
    for (name, anchor, cause) in [
        ("the screen query", "wm::screen() else", "screen query"),
        ("the top bar window", "layout::BAR_TITLE", "top bar window"),
        (
            "the terminal window",
            "layout::TERM_TITLE",
            "terminal window",
        ),
        (
            "the system-info window",
            "layout::INFO_TITLE",
            "system-info window",
        ),
    ] {
        let at = boot
            .find(anchor)
            .unwrap_or_else(|| panic!("{name} is on the boot path"));
        let logged = at
            + boot[at..]
                .find("crate::kprintln!")
                .unwrap_or_else(|| panic!("{name} logs the refusal it found"));
        let rolled = at
            + boot[at..]
                .find("rollback(s, &guard)")
                .unwrap_or_else(|| panic!("{name} rolls back on refusal"));
        assert!(
            logged < rolled,
            "{name}: the cause is logged before the rollback"
        );
        assert!(
            literal_after(boot, logged).contains(cause),
            "{name}: the log names the cause"
        );
    }
    // The refused windows carry the window manager's own error, so the cause
    // is the machine's answer rather than a generic sentence.
    for anchor in [
        "layout::BAR_TITLE",
        "layout::TERM_TITLE",
        "layout::INFO_TITLE",
    ] {
        let at = boot.find(anchor).expect("a window the session creates");
        let logged = at
            + boot[at..]
                .find("crate::kprintln!")
                .expect("the refusal is logged");
        assert!(
            literal_after(boot, logged).contains("{e:?}"),
            "a refused window logs the window manager's own error"
        );
    }

    // The summary comment is honest about what the paths above it log: with
    // G5 every refusal that has a cause names it, and the silent-rollback
    // caveat is gone.
    let boot_call = main_source
        .find("!desktop::session::boot()")
        .expect("the boot asks the session to start");
    let desktop_line = main_source
        .find("no desktop session this boot")
        .expect("the neutral summary is in place");
    let comment = &main_source[boot_call..desktop_line];
    assert!(
        comment.contains("logs its own cause"),
        "the comment must say every refusal path logs its cause"
    );
    assert!(
        !comment.contains("rolls back without its own line"),
        "the silent-rollback caveat is obsolete: every refusal now logs"
    );
}

/// The first string literal at or after `at` in `source`, quotes included, so a
/// guard can read what a log invocation actually prints.
fn literal_after<'a>(source: &'a str, at: usize) -> &'a str {
    let rest = &source[at..];
    let open = rest.find('"').expect("a string follows");
    let close = open + 1 + rest[open + 1..].find('"').expect("the string ends");
    &rest[open..=close]
}

/// The body of `fn <name>` in `source`, brace-matched from its signature.
fn fn_body<'a>(source: &'a str, name: &str) -> &'a str {
    let signature = format!("fn {name}");
    let start = source
        .find(&signature)
        .unwrap_or_else(|| panic!("{name} exists"));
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
    panic!("unterminated function");
}

#[test]
fn input_line_edits_and_submits() {
    let mut a = panel();
    for b in b"hi" {
        assert!(a.input_byte(*b).is_none());
    }
    a.input_byte(0x08);
    a.input_byte(b'!');
    assert_eq!(a.input(), "h!");
    assert_eq!(a.input_byte(b'\n'), Some(String::from("h!")));
    assert_eq!(a.input(), "", "the line is cleared on submit");
    assert_eq!(
        a.messages().len(),
        2,
        "and the message is already in the transcript"
    );
    assert_eq!(a.messages()[0].text, "h!");
    assert_eq!(a.pending(), 1);

    assert_eq!(a.input_byte(b'\n'), None, "an empty line does not submit");
    assert_eq!(a.input_byte(0x00), None, "non-printable input is ignored");
    assert_eq!(a.input(), "");
    a.input_byte(b'\t');
    assert_eq!(a.input(), " ", "tab is a space");

    for _ in 0..(MAX_INPUT_BYTES + 20) {
        a.input_byte(b'x');
    }
    assert_eq!(a.input().len(), MAX_INPUT_BYTES, "the input line is capped");
}

#[test]
fn render_reports_only_the_rows_it_changed() {
    let mut a = panel();
    let mut b = buffer();

    let first = render(&mut a, &mut b);
    assert!(first.full, "the first render paints everything");
    assert!(
        render(&mut a, &mut b).is_empty(),
        "nothing changed, nothing drawn"
    );

    let r = a.submit("q");
    let after_submit = render(&mut a, &mut b);
    assert!(!after_submit.full && after_submit.count >= 1);
    assert!(after_submit.count <= MAX_DAMAGE_ROWS);
    assert!(
        after_submit.rows().windows(2).all(|w| w[0] < w[1]),
        "rows are ascending"
    );

    a.on_event(chunk(r, 0, "hello"));
    let after_token = render(&mut a, &mut b);
    assert!(
        after_token.count <= 3,
        "one token costs a couple of rows, not the panel (got {})",
        after_token.count
    );
    assert!(
        render(&mut a, &mut b).is_empty(),
        "the same state draws nothing"
    );

    // A surface too small for the grid draws nothing rather than clipping badly.
    let mut small = vec![0u32; 10 * 10];
    let mut s = Surface::new(&mut small, 10, 10, 10, PixelFormat::GOP_BGR).unwrap();
    assert!(a.render(&mut s, CW, CH).is_empty());
}

#[test]
fn transcript_scrolls_and_clamps() {
    let mut a = Assistant::new(COLS, 6);
    let mut b = buffer();
    for _ in 0..10 {
        let r = a.submit("q");
        a.on_event(chunk(r, 0, "a reply line"));
        a.on_event(LlmEvent::Done {
            req_id: r,
            tokens: 1,
        });
    }
    render(&mut a, &mut b);
    assert_eq!(a.scroll(), 0, "the view follows the newest text");

    a.scroll_by(3);
    assert_eq!(a.scroll(), 3);
    let scrolled = render(&mut a, &mut b);
    assert!(!scrolled.is_empty(), "scrolling repaints the window");

    a.scroll_by(-100);
    assert_eq!(a.scroll(), 0, "clamped at the bottom");
    a.scroll_by(1000);
    assert!(a.scroll() > 0, "clamped to the history, not past it");
}

#[test]
fn message_text_is_bounded_and_the_transcript_is_capped() {
    let mut a = panel();
    let long = "p".repeat(MAX_INPUT_BYTES + 50);
    let r = a.submit(&long);
    assert_eq!(a.messages()[0].text.len(), MAX_INPUT_BYTES);
    assert!(a.messages()[0].truncated);

    let big = "z".repeat(MAX_MESSAGE_BYTES + 100);
    a.on_event(chunk(r, 0, &big));
    let m = reply(&a, r);
    assert!(
        m.text.len() <= MAX_MESSAGE_BYTES,
        "reply kept {} bytes",
        m.text.len()
    );
    assert!(m.truncated, "and says so");

    // The transcript is bounded by TEXT, not by a message count: the oldest
    // messages go once the text they hold exceeds the budget, and short
    // exchanges therefore keep far more than 32 messages.
    for _ in 0..400 {
        a.submit(&"q".repeat(MAX_INPUT_BYTES));
    }
    assert!(
        a.text_bytes() <= MAX_TRANSCRIPT_BYTES,
        "transcript holds {} bytes",
        a.text_bytes()
    );
    assert!(
        a.messages().len() > 64,
        "short exchanges keep more than a 32-message cap allowed ({} kept)",
        a.messages().len()
    );
    assert_eq!(
        a.messages().last().map(|m| m.role),
        Some(Role::Assistant),
        "the newest reply is never evicted"
    );
}

#[test]
fn wrapping_breaks_at_spaces_and_only_splits_a_word_that_cannot_fit() {
    // "the model could not answer this request" at 12 columns must never show
    // "r / equest".
    let lines = assistant::wrap_text("the model could not answer this request", 12);
    assert!(lines.iter().all(|l| l.chars().count() <= 12));
    for line in &lines {
        for word in line.split(' ') {
            assert!(word.len() <= 12, "a word was split across lines: {line:?}");
        }
    }
    assert_eq!(
        lines.concat().replace(' ', ""),
        "themodelcouldnotanswerthisrequest"
    );

    // A word longer than the column is split rather than overflowing.
    let long = assistant::wrap_text("abcdefghijklmnop", 5);
    assert!(long.iter().all(|l| l.chars().count() <= 5));
    assert_eq!(long.concat(), "abcdefghijklmnop");

    // A newline still starts a new line, and a zero width is refused.
    assert_eq!(assistant::wrap_text("a\nb", 8), vec!["a", "b"]);
    assert!(assistant::wrap_text("anything", 0).is_empty());
}

#[test]
fn resize_forces_a_full_redraw_and_a_same_size_resize_is_a_no_op() {
    let mut a = panel();
    let mut b = buffer();
    a.submit("q");
    render(&mut a, &mut b);

    a.resize(COLS, ROWS);
    assert!(
        render(&mut a, &mut b).is_empty(),
        "the same size changes nothing"
    );

    a.resize(20, 5);
    assert_eq!(a.size(), (20, 5));
    let mut small = vec![0u32; 20 * CW * 5 * CH];
    let mut s = Surface::new(&mut small, 20 * CW, 5 * CH, 20 * CW, PixelFormat::GOP_BGR).unwrap();
    let d = a.render(&mut s, CW, CH);
    assert!(d.full, "a resize repaints everything");
}

#[test]
fn the_scroll_thumb_shows_the_position_and_never_leaves_the_track() {
    use assistant::scroll_thumb;

    // Nothing hidden: the thumb is the whole track, wherever the view is.
    assert_eq!(scroll_thumb(20, 12, 0), (0, 20));
    assert_eq!(scroll_thumb(20, 20, 0), (0, 20));

    // One screen of text hidden: the thumb is half the track, at the bottom
    // when following the newest text and at the top when scrolled all the way
    // back.
    let (top_newest, height) = scroll_thumb(20, 40, 0);
    let (top_oldest, _) = scroll_thumb(20, 40, 20);
    assert_eq!(height, 10);
    assert_eq!(
        top_newest, 10,
        "the newest text puts the thumb at the bottom"
    );
    assert_eq!(top_oldest, 0, "scrolled fully back puts it at the top");

    // Half way back sits between the two, and a scroll past the end clamps.
    let (top_mid, _) = scroll_thumb(20, 40, 10);
    assert!(top_mid > top_oldest && top_mid < top_newest);
    assert_eq!(scroll_thumb(20, 40, 999), (top_oldest, height));

    // A very long transcript still gets a thumb of at least one row, inside
    // the track.
    let (top, h) = scroll_thumb(8, 1000, 0);
    assert!(h >= 1 && h <= 8);
    assert!(top + h <= 8);

    // A degenerate panel draws no thumb rather than dividing by zero.
    assert_eq!(scroll_thumb(0, 10, 0), (0, 0));
}

#[test]
fn startup_grant_buffers_refuse_each_reservation() {
    for refused in 1..=3 {
        let mut calls = 0;
        let result = spawn_grant_buffers::reserve_grant_buffers(3, |v, count| {
            calls += 1;
            assert_eq!(count, 3);
            assert!(v.is_empty());
            if calls == refused { Err(()) } else { v.try_reserve_exact(count).map_err(|_| ()) }
        });
        assert!(matches!(result, Err("startup grant bookkeeping allocation failed")));
        assert_eq!(calls, refused);
    }
}

#[test]
fn startup_grant_buffers_hold_each_grant_without_growth() {
    let (mut handles, mut ports, mut files) =
        spawn_grant_buffers::reserve_grant_buffers(3, |v, n| v.try_reserve_exact(n).map_err(|_| ()))
            .expect("reserve all grant ledgers");
    let capacities = (handles.capacity(), ports.capacity(), files.capacity());
    for id in 1..=3 {
        handles.push(id);
        ports.push(id);
        files.push(id);
    }
    assert_eq!((handles.capacity(), ports.capacity(), files.capacity()), capacities);
    assert_eq!(handles, [1, 2, 3]);
    assert_eq!(ports, [1, 2, 3]);
    assert_eq!(files, [1, 2, 3]);
}

#[test]
fn reserved_input_keeps_capacity_across_printable_tab_and_enter() {
    let mut a = Assistant::try_new(COLS, ROWS).expect("reserved panel");
    let original = a.storage_capacities();
    assert!(original[0] >= MAX_INPUT_BYTES);
    let pointer = a.input().as_ptr();
    for i in 0..MAX_INPUT_BYTES + 20 {
        assert!(a.input_byte(if i % 3 == 0 { b'\t' } else { b'x' }).is_none());
        assert_eq!(a.storage_capacities(), original, "editing grows no storage");
        assert_eq!(a.input().as_ptr(), pointer, "the reserved input buffer stays put");
    }
    assert_eq!(a.input().len(), MAX_INPUT_BYTES);
    let prompt = a.input_byte(b'\n').expect("submitted line");
    assert_eq!(prompt.len(), MAX_INPUT_BYTES);
    assert_eq!(prompt.capacity(), original[0]);
    assert_eq!(a.last_req_id(), Some(1));
    assert!(a.input().is_empty());
    let next = a.storage_capacities();
    assert_eq!(next[0], original[0], "Enter leaves a fully reserved next line");
    let pointer = a.input().as_ptr();
    for _ in 0..MAX_INPUT_BYTES {
        a.input_byte(b'y');
        assert_eq!(a.storage_capacities(), next);
        assert_eq!(a.input().as_ptr(), pointer);
    }
    a.input_byte(0x08);
    a.input_byte(b'\t');
    assert_eq!(a.storage_capacities(), next);
    assert_eq!(a.input().len(), MAX_INPUT_BYTES);
    assert_eq!(a.input_byte(b'\r').unwrap().capacity(), original[0]);
    assert_eq!(a.last_req_id(), Some(2));
}

#[test]
fn error_local_failure_and_abort_reuse_reserved_reply_storage() {
    let mut a = panel();
    let remote = a.submit("remote");
    let local = a.submit("queued");
    let aborted = a.submit("abort");
    let live = a.submit("independent");
    assert!(a.on_event(chunk(remote, 0, "partial reply")));
    assert!(a.on_event(chunk(live, 0, "still streaming")));
    let reason = "é".repeat(MAX_MESSAGE_BYTES / 2) + "tail";
    let split_reason = "x".repeat(MAX_MESSAGE_BYTES - 1) + "é";
    let capacities = a.storage_capacities();
    let reply_storage: Vec<_> = a.messages().iter()
        .filter(|m| m.role != Role::User)
        .map(|m| (m.req_id, m.text.capacity(), m.text.as_ptr()))
        .collect();
    assert!(reply_storage.iter().all(|(_, capacity, _)| *capacity >= MAX_MESSAGE_BYTES));

    assert!(a.on_event(LlmEvent::Error { req_id: remote, reason: &reason }));
    assert!(a.fail_request(local, &split_reason));
    assert!(a.on_event(LlmEvent::Aborted { req_id: aborted }));
    assert_eq!(a.storage_capacities(), capacities);
    for (id, capacity, pointer) in reply_storage {
        assert_eq!(reply(&a, id).text.capacity(), capacity);
        assert_eq!(reply(&a, id).text.as_ptr(), pointer, "settlement never replaces the buffer");
    }
    assert_eq!(a.reply_text(remote), Some(&reason[..MAX_MESSAGE_BYTES]));
    assert_eq!(a.reply_text(local), Some(&split_reason[..MAX_MESSAGE_BYTES - 1]));
    assert_eq!(a.reply_text(aborted), Some("(aborted)"));
    assert_eq!(a.reply_text(live), Some("still streaming"));
    assert!(reply(&a, live).streaming);
    assert_eq!(a.pending(), 1);
    let dropped = a.dropped_events();
    assert!(!a.on_event(LlmEvent::Done { req_id: remote, tokens: 1 }));
    assert!(!a.fail_request(local, "late failure"));
    assert_eq!(a.dropped_events(), dropped + 1);
    assert_eq!(a.storage_capacities(), capacities);
}

#[test]
fn failure_render_and_scroll_keep_model_and_reply_capacities() {
    for format in [PixelFormat::GOP_RGB, PixelFormat::GOP_BGR] {
        let mut a = panel();
        let first = a.submit("request one");
        let second = a.submit("a\n\nb");
        let third = a.submit("pending reply");
        let reason = "failed: é repeated words and averylongwordwithoutspaces\n".repeat(25);
        assert!(a.on_event(LlmEvent::Error { req_id: first, reason: &reason }));
        assert!(a.fail_request(second, "transport clock is unavailable"));
        assert!(reply(&a, third).streaming);
        let mut pixels = buffer();
        let mut target = Surface::new(&mut pixels, COLS * CW, ROWS * CH, COLS * CW, format).unwrap();
        let capacities = a.storage_capacities();
        let messages: Vec<_> = a.messages().iter()
            .map(|m| (m.req_id, m.role, m.text.capacity(), m.text.as_ptr()))
            .collect();
        assert!(a.render(&mut target, CW, CH).full);
        let newest_pixels = target.words().to_vec();
        for delta in [0, 2, 1000, -1, -1000] {
            a.scroll_by(delta);
            a.render(&mut target, CW, CH);
            assert!(a.render(&mut target, CW, CH).is_empty(), "unchanged rows stay clean");
            assert_eq!(a.storage_capacities(), capacities);
            for (m, &(id, role, capacity, pointer)) in a.messages().iter().zip(&messages) {
                assert_eq!((m.req_id, m.role), (id, role));
                assert_eq!(m.text.capacity(), capacity);
                assert_eq!(m.text.as_ptr(), pointer);
            }
            assert_eq!(a.pending(), 1, "painting does not settle another request");
            if a.scroll() == 0 {
                assert_eq!(target.words(), newest_pixels.as_slice(), "return to the same newest frame");
            } else {
                assert_ne!(target.words(), newest_pixels.as_slice(), "history is visibly different");
            }
            if delta == 1000 {
                // At the oldest row the user and error markers must actually
                // reach pixels, rather than merely leave capacities untouched.
                for (row, marker) in [(0, "you> "), (1, "err> ")] {
                    let mut pixels = [0; 5 * CW * CH];
                    let mut expected = Surface::new(&mut pixels, 5 * CW, CH, 5 * CW, format).unwrap();
                    for (col, ch) in marker.chars().enumerate() {
                        aios_text_render::draw_cell(&mut expected, col * CW, 0, CW, CH,
                            &aios_text_render::Cell { ch, fg: 7, bg: 0, bold: false });
                    }
                    for y in 0..CH {
                        assert_eq!(&target.row(row * CH + y).unwrap()[..5 * CW], expected.row(y).unwrap());
                    }
                }
            }
        }
        assert_eq!(a.scroll(), 0);
    }
}

#[test]
fn borrowed_wrapper_preserves_spaces_newlines_and_unicode_rows() {
    let cases: &[(&str, usize, &[&str])] = &[
        ("", 8, &[""]),
        ("\n", 8, &[""]),
        ("\n\n", 8, &["", ""]),
        ("a\n", 8, &["a"]),
        ("a\n\nb", 8, &["a", "", "b"]),
        ("ab cd", 4, &["ab ", "cd"]),
        ("ab  cd", 4, &["ab  ", "cd"]),
        ("abc d", 3, &["abc", "d"]),
        ("abc  d", 3, &["abc", " d"]),
        ("éééx βγ", 2, &["éé", "éx", "βγ"]),
        ("a\tb c\rd", 4, &["a\tb ", "c\rd"]),
        ("a b", 1, &["a", "b"]),
        ("anything", 0, &[]),
    ];
    for &(text, width, expected) in cases {
        let mut rows = [None; 16];
        let mut len = 0;
        assistant::visit_wrapped_lines(text, width, |row| {
            assert!(len < rows.len());
            if !row.is_empty() {
                assert!(row.as_ptr() >= text.as_ptr());
                assert!((row.as_ptr() as usize) + row.len() <= (text.as_ptr() as usize) + text.len());
            }
            rows[len] = Some(row);
            len += 1;
        });
        assert_eq!(len, expected.len(), "{text:?} width={width}");
        for (actual, expected) in rows[..len].iter().zip(expected) {
            assert_eq!(actual.unwrap(), *expected, "{text:?} width={width}");
        }
        assert!(assistant::wrap_text(text, width).iter().map(String::as_str)
            .eq(expected.iter().copied()), "the public owned wrapper preserves its result");
    }
}

#[test]
fn startup_argument_buffers_refuse_every_reservation() {
    use std::cell::Cell;

    let args = ["one", "$0", "$1", "€"];
    for refused in 1..=2 + args.len() {
        let calls = Cell::new(0usize);
        let next = || {
            calls.set(calls.get() + 1);
            if calls.get() == refused { Err(()) } else { Ok(()) }
        };
        let result = spawn_argument_buffers::reserve(
            &args,
            2,
            |v, count| {
                assert!(v.is_empty());
                assert_eq!(count, args.len());
                next()?;
                v.try_reserve_exact(count).map_err(|_| ())
            },
            |v, count| {
                assert!(v.is_empty());
                assert_eq!(count, args.len());
                next()?;
                v.try_reserve_exact(count).map_err(|_| ())
            },
            |s, bytes| {
                assert!(s.is_empty());
                let text_index = calls.get() - 2;
                assert_eq!(bytes, [3, 20, 20, 3][text_index]);
                next()?;
                s.try_reserve_exact(bytes).map_err(|_| ())
            },
        );
        assert!(matches!(result, Err("startup argument allocation failed")));
        assert_eq!(calls.get(), refused, "stop at the first refused reserve");
    }
}

#[test]
fn startup_arguments_preserve_substitution_without_buffer_growth() {
    let args = [
        "", "plain", "héllo", "a literal argument longer than twenty bytes",
        "$0", "$1", "$01", "$+0", "$000000000000000000000000000000001",
        "$99", "$bad", "$$0", "$", "$-1", "$184467440737095516160",
    ];
    let (mut owned, mut refs) = spawn_argument_buffers::reserve(
        &args,
        2,
        |v, n| v.try_reserve_exact(n).map_err(|_| ()),
        |v, n| v.try_reserve_exact(n).map_err(|_| ()),
        |s, n| s.try_reserve_exact(n).map_err(|_| ()),
    ).expect("argument buffers");
    let owned_capacity = owned.capacity();
    let refs_capacity = refs.capacity();
    let text_capacities: Vec<_> = owned.iter().map(String::capacity).collect();
    spawn_argument_buffers::fill(&args, &[0, u64::MAX], &mut owned, &mut refs);
    assert_eq!(refs, [
        "", "plain", "héllo", "a literal argument longer than twenty bytes",
        "0", "18446744073709551615", "18446744073709551615", "0",
        "18446744073709551615", "$99", "$bad", "$$0", "$", "$-1",
        "$184467440737095516160",
    ]);
    assert_eq!(refs.capacity(), refs_capacity);
    drop(refs);
    assert_eq!(owned.capacity(), owned_capacity);
    assert_eq!(owned.iter().map(String::capacity).collect::<Vec<_>>(), text_capacities);
}

#[test]
fn startup_arguments_with_no_grants_keep_placeholders_literal() {
    for args in [&[][..], &["$0", "$1", "literal"][..]] {
        let (mut owned, mut refs) = spawn_argument_buffers::reserve(
            args,
            0,
            |v, n| v.try_reserve_exact(n).map_err(|_| ()),
            |v, n| v.try_reserve_exact(n).map_err(|_| ()),
            |s, n| s.try_reserve_exact(n).map_err(|_| ()),
        ).expect("empty or literal argument buffers");
        spawn_argument_buffers::fill(args, &[], &mut owned, &mut refs);
        assert_eq!(refs.as_slice(), args);
    }
}

/// Each successful stage uses the real fallible reservation. A refusal is
/// injected at the operation boundary, never by replacing panel behavior.
struct RefuseReservation {
    calls: usize,
    fail: usize,
}

impl RefuseReservation {
    fn at(fail: usize) -> Self { Self { calls: 0, fail } }
    fn step(&mut self) -> Result<(), ()> {
        self.calls += 1;
        if self.calls == self.fail { Err(()) } else { Ok(()) }
    }
}

impl assistant::admission::Reserve for RefuseReservation {
    fn text(&mut self, into: &mut String, additional: usize) -> Result<(), ()> {
        self.step()?;
        into.try_reserve_exact(additional).map_err(|_| ())
    }
    fn slots<T>(&mut self, into: &mut Vec<T>, additional: usize) -> Result<(), ()> {
        self.step()?;
        into.try_reserve_exact(additional).map_err(|_| ())
    }
}

fn assert_panel_refusal_pixels(a: &mut Assistant, reason: &str) -> RenderDamage {
    let (cols, rows) = a.size();
    let mut pixels = vec![0; cols * CW * rows * CH];
    let mut target = Surface::new(&mut pixels, cols * CW, rows * CH, cols * CW,
                                  PixelFormat::GOP_BGR).unwrap();
    let damage = a.render(&mut target, CW, CH);
    let mut expected_pixels = vec![0; cols * CW * CH];
    let mut expected = Surface::new(&mut expected_pixels, cols * CW, CH, cols * CW,
                                    PixelFormat::GOP_BGR).unwrap();
    for col in 0..cols {
        let ch = reason.chars().nth(col);
        aios_text_render::draw_cell(&mut expected, col * CW, 0, CW, CH,
            &aios_text_render::Cell { ch: ch.unwrap_or('-'), fg: if ch.is_some() { 9 } else { 8 },
                                     bg: 0, bold: false });
    }
    for y in 0..CH {
        assert_eq!(target.row((rows - 2) * CH + y), expected.row(y),
                   "the named refusal reaches the panel pixels");
    }
    damage
}

#[test]
fn submission_refuses_each_allocation_without_publishing_or_consuming_ids() {
    for failed in 1..=3 {
        let mut a = panel();
        let first = a.submit("kept");
        assert!(a.on_event(chunk(first, 0, "partial")));
        let messages = a.messages().to_vec();
        let capacities = a.storage_capacities();
        let mut reserve = RefuseReservation::at(failed);
        assert_eq!(a.try_submit_with("not admitted", &mut reserve), Err(assistant::SUBMIT_REFUSED));
        assert_eq!(reserve.calls, failed, "stop at the first refused allocation");
        assert_eq!(a.messages(), messages.as_slice());
        assert_eq!(a.last_req_id(), Some(first));
        assert_eq!(a.pending(), 1);
        assert_eq!(a.storage_capacities(), capacities);
        assert_eq!(a.refusal_reason(), Some(assistant::SUBMIT_REFUSED));
        assert_panel_refusal_pixels(&mut a, assistant::SUBMIT_REFUSED);
        assert_eq!(a.storage_capacities(), capacities);
        assert_eq!(a.try_submit("retry"), Ok(first + 1));
        assert_eq!(a.refusal_reason(), None);
        assert_eq!(a.pending(), 2);
    }
}

#[test]
fn typed_submission_refusals_keep_the_input_buffer_and_allow_retry() {
    for failed in 1..=4 {
        let mut a = panel();
        for &byte in b"keep this line" { a.input_byte(byte); }
        let pointer = a.input().as_ptr();
        let capacities = a.storage_capacities();
        let mut reserve = RefuseReservation::at(failed);
        assert!(a.input_byte_with(b'\n', &mut reserve).is_none());
        assert_eq!(reserve.calls, failed);
        assert_eq!(a.input(), "keep this line");
        assert_eq!(a.input().as_ptr(), pointer);
        assert_eq!(a.storage_capacities(), capacities);
        assert!(a.messages().is_empty());
        assert_eq!(a.last_req_id(), None);
        assert_eq!(a.pending(), 0);
        assert_panel_refusal_pixels(&mut a, assistant::SUBMIT_REFUSED);
        assert_eq!(a.input_byte(b'\n').as_deref(), Some("keep this line"));
        assert_eq!(a.last_req_id(), Some(1));
        assert_eq!(a.messages().len(), 2);
        assert_eq!(a.pending(), 1);
        assert!(a.input().is_empty());
        assert!(a.storage_capacities()[0] >= MAX_INPUT_BYTES);
    }
}

#[test]
fn successful_submission_reserves_both_slots_and_keeps_utf8_and_event_rules() {
    let mut a = panel();
    let prompt = "x".repeat(MAX_INPUT_BYTES - 1) + "é";
    let mut reserve = RefuseReservation::at(0);
    let id = a.try_submit_with(&prompt, &mut reserve).unwrap();
    assert_eq!(reserve.calls, 3);
    assert_eq!(id, 1);
    assert_eq!(a.messages()[0].text, &prompt[..MAX_INPUT_BYTES - 1]);
    assert!(a.messages()[0].truncated);
    assert_eq!(a.messages()[1].req_id, id);
    assert!(a.messages()[1].streaming);
    let capacities = a.storage_capacities();
    assert!(capacities[3] >= 2);
    let reply_capacity = reply(&a, id).text.capacity();
    let reply_pointer = reply(&a, id).text.as_ptr();
    assert!(reply_capacity >= MAX_MESSAGE_BYTES);
    assert!(a.on_event(chunk(id, 0, "stream")));
    assert!(a.fail_request(id, "helper unavailable"));
    assert_eq!(a.storage_capacities(), capacities);
    assert_eq!(reply(&a, id).text.capacity(), reply_capacity);
    assert_eq!(reply(&a, id).text.as_ptr(), reply_pointer);
    assert_eq!(a.reply_text(id), Some("helper unavailable"));
    assert_eq!(a.try_submit("next"), Ok(2));
}

#[test]
fn resize_refusals_keep_both_grids_and_messages_then_retry_atomically() {
    for failed in 1..=2 {
        let mut a = panel();
        let id = a.submit("kept");
        a.input_byte(b'x');
        let mut pixels = buffer();
        assert!(render(&mut a, &mut pixels).full);
        let messages = a.messages().to_vec();
        let capacities = a.storage_capacities();
        let mut reserve = RefuseReservation::at(failed);
        assert_eq!(a.try_resize_with(COLS + 3, ROWS + 2, &mut reserve), Err(assistant::RESIZE_REFUSED));
        assert_eq!(reserve.calls, failed);
        assert_eq!(a.size(), (COLS, ROWS));
        assert_eq!(a.storage_capacities(), capacities);
        assert_eq!(a.messages(), messages.as_slice());
        assert_eq!(a.input(), "x");
        assert_eq!(a.last_req_id(), Some(id));
        let damage = assert_panel_refusal_pixels(&mut a, assistant::RESIZE_REFUSED);
        assert!(!damage.full, "a refused resize retains the old rendered grids");
        assert_eq!(damage.rows(), &[(ROWS - 2) as u16]);
        assert_eq!(a.storage_capacities(), capacities);
        assert_eq!(a.try_resize(usize::MAX, 2), Err(assistant::RESIZE_REFUSED));
        assert_eq!(a.size(), (COLS, ROWS));
        assert_eq!(a.storage_capacities(), capacities);
        assert_eq!(a.try_resize(COLS + 3, ROWS + 2), Ok(()));
        assert_eq!(a.size(), (COLS + 3, ROWS + 2));
        assert_eq!(a.messages(), messages.as_slice());
        assert_eq!(a.input(), "x");
        let cells = (COLS + 3) * (ROWS + 2);
        let next = a.storage_capacities();
        assert!(next[1] >= cells && next[2] >= cells);
        let mut pixels = vec![0; (COLS + 3) * CW * (ROWS + 2) * CH];
        let mut surface = Surface::new(&mut pixels, (COLS + 3) * CW, (ROWS + 2) * CH,
                                      (COLS + 3) * CW, PixelFormat::GOP_BGR).unwrap();
        assert!(a.render(&mut surface, CW, CH).full);
        assert!(a.render(&mut surface, CW, CH).is_empty());
        assert_eq!(a.storage_capacities(), next);
    }
}

#[test]
fn queued_prompt_preparation_refuses_before_copy_or_backlog_eviction() {
    for failed in 1..=2 {
        let mut queue = vec![7u64, 8];
        let capacity = queue.capacity();
        let mut reserve = RefuseReservation::at(failed);
        assert!(assistant::admission::queued_text(&mut queue, 8, "wire prompt", &mut reserve).is_err());
        assert_eq!(reserve.calls, failed);
        assert_eq!(queue, [7, 8], "preparation never evicts an existing id");
        if failed == 1 { assert_eq!(queue.capacity(), capacity); }
    }
    let mut queue: Vec<u64> = (1..=8).collect();
    let mut reserve = RefuseReservation::at(1);
    assert_eq!(assistant::admission::queue_slot(&mut queue, 8, &mut reserve), Ok(()));
    assert_eq!(reserve.calls, 0, "a full backlog will reuse its oldest slot after admission");
    assert_eq!(queue, [1, 2, 3, 4, 5, 6, 7, 8]);
}

#[test]
fn queued_prompt_preparation_preserves_full_wire_text_and_reserved_slot() {
    let prompt = "é wire prompt ".repeat(40);
    let mut queue: Vec<String> = Vec::new();
    let mut reserve = RefuseReservation::at(0);
    let owned = assistant::admission::queued_text(&mut queue, 8, &prompt, &mut reserve).unwrap();
    assert_eq!(reserve.calls, 2);
    assert_eq!(owned, prompt, "the full programmatic prompt retains its wire bytes");
    let capacity = queue.capacity();
    let pointer = owned.as_ptr();
    let text_capacity = owned.capacity();
    queue.push(owned);
    assert_eq!(queue.capacity(), capacity, "publication uses the reserved slot");
    assert_eq!(queue[0].as_ptr(), pointer);
    assert_eq!(queue[0].capacity(), text_capacity);
    assert_eq!(queue[0], prompt);
}

fn assert_input_row_pixels(
    pixels: &[u32],
    cols: usize,
    rows: usize,
    prefix: &str,
    shown: &str,
    cursor_col: usize,
) {
    let stride = cols * CW;
    let y0 = (rows - 1) * CH;
    let mut expected_pixels = vec![0u32; stride * CH];
    let mut expected = Surface::new(&mut expected_pixels, stride, CH, stride, PixelFormat::GOP_BGR)
        .unwrap();
    let mut cells = vec![aios_text_render::Cell::default(); cols];
    for (col, ch) in prefix.chars().chain(shown.chars()).enumerate() {
        if col >= cols {
            break;
        }
        cells[col] = aios_text_render::Cell {
            ch,
            fg: 15,
            bg: 0,
            bold: false,
        };
    }
    cells[cursor_col] = aios_text_render::Cell {
        ch: '_',
        fg: 11,
        bg: 0,
        bold: true,
    };
    for (col, cell) in cells.iter().enumerate() {
        aios_text_render::draw_cell(&mut expected, col * CW, 0, CW, CH, cell);
    }
    for y in 0..CH {
        assert_eq!(
            &pixels[(y0 + y) * stride..(y0 + y + 1) * stride],
            expected.row(y).expect("expected row"),
            "input row pixels must echo prefix={prefix:?} shown={shown:?} cursor={cursor_col}"
        );
    }
}

#[test]
fn long_input_line_scrolls_horizontally_and_keeps_echoing_to_max_input_bytes() {
    const NARROW_COLS: usize = 17;
    const NARROW_ROWS: usize = 8;
    let input_row = (NARROW_ROWS - 1) as u16;
    let mut a = Assistant::try_new(NARROW_COLS, NARROW_ROWS).expect("narrow panel");
    let mut pixels = vec![0u32; NARROW_COLS * CW * NARROW_ROWS * CH];
    let render_narrow = |panel: &mut Assistant, buf: &mut [u32]| -> RenderDamage {
        let mut s = Surface::new(
            buf,
            NARROW_COLS * CW,
            NARROW_ROWS * CH,
            NARROW_COLS * CW,
            PixelFormat::GOP_BGR,
        )
        .unwrap();
        panel.render(&mut s, CW, CH)
    };

    assert!(render_narrow(&mut a, &mut pixels).full);
    let capacities = a.storage_capacities();

    // 14 chars fit cleanly on a 17-column panel (`cols - 3 == 14`).
    for &b in b"abcdefghijklmn" {
        assert!(a.input_byte(b).is_none());
    }
    let dmg14 = render_narrow(&mut a, &mut pixels);
    assert_eq!(dmg14.rows(), &[input_row]);
    assert_input_row_pixels(&pixels, NARROW_COLS, NARROW_ROWS, "> ", "abcdefghijklmn", 16);

    // 15th char must slide the viewport left rather than hiding under `_`.
    assert!(a.input_byte(b'o').is_none());
    let dmg15 = render_narrow(&mut a, &mut pixels);
    assert_eq!(dmg15.rows(), &[input_row]);
    assert_input_row_pixels(&pixels, NARROW_COLS, NARROW_ROWS, "< ", "bcdefghijklmno", 16);

    // Characters 16..=22 each echo and report input-row damage.
    for &b in b"pqrstuv" {
        assert!(a.input_byte(b).is_none());
        let dmg = render_narrow(&mut a, &mut pixels);
        assert_eq!(dmg.rows(), &[input_row]);
    }
    assert_input_row_pixels(&pixels, NARROW_COLS, NARROW_ROWS, "< ", "ijklmnopqrstuv", 16);

    // Every remaining character up to MAX_INPUT_BYTES echoes with alternating bytes.
    for i in 22..MAX_INPUT_BYTES {
        let ch = b'a' + (i % 26) as u8;
        assert!(a.input_byte(ch).is_none());
        let dmg = render_narrow(&mut a, &mut pixels);
        assert_eq!(dmg.rows(), &[input_row]);
    }
    assert_eq!(a.input().len(), MAX_INPUT_BYTES);
    let tail_at_cap = &a.input()[MAX_INPUT_BYTES - 14..];
    assert_input_row_pixels(&pixels, NARROW_COLS, NARROW_ROWS, "< ", tail_at_cap, 16);

    // Past MAX_INPUT_BYTES the input is capped and produces no damage.
    assert!(a.input_byte(b'!').is_none());
    assert!(render_narrow(&mut a, &mut pixels).is_empty());

    // Backspace echoes every deletion back down to the unscrolled 14-char boundary.
    for remaining in (14..MAX_INPUT_BYTES).rev() {
        assert!(a.input_byte(0x08).is_none());
        assert_eq!(a.input().len(), remaining);
        let dmg = render_narrow(&mut a, &mut pixels);
        assert_eq!(dmg.rows(), &[input_row]);
    }
    assert_input_row_pixels(&pixels, NARROW_COLS, NARROW_ROWS, "> ", "abcdefghijklmn", 16);
    assert_eq!(a.storage_capacities(), capacities, "scrolling allocates nothing");
}

#[test]
fn refusal_banner_clears_when_user_edits_or_clears_input_line() {
    let mut a = panel();
    for &b in b"abc" {
        assert!(a.input_byte(b).is_none());
    }
    let mut reserve = RefuseReservation::at(1);
    assert!(a.input_byte_with(b'\n', &mut reserve).is_none());
    assert_eq!(a.refusal_reason(), Some(assistant::SUBMIT_REFUSED));
    assert_panel_refusal_pixels(&mut a, assistant::SUBMIT_REFUSED);

    // Ignored control byte leaves the refusal banner in place.
    assert!(a.input_byte(0x00).is_none());
    assert_eq!(a.refusal_reason(), Some(assistant::SUBMIT_REFUSED));

    // Printable edit clears the refusal banner and restores the separator row.
    assert!(a.input_byte(b'd').is_none());
    assert_eq!(a.input(), "abcd");
    assert_eq!(a.refusal_reason(), None);
    assert_panel_refusal_pixels(&mut a, "");

    // Backspace clears QUEUE_REFUSED; backspacing an empty line does not clear KEYS_DROPPED.
    a.refuse(assistant::QUEUE_REFUSED);
    assert_panel_refusal_pixels(&mut a, assistant::QUEUE_REFUSED);
    assert!(a.input_byte(0x08).is_none());
    assert_eq!(a.input(), "abc");
    assert_eq!(a.refusal_reason(), None);
    assert_panel_refusal_pixels(&mut a, "");

    for _ in 0..3 {
        assert!(a.input_byte(0x7F).is_none());
    }
    assert!(a.input().is_empty());
    a.refuse(assistant::KEYS_DROPPED);
    assert_panel_refusal_pixels(&mut a, assistant::KEYS_DROPPED);
    assert!(a.input_byte(0x08).is_none());
    assert_eq!(a.refusal_reason(), Some(assistant::KEYS_DROPPED));
    assert!(a.input_byte(b'\t').is_none());
    assert_eq!(a.input(), " ");
    assert_eq!(a.refusal_reason(), None);
    assert_panel_refusal_pixels(&mut a, "");

    // At MAX_INPUT_BYTES an ignored overflow byte keeps the refusal; DEL clears it.
    for _ in 1..MAX_INPUT_BYTES {
        assert!(a.input_byte(b'x').is_none());
    }
    assert_eq!(a.input().len(), MAX_INPUT_BYTES);
    a.refuse(assistant::SUBMIT_REFUSED);
    assert_panel_refusal_pixels(&mut a, assistant::SUBMIT_REFUSED);
    assert!(a.input_byte(b'z').is_none());
    assert_eq!(a.refusal_reason(), Some(assistant::SUBMIT_REFUSED));
    assert!(a.input_byte(0x7F).is_none());
    assert_eq!(a.input().len(), MAX_INPUT_BYTES - 1);
    assert_eq!(a.refusal_reason(), None);
    assert_panel_refusal_pixels(&mut a, "");
}

#[test]
fn error_replacing_truncated_stream_clears_truncated_marker() {
    let mut a = panel();
    let mut b_a = buffer();
    render(&mut a, &mut b_a);

    // LlmEvent::Error replacing a >MAX_MESSAGE_BYTES partial stream clears `truncated`.
    let r1 = a.submit("long one");
    let big = "a".repeat(128);
    for i in 0..10u32 {
        assert!(a.on_event(chunk(r1, i, &big)));
    }
    assert!(reply(&a, r1).truncated);
    render(&mut a, &mut b_a);
    assert!(a.on_event(LlmEvent::Error {
        req_id: r1,
        reason: "worker failed",
    }));
    let m1 = reply(&a, r1);
    assert_eq!(m1.role, Role::Error);
    assert!(!m1.streaming);
    assert_eq!(m1.text, "worker failed");
    assert!(!m1.truncated, "short error must clear prior stream truncation");
    render(&mut a, &mut b_a);

    let mut clean = panel();
    let mut b_clean = buffer();
    let rc = clean.submit("long one");
    assert!(clean.on_event(LlmEvent::Error {
        req_id: rc,
        reason: "worker failed",
    }));
    render(&mut clean, &mut b_clean);
    assert_eq!(
        b_a, b_clean,
        "no stale (truncated) line may remain after error replaces a truncated stream"
    );

    // fail_request also clears `truncated` when replacing a truncated partial stream.
    let r2 = a.submit("long two");
    for i in 0..10u32 {
        assert!(a.on_event(chunk(r2, i, &big)));
    }
    assert!(reply(&a, r2).truncated);
    assert!(a.fail_request(r2, "local failure"));
    let m2 = reply(&a, r2);
    assert_eq!(m2.role, Role::Error);
    assert!(!m2.streaming);
    assert_eq!(m2.text, "local failure");
    assert!(!m2.truncated);

    // An overlong error reason that itself exceeds MAX_MESSAGE_BYTES stays marked truncated.
    let r3 = a.submit("overlong error");
    let huge_err = "e".repeat(MAX_MESSAGE_BYTES + 16);
    assert!(a.on_event(LlmEvent::Error {
        req_id: r3,
        reason: &huge_err,
    }));
    let m3 = reply(&a, r3);
    assert_eq!(m3.text.len(), MAX_MESSAGE_BYTES);
    assert!(m3.truncated);
}
