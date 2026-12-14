//! Host tests for the DESKTOP-7 assistant chat panel.
//!
//! `kernel/src/desktop/assistant.rs` is pure — no device, no `crate::` item, no
//! global — so it compiles into this host crate through `#[path]`, and the
//! rules the kernel runs are the rules asserted here: one `req_id` per message,
//! interleaved streams routed by id, bounded text, an input line, and a render
//! that reports only the rows it changed.

#![cfg(test)]
#![allow(dead_code)]

#[path = "../../kernel/src/desktop/assistant.rs"]
pub mod assistant;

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
    // The window calls this once the transport has spent every start attempt:
    // no request was ever accepted, so every streaming reply must become a
    // visible error rather than an ellipsis that never resolves.
    let mut a = panel();
    let x = a.submit("first question");
    let y = a.submit("second question");
    assert!(a.on_event(chunk(y, 0, "partial")));
    assert_eq!(a.pending(), 2);

    let reason = "the assistant transport could not start";
    assert_eq!(a.fail_streaming(reason), 2);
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
    assert_eq!(a.fail_streaming("late give-up"), 0);
    assert_eq!(reply(&a, done).role, Role::Assistant);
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
