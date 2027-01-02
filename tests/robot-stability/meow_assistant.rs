//! Focused tests for the startup Local AI assistant overlay and `AssistantLink`
//! contract (`cargo test -p work_owner --features startup --test meow_assistant`).
//! Uses production `work_runtime::Session::start`, real PS/2 Set 1 scancodes,
//! audited `Handoff`, a fake `AssistantLink`, and exact 8x8 glyph pixel checks.
#![forbid(unsafe_code)]

use aios_ps2kbd::{
    Decoder, InputAudit, InputConsumer, InputEvent, InputQueue, MouseButton, MouseDecoder,
    SequencedInput,
};
use aios_text_render::{glyph_or_fallback, PixelFormat, GLYPH_W};
use desktop_apps::{
    app_surface::{
        ACCENT, AMBER, DANGER_SOFT, DISABLED_INK, ELEVATED, INK, MINT, MUTED, NIGHT, OK_SOFT,
        RAIL, RED, SIDE, SOFT, WARN_SOFT,
    },
    look::Rgb,
    wm::HEAP_PIXELS,
};
use std::collections::VecDeque;
use work_runtime::{AssistantLink, Session, State};
use work_shell::{App, H, W};

const FORMAT: PixelFormat = PixelFormat::GOP_BGR;

// PS/2 Set 1 make scancodes.
const ESC: u8 = 0x01;
const KEY_1: u8 = 0x02;
const KEY_2: u8 = 0x03;
const KEY_5: u8 = 0x06;
const BACKSPACE: u8 = 0x0e;
const KEY_Q: u8 = 0x10;
const KEY_W: u8 = 0x11;
const ENTER: u8 = 0x1c;
const LCTRL: u8 = 0x1d;
const KEY_A: u8 = 0x1e;
const KEY_S: u8 = 0x1f;
const LSHIFT: u8 = 0x2a;
const LALT: u8 = 0x38;

// Exact answer / question / prompt pixel origins on the 1280x800 startup screen.
const PANEL_X: usize = (W - 784) / 2; // 248
const PANEL_Y: usize = 94;
const QUESTION_X: usize = PANEL_X + 40; // 288
const QUESTION_Y: usize = PANEL_Y + 128; // 222
const ANSWER_X: usize = PANEL_X + 40; // 288
const ANSWER_Y: usize = PANEL_Y + 242; // 336
const ANSWER_LINE_H: usize = 16;
const PROMPT_X: usize = PANEL_X + 38; // 286
const PROMPT_Y: usize = PANEL_Y + 514; // 608

fn ascii_scancode(b: u8) -> (bool, u8) {
    match b {
        b'1'..=b'9' => (false, 0x02 + (b - b'1')),
        b'0' => (false, 0x0b),
        b'-' => (false, 0x0c),
        b'=' => (false, 0x0d),
        b'+' => (true, 0x0d),
        b'q' => (false, 0x10),
        b'w' => (false, 0x11),
        b'e' => (false, 0x12),
        b'r' => (false, 0x13),
        b't' => (false, 0x14),
        b'y' => (false, 0x15),
        b'u' => (false, 0x16),
        b'i' => (false, 0x17),
        b'o' => (false, 0x18),
        b'p' => (false, 0x19),
        b'a' => (false, 0x1e),
        b's' => (false, 0x1f),
        b'd' => (false, 0x20),
        b'f' => (false, 0x21),
        b'g' => (false, 0x22),
        b'h' => (false, 0x23),
        b'j' => (false, 0x24),
        b'k' => (false, 0x25),
        b'l' => (false, 0x26),
        b'z' => (false, 0x2c),
        b'x' => (false, 0x2d),
        b'c' => (false, 0x2e),
        b'v' => (false, 0x2f),
        b'b' => (false, 0x30),
        b'n' => (false, 0x31),
        b'm' => (false, 0x32),
        b',' => (false, 0x33),
        b'.' => (false, 0x34),
        b'/' => (false, 0x35),
        b'?' => (true, 0x35),
        b'!' => (true, 0x02),
        b' ' => (false, 0x39),
        b'A'..=b'Z' => {
            let (_, code) = ascii_scancode(b.to_ascii_lowercase());
            (true, code)
        }
        other => panic!("unsupported test ASCII byte {other:#x}"),
    }
}

fn mon1_packet(seq: u64, stamp_ms: u64, worker: bool) -> [u8; 48] {
    let mut pkt = [0u8; 48];
    pkt[0..4].copy_from_slice(b"MON1");
    pkt[4..12].copy_from_slice(&seq.to_le_bytes());
    pkt[12..20].copy_from_slice(&stamp_ms.to_le_bytes());
    pkt[20..24].copy_from_slice(&4u32.to_le_bytes());
    pkt[24..28].copy_from_slice(&125u32.to_le_bytes());
    pkt[28..32].copy_from_slice(&512u32.to_le_bytes());
    pkt[32..36].copy_from_slice(&2048u32.to_le_bytes());
    pkt[36..40].copy_from_slice(&1024u32.to_le_bytes());
    pkt[40..44].copy_from_slice(&4096u32.to_le_bytes());
    let flags = 2u32 | if worker { 4 } else { 0 };
    pkt[44..48].copy_from_slice(&flags.to_le_bytes());
    pkt
}

struct FakeLink {
    emit_health: bool,
    worker_ready: bool,
    cadence_ms: u64,
    last_sent_ms: Option<u64>,
    seq: u64,
    custom_health: VecDeque<Option<[u8; 48]>>,
    reject_next_submit: bool,
    submitted: Vec<(u64, String)>,
    cancelled: Vec<u64>,
    replies: VecDeque<(u64, Result<String, ()>)>,
}

impl FakeLink {
    fn healthy() -> Self {
        Self {
            emit_health: true,
            worker_ready: true,
            cadence_ms: 200,
            last_sent_ms: None,
            seq: 0,
            custom_health: VecDeque::new(),
            reject_next_submit: false,
            submitted: Vec::new(),
            cancelled: Vec::new(),
            replies: VecDeque::new(),
        }
    }

    fn silent() -> Self {
        let mut link = Self::healthy();
        link.emit_health = false;
        link
    }

    fn push_reply(&mut self, id: u64, result: Result<&str, ()>) {
        self.replies
            .push_back((id, result.map(String::from)));
    }
}

impl AssistantLink for FakeLink {
    fn health(&mut self, now_ms: u64) -> Option<[u8; 48]> {
        if let Some(next) = self.custom_health.pop_front() {
            return next;
        }
        if !self.emit_health {
            return None;
        }
        let due = self
            .last_sent_ms
            .is_none_or(|prev| now_ms.saturating_sub(prev) >= self.cadence_ms);
        if !due {
            return None;
        }
        self.seq += 1;
        self.last_sent_ms = Some(now_ms);
        Some(mon1_packet(self.seq, now_ms, self.worker_ready))
    }

    fn submit(&mut self, id: u64, text: &str) -> bool {
        assert!(id > 0, "request id must be nonzero");
        if let Some((prev_id, _)) = self.submitted.last() {
            assert!(id > *prev_id, "request id must be strictly monotonic");
        }
        assert!(!text.is_empty() && text.len() <= 192);
        assert!(text.bytes().all(|b| (0x20..=0x7E).contains(&b)));
        self.submitted.push((id, String::from(text)));
        if self.reject_next_submit {
            self.reject_next_submit = false;
            return false;
        }
        true
    }

    fn take(&mut self) -> Option<(u64, Result<String, ()>)> {
        self.replies.pop_front()
    }

    fn cancel(&mut self, id: u64) {
        self.cancelled.push(id);
    }
}

struct Producer {
    keyboard: Decoder,
    mouse: MouseDecoder,
    queue: InputQueue,
    left: bool,
    pos: (i32, i32),
}

impl Producer {
    fn new() -> Self {
        Self {
            keyboard: Decoder::new(),
            mouse: MouseDecoder::new(),
            queue: InputQueue::new(),
            left: false,
            pos: (0, 0),
        }
    }

    fn audit(&self) -> InputAudit {
        self.queue.audit()
    }

    fn position(&self) -> (i32, i32) {
        self.pos
    }

    fn keyboard(&mut self, byte: u8) {
        if let Some(ev) = self.keyboard.push(byte) {
            self.queue.push(InputEvent::Key(ev));
        }
    }

    fn press_key(&mut self, modifier: u8, scancode: u8) {
        if modifier != 0 {
            self.keyboard(modifier);
        }
        self.keyboard(scancode);
        self.keyboard(scancode | 0x80);
        if modifier != 0 {
            self.keyboard(modifier | 0x80);
        }
    }

    fn press_ascii(&mut self, b: u8) {
        let (shift, scancode) = ascii_scancode(b);
        self.press_key(if shift { LSHIFT } else { 0 }, scancode);
    }

    fn mouse_packet(&mut self, dx: i32, dy_screen: i32, pressed: bool) {
        let dy = -dy_screen;
        assert!((-255..=255).contains(&dx) && (-255..=255).contains(&dy));
        let header =
            8 | u8::from(pressed) | u8::from(dx < 0) * 16 | u8::from(dy < 0) * 32;
        for byte in [header, dx as u8, dy as u8] {
            if let Some(packet) = self.mouse.push(byte) {
                let held = packet.buttons & 1 != 0;
                if packet.dx != 0 || packet.dy != 0 {
                    self.pos.0 = self.pos.0.saturating_add(packet.dx).clamp(0, W as i32 - 1);
                    self.pos.1 = self.pos.1.saturating_add(packet.dy).clamp(0, H as i32 - 1);
                    self.queue.push(InputEvent::PointerMove {
                        dx: packet.dx,
                        dy: packet.dy,
                    });
                }
                if self.left != held {
                    self.left = held;
                    self.queue.push(InputEvent::Button {
                        button: MouseButton::Left,
                        pressed: held,
                    });
                }
            }
        }
    }

    fn take_batch(&mut self) -> (Vec<SequencedInput>, InputAudit) {
        let mut batch = Vec::new();
        while let Some(item) = self.queue.pop_for(InputConsumer::Desktop) {
            batch.push(item);
        }
        (batch, self.queue.audit())
    }
}

struct Harness {
    session: Session,
    input: Producer,
    now_ms: u64,
    frame: Vec<u32>,
}

impl Harness {
    fn boot() -> Self {
        let input = Producer::new();
        let audit = input.audit();
        let mut session = Session::start(audit, &HEAP_PIXELS).unwrap();
        let mut frame = Vec::new();
        let state = session
            .turn(0, &[], audit, |buf| {
                frame.clear();
                frame.extend_from_slice(buf);
                buf.len()
            })
            .unwrap();
        assert_eq!(state, State::Ready);
        assert_eq!(session.frames(), 1);
        assert_eq!(frame.len(), W * H);
        Self {
            session,
            input,
            now_ms: 0,
            frame,
        }
    }

    fn step(&mut self, dt_ms: u64, link: Option<&mut FakeLink>) -> State {
        self.now_ms += dt_ms;
        if let Some(l) = link {
            self.session.assistant_tick(self.now_ms, l);
        }
        let (batch, audit) = self.input.take_batch();
        let frame = &mut self.frame;
        self.session
            .turn(self.now_ms, &batch, audit, |buf| {
                frame.clear();
                frame.extend_from_slice(buf);
                buf.len()
            })
            .unwrap()
    }

    fn press(&mut self, modifier: u8, scancode: u8, link: Option<&mut FakeLink>) -> State {
        self.input.press_key(modifier, scancode);
        self.step(20, link)
    }

    fn type_text(&mut self, text: &str, mut link: Option<&mut FakeLink>) -> State {
        let mut state = self.session.state();
        for chunk in text.as_bytes().chunks(8) {
            for &b in chunk {
                self.input.press_ascii(b);
            }
            state = self.step(20, link.as_deref_mut());
        }
        state
    }

    fn move_pointer(&mut self, x: i32, y: i32, held: bool, mut link: Option<&mut FakeLink>) {
        while self.input.position() != (x, y) {
            let (cx, cy) = self.input.position();
            self.input
                .mouse_packet((x - cx).clamp(-115, 115), (y - cy).clamp(-115, 115), held);
            self.step(10, link.as_deref_mut());
        }
    }

    fn click(&mut self, x: i32, y: i32, mut link: Option<&mut FakeLink>) -> State {
        self.move_pointer(x, y, false, link.as_deref_mut());
        self.input.mouse_packet(0, 0, true);
        self.step(10, link.as_deref_mut());
        self.input.mouse_packet(0, 0, false);
        self.step(10, link)
    }

    fn enable_ai_via_settings(&mut self, link: &mut FakeLink) {
        assert_eq!(self.press(LALT, KEY_5, Some(link)), State::Ready);
        assert_eq!(self.session.focus(), Some(App::Settings));
        assert_eq!(self.press(0, ENTER, Some(link)), State::Question);
        assert_eq!(self.step(20, Some(link)), State::Question);
        assert_eq!(self.press(LCTRL, ENTER, Some(link)), State::Ready);
        assert_glyph_text(&self.frame, 1060, 29, "AI on", MINT, OK_SOFT);
    }

    fn retire(self) {
        self.session.retire();
    }
}

fn px(frame: &[u32], x: usize, y: usize) -> u32 {
    frame[y * W + x]
}

fn assert_glyph_text(frame: &[u32], x: usize, y: usize, label: &str, fg: Rgb, bg: Rgb) {
    let fg_px = fg.to_pixel(FORMAT);
    let bg_px = bg.to_pixel(FORMAT);
    for (i, ch) in label.chars().enumerate() {
        let glyph = glyph_or_fallback(ch);
        let ox = x + i * GLYPH_W;
        for (gy, &row) in glyph.iter().enumerate() {
            for gx in 0..GLYPH_W {
                let expected = if row & (1 << gx) != 0 { fg_px } else { bg_px };
                let actual = px(frame, ox + gx, y + gy);
                assert_eq!(
                    actual, expected,
                    "glyph mismatch for {:?} char {:?} at ({}, {})",
                    label, ch, ox + gx, y + gy
                );
            }
        }
    }
}

#[test]
fn unconnected_state_preserves_startup_no_redraws_and_honest_offline_overlay() {
    let mut h = Harness::boot();
    assert_eq!(h.session.focus(), Some(App::Files));
    assert_glyph_text(&h.frame, 1057, 29, "AI off", SOFT, SIDE);
    // Footer hint space must remain clean RAIL when no link is configured.
    for x in 432..560 {
        assert_eq!(px(&h.frame, x, H - 27), RAIL.to_pixel(FORMAT));
    }

    // Empty polls without a service cause zero chat redraws.
    let frames_before = h.session.frames();
    for _ in 0..10 {
        assert_eq!(h.step(200, None), State::Ready);
    }
    assert_eq!(h.session.frames(), frames_before);

    // Alt+A opens an honest offline overlay that cannot submit prompts.
    assert_eq!(h.press(LALT, KEY_A, None), State::Ready);
    assert_glyph_text(&h.frame, PANEL_X + 784 - 168 + 26, PANEL_Y + 29, "OFFLINE", SOFT, SIDE);
    assert_glyph_text(
        &h.frame,
        PANEL_X + 52,
        PANEL_Y + 172,
        "No local AI service is connected to this session.",
        INK,
        NIGHT,
    );
    assert_glyph_text(
        &h.frame,
        PANEL_X + 784 - 184,
        PANEL_Y + 488,
        "Input locked (off)",
        DISABLED_INK,
        ELEVATED,
    );

    // Typing and Enter do nothing while offline.
    h.type_text("hello", None);
    assert_eq!(h.press(0, ENTER, None), State::Ready);

    // Escape closes cleanly back to Files with no spurious redraws afterward.
    assert_eq!(h.press(0, ESC, None), State::Ready);
    assert_eq!(h.session.focus(), Some(App::Files));
    let frames_after_close = h.session.frames();
    for _ in 0..5 {
        assert_eq!(h.step(200, None), State::Ready);
    }
    assert_eq!(h.session.frames(), frames_after_close);

    h.retire();
}

#[test]
fn consent_requires_visible_settings_confirmation_and_heartbeats_do_not_redraw() {
    let mut h = Harness::boot();
    let mut link = FakeLink::healthy();

    // First tick announces link presence and paints the Alt A footer hint once.
    assert_eq!(h.step(20, Some(&mut link)), State::Ready);
    assert_eq!(h.session.frames(), 2);
    assert_glyph_text(&h.frame, 438, H - 27, "Alt A", INK, ELEVATED);
    assert_glyph_text(&h.frame, 492, H - 27, "Local AI", SOFT, RAIL);
    assert_glyph_text(&h.frame, 1057, 29, "AI off", SOFT, SIDE);

    // Repeated 200ms healthy heartbeats on idle polls trigger ZERO frame transfers.
    for _ in 0..10 {
        assert_eq!(h.step(200, Some(&mut link)), State::Ready);
    }
    assert_eq!(h.session.frames(), 2);
    assert!(link.submitted.is_empty());

    // Opening Alt+A before Settings opt-in shows honest disabled state & instructions.
    assert_eq!(h.press(LALT, KEY_A, Some(&mut link)), State::Ready);
    assert_glyph_text(
        &h.frame,
        PANEL_X + 784 - 168 + 26,
        PANEL_Y + 29,
        "OFF (OPT-IN)",
        AMBER,
        WARN_SOFT,
    );
    assert_glyph_text(
        &h.frame,
        PANEL_X + 52,
        PANEL_Y + 170,
        "Worker status   /   Ready   (opt-in required)",
        MINT,
        NIGHT,
    );
    assert_glyph_text(
        &h.frame,
        PANEL_X + 70,
        PANEL_Y + 272,
        "2. Press Alt 5 to open Settings.",
        INK,
        WARN_SOFT,
    );
    assert_glyph_text(
        &h.frame,
        PANEL_X + 70,
        PANEL_Y + 296,
        "3. Press Enter, then confirm with Ctrl Enter.",
        INK,
        WARN_SOFT,
    );

    // Cannot submit prompts without explicit consent.
    h.type_text("secret?", Some(&mut link));
    assert_eq!(h.press(0, ENTER, Some(&mut link)), State::Ready);
    assert_eq!(h.step(20, Some(&mut link)), State::Ready);
    assert!(link.submitted.is_empty());
    assert_eq!(h.press(0, ESC, Some(&mut link)), State::Ready);

    // Real Settings opt-in rejects Ctrl+Enter without a quiet confirmation drain.
    assert_eq!(h.press(LALT, KEY_5, Some(&mut link)), State::Ready);
    assert_eq!(h.press(0, ENTER, Some(&mut link)), State::Question);
    assert_eq!(h.press(LCTRL, ENTER, Some(&mut link)), State::Question);
    assert_glyph_text(&h.frame, 1057, 29, "AI off", SOFT, SIDE);

    // After a neutral empty drain, Ctrl+Enter enables local AI for this session.
    assert_eq!(h.step(20, Some(&mut link)), State::Question);
    assert_eq!(h.press(LCTRL, ENTER, Some(&mut link)), State::Ready);
    assert_glyph_text(&h.frame, 1060, 29, "AI on", MINT, OK_SOFT);
    assert_glyph_text(&h.frame, 438, H - 27, "Alt A", MINT, OK_SOFT);
    assert_glyph_text(&h.frame, 492, H - 27, "Local AI", MINT, RAIL);
    let settings = App::Settings.client();
    assert_glyph_text(
        &h.frame,
        settings.x as usize + 26,
        settings.y as usize + 296,
        "Press Alt A to open the Local AI assistant.",
        MINT,
        NIGHT,
    );

    // Steady-state heartbeats while AI is on still produce ZERO frame transfers.
    let frames_enabled = h.session.frames();
    for _ in 0..8 {
        assert_eq!(h.step(200, Some(&mut link)), State::Ready);
    }
    assert_eq!(h.session.frames(), frames_enabled);

    h.retire();
}

#[test]
fn prompt_editing_bounds_submit_once_wrapped_reply_rendering_and_follow_up() {
    let mut h = Harness::boot();
    let mut link = FakeLink::healthy();
    assert_eq!(h.step(20, Some(&mut link)), State::Ready);
    h.enable_ai_via_settings(&mut link);

    // Open Local AI overlay.
    assert_eq!(h.press(LALT, KEY_A, Some(&mut link)), State::Ready);
    assert_glyph_text(
        &h.frame,
        PANEL_X + 784 - 168 + 26,
        PANEL_Y + 29,
        "SESSION ON",
        MINT,
        OK_SOFT,
    );
    assert_glyph_text(&h.frame, ANSWER_X, ANSWER_Y, "Ready for a local question.", INK, NIGHT);

    // Empty and whitespace-only prompts never submit.
    assert_eq!(h.press(0, ENTER, Some(&mut link)), State::Ready);
    h.type_text("   ", Some(&mut link));
    assert_eq!(h.press(0, ENTER, Some(&mut link)), State::Ready);
    assert_eq!(h.step(20, Some(&mut link)), State::Ready);
    assert!(link.submitted.is_empty());
    for _ in 0..3 {
        assert_eq!(h.press(0, BACKSPACE, Some(&mut link)), State::Ready);
    }

    // Edit prompt with Backspace and submit once with Enter.
    h.type_text("What is 2+2??", Some(&mut link));
    assert_eq!(h.press(0, BACKSPACE, Some(&mut link)), State::Ready);
    assert_glyph_text(&h.frame, PROMPT_X, PROMPT_Y, "What is 2+2?", INK, NIGHT);
    assert_eq!(h.press(0, ENTER, Some(&mut link)), State::Ready);
    assert_glyph_text(&h.frame, QUESTION_X, QUESTION_Y, "What is 2+2?", INK, SIDE);
    assert_glyph_text(
        &h.frame,
        ANSWER_X,
        ANSWER_Y,
        "Waiting for the local model worker...",
        MINT,
        NIGHT,
    );
    assert!(link.submitted.is_empty(), "queued request delivers on subsequent tick");

    // Subsequent tick delivers the request without redundant redraw.
    let frames_waiting = h.session.frames();
    assert_eq!(h.step(20, Some(&mut link)), State::Ready);
    assert_eq!(link.submitted.len(), 1);
    let (id1, ref q1) = link.submitted[0];
    assert_eq!(q1, "What is 2+2?");
    assert_eq!(h.session.frames(), frames_waiting);

    // Extra Enter and typing while waiting do not double-submit.
    assert_eq!(h.press(0, ENTER, Some(&mut link)), State::Ready);
    h.type_text("nope", Some(&mut link));
    assert_eq!(h.step(20, Some(&mut link)), State::Ready);
    assert_eq!(link.submitted.len(), 1);

    // Multi-line wrapped reply renders at exact origin (288, 336), 84 cols, 16px stride.
    let line0 = "Four. MEOW OS keeps local model replies inside this overlay with clear readable";
    let line1 = "wrapping across lines.";
    let line2 = "Second paragraph check.";
    let full_reply = format!("{line0} {line1}\n{line2}");
    link.push_reply(id1, Ok(&full_reply));
    let frames_before_reply = h.session.frames();
    assert_eq!(h.step(20, Some(&mut link)), State::Ready);
    assert_eq!(h.session.frames(), frames_before_reply + 1);
    assert_glyph_text(&h.frame, ANSWER_X, ANSWER_Y, line0, INK, NIGHT);
    assert_glyph_text(&h.frame, ANSWER_X, ANSWER_Y + ANSWER_LINE_H, line1, INK, NIGHT);
    assert_glyph_text(
        &h.frame,
        ANSWER_X,
        ANSWER_Y + 2 * ANSWER_LINE_H,
        line2,
        INK,
        NIGHT,
    );

    // Easy to ask again right away, enforcing the exact 192-byte prompt limit.
    let over_prompt = "a".repeat(195);
    h.type_text(&over_prompt, Some(&mut link));
    assert_glyph_text(
        &h.frame,
        PANEL_X + 784 - 152,
        PANEL_Y + 488,
        "192 / 192 ASCII",
        AMBER,
        ELEVATED,
    );
    assert_eq!(h.press(0, BACKSPACE, Some(&mut link)), State::Ready);
    h.type_text("z", Some(&mut link));
    assert_eq!(h.press(0, ENTER, Some(&mut link)), State::Ready);
    assert_eq!(h.step(20, Some(&mut link)), State::Ready);
    assert_eq!(link.submitted.len(), 2);
    let (id2, ref q2) = link.submitted[1];
    assert!(id2 > id1);
    assert_eq!(q2.len(), 192);
    assert!(q2.ends_with('z'));

    // Exact 768-byte ASCII reply is accepted and rendered.
    let max_reply = "b".repeat(768);
    link.push_reply(id2, Ok(&max_reply));
    assert_eq!(h.step(20, Some(&mut link)), State::Ready);
    assert_glyph_text(&h.frame, ANSWER_X, ANSWER_Y, &"b".repeat(84), INK, NIGHT);
    assert_glyph_text(
        &h.frame,
        ANSWER_X,
        ANSWER_Y + 9 * ANSWER_LINE_H,
        &"b".repeat(12),
        INK,
        NIGHT,
    );

    h.retire();
}

#[test]
fn cancellation_stale_late_reply_rejection_and_toggle_cancel() {
    let mut h = Harness::boot();
    let mut link = FakeLink::healthy();
    assert_eq!(h.step(20, Some(&mut link)), State::Ready);
    h.enable_ai_via_settings(&mut link);

    // Submit first request, then cancel & close with Esc.
    assert_eq!(h.press(LALT, KEY_A, Some(&mut link)), State::Ready);
    h.type_text("First question", Some(&mut link));
    assert_eq!(h.press(0, ENTER, Some(&mut link)), State::Ready);
    assert_eq!(h.step(20, Some(&mut link)), State::Ready);
    let id1 = link.submitted[0].0;
    assert_eq!(h.press(0, ESC, Some(&mut link)), State::Ready);
    assert_eq!(h.session.focus(), Some(App::Settings));

    // Next tick sends cancel(id1) and discards late/unsolicited replies without redraw.
    link.push_reply(id1, Ok("STALE LATE REPLY"));
    link.push_reply(999_999, Ok("UNSOLICITED REPLY"));
    let frames_closed = h.session.frames();
    assert_eq!(h.step(20, Some(&mut link)), State::Ready);
    assert_eq!(link.cancelled, vec![id1]);
    assert_eq!(h.session.frames(), frames_closed);

    // Reopening starts clean; stale reply behind active reply is ignored while active reply shows.
    assert_eq!(h.press(LALT, KEY_A, Some(&mut link)), State::Ready);
    assert_glyph_text(&h.frame, ANSWER_X, ANSWER_Y, "Ready for a local question.", INK, NIGHT);
    h.type_text("Second question", Some(&mut link));
    assert_eq!(h.press(0, ENTER, Some(&mut link)), State::Ready);
    assert_eq!(h.step(20, Some(&mut link)), State::Ready);
    let id2 = link.submitted[1].0;
    assert!(id2 > id1);

    link.push_reply(id1, Ok("OLD CANCELLED ANSWER"));
    link.push_reply(id2, Ok("Fresh valid answer"));
    assert_eq!(h.step(20, Some(&mut link)), State::Ready);
    assert_glyph_text(&h.frame, ANSWER_X, ANSWER_Y, "Fresh valid answer", INK, NIGHT);

    // Alt+A toggle-close while a third request is in flight also cancels it cleanly.
    h.type_text("Third question", Some(&mut link));
    assert_eq!(h.press(0, ENTER, Some(&mut link)), State::Ready);
    assert_eq!(h.step(20, Some(&mut link)), State::Ready);
    let id3 = link.submitted[2].0;
    assert!(id3 > id2);
    assert_eq!(h.press(LALT, KEY_A, Some(&mut link)), State::Ready);
    assert_eq!(h.step(20, Some(&mut link)), State::Ready);
    assert_eq!(link.cancelled, vec![id1, id3]);

    h.retire();
}

#[test]
fn errors_timeout_excess_invalid_output_health_expiry_and_settings_disable() {
    let mut h = Harness::boot();
    let mut link = FakeLink::healthy();
    assert_eq!(h.step(20, Some(&mut link)), State::Ready);
    h.enable_ai_via_settings(&mut link);
    assert_eq!(h.press(LALT, KEY_A, Some(&mut link)), State::Ready);

    // 1. Transport submit failure shows error and never reuses the failed ID.
    link.reject_next_submit = true;
    h.type_text("Try one", Some(&mut link));
    assert_eq!(h.press(0, ENTER, Some(&mut link)), State::Ready);
    assert_eq!(h.step(20, Some(&mut link)), State::Ready);
    let id_fail = link.submitted[0].0;
    assert_glyph_text(
        &h.frame,
        ANSWER_X,
        ANSWER_Y,
        "Local AI transport unavailable. Try again.",
        RED,
        NIGHT,
    );

    // 2. Worker error Err(()) shows honest error.
    h.type_text("Try two", Some(&mut link));
    assert_eq!(h.press(0, ENTER, Some(&mut link)), State::Ready);
    assert_eq!(h.step(20, Some(&mut link)), State::Ready);
    let id_err = link.submitted[1].0;
    assert!(id_err > id_fail);
    link.push_reply(id_err, Err(()));
    assert_eq!(h.step(20, Some(&mut link)), State::Ready);
    assert_glyph_text(
        &h.frame,
        ANSWER_X,
        ANSWER_Y,
        "Local AI could not complete this request. Try again.",
        RED,
        NIGHT,
    );

    // 3. Excess (>768 bytes) reply is rejected.
    h.type_text("Try excess", Some(&mut link));
    assert_eq!(h.press(0, ENTER, Some(&mut link)), State::Ready);
    assert_eq!(h.step(20, Some(&mut link)), State::Ready);
    let id_excess = link.submitted[2].0;
    let too_long = "x".repeat(769);
    link.push_reply(id_excess, Ok(&too_long));
    assert_eq!(h.step(20, Some(&mut link)), State::Ready);
    assert_glyph_text(
        &h.frame,
        ANSWER_X,
        ANSWER_Y,
        "Reply rejected: exceeds the 768-byte ASCII limit.",
        RED,
        NIGHT,
    );

    // 4. Control/escape and non-ASCII replies are rejected.
    for bad in ["bad\x1b[31mred", "caf\u{00e9}", "   "] {
        h.type_text("Try invalid", Some(&mut link));
        assert_eq!(h.press(0, ENTER, Some(&mut link)), State::Ready);
        assert_eq!(h.step(20, Some(&mut link)), State::Ready);
        let id_bad = link.submitted.last().unwrap().0;
        link.push_reply(id_bad, Ok(bad));
        assert_eq!(h.step(20, Some(&mut link)), State::Ready);
        assert_glyph_text(
            &h.frame,
            ANSWER_X,
            ANSWER_Y,
            "Reply rejected: invalid or non-printable output.",
            RED,
            NIGHT,
        );
    }

    // 5. Request timeout while healthy 200ms heartbeats continue: cancels and rejects late reply.
    h.type_text("Slow prompt", Some(&mut link));
    assert_eq!(h.press(0, ENTER, Some(&mut link)), State::Ready);
    assert_eq!(h.step(20, Some(&mut link)), State::Ready);
    let id_timeout = link.submitted.last().unwrap().0;
    for _ in 0..149 {
        assert_eq!(h.step(200, Some(&mut link)), State::Ready);
    }
    assert!(!link.cancelled.contains(&id_timeout));
    // Reaching 30,000 ms elapsed triggers timeout + cancel while AI stays on.
    assert_eq!(h.step(200, Some(&mut link)), State::Ready);
    assert!(link.cancelled.contains(&id_timeout));
    assert_glyph_text(&h.frame, 1060, 29, "AI on", MINT, OK_SOFT);
    assert_glyph_text(
        &h.frame,
        ANSWER_X,
        ANSWER_Y,
        "Local AI request timed out. Ask again or check Monitor.",
        RED,
        NIGHT,
    );
    // Late reply after timeout is ignored.
    link.push_reply(id_timeout, Ok("TOO LATE"));
    let frames_timeout = h.session.frames();
    assert_eq!(h.step(200, Some(&mut link)), State::Ready);
    assert_eq!(h.session.frames(), frames_timeout);

    // 6. Health expiry when health() returns None > 1000ms revokes consent and cancels in-flight.
    h.type_text("Drop worker", Some(&mut link));
    assert_eq!(h.press(0, ENTER, Some(&mut link)), State::Ready);
    assert_eq!(h.step(20, Some(&mut link)), State::Ready);
    let id_drop = link.submitted.last().unwrap().0;
    link.emit_health = false;
    for _ in 0..6 {
        assert_eq!(h.step(200, Some(&mut link)), State::Ready);
    }
    assert!(link.cancelled.contains(&id_drop));
    assert_glyph_text(&h.frame, 1057, 29, "AI off", SOFT, SIDE);
    assert_glyph_text(
        &h.frame,
        PANEL_X + 784 - 168 + 26,
        PANEL_Y + 29,
        "STALE",
        RED,
        DANGER_SOFT,
    );
    assert_glyph_text(
        &h.frame,
        PANEL_X + 52,
        PANEL_Y + 170,
        "Worker status   /   Stale",
        RED,
        NIGHT,
    );

    // Resuming heartbeats makes worker Ready again, but NEVER auto-enables consent.
    link.emit_health = true;
    assert_eq!(h.step(200, Some(&mut link)), State::Ready);
    assert_glyph_text(&h.frame, 1057, 29, "AI off", SOFT, SIDE);
    assert_glyph_text(
        &h.frame,
        PANEL_X + 784 - 168 + 26,
        PANEL_Y + 29,
        "OFF (OPT-IN)",
        AMBER,
        WARN_SOFT,
    );

    // 7. Disabling in Settings invalidates prior answers.
    assert_eq!(h.press(0, ESC, Some(&mut link)), State::Ready);
    h.enable_ai_via_settings(&mut link);
    assert_eq!(h.press(LALT, KEY_A, Some(&mut link)), State::Ready);
    h.type_text("Keep?", Some(&mut link));
    assert_eq!(h.press(0, ENTER, Some(&mut link)), State::Ready);
    assert_eq!(h.step(20, Some(&mut link)), State::Ready);
    let id_kept = link.submitted.last().unwrap().0;
    link.push_reply(id_kept, Ok("Session reply"));
    assert_eq!(h.step(20, Some(&mut link)), State::Ready);
    assert_glyph_text(&h.frame, ANSWER_X, ANSWER_Y, "Session reply", INK, NIGHT);

    assert_eq!(h.press(0, ESC, Some(&mut link)), State::Ready);
    assert_eq!(h.press(LALT, KEY_5, Some(&mut link)), State::Ready);
    assert_eq!(h.press(0, ENTER, Some(&mut link)), State::Question);
    assert_eq!(h.step(20, Some(&mut link)), State::Question);
    assert_eq!(h.press(LCTRL, ENTER, Some(&mut link)), State::Ready);
    assert_glyph_text(&h.frame, 1057, 29, "AI off", SOFT, SIDE);

    assert_eq!(h.press(LALT, KEY_A, Some(&mut link)), State::Ready);
    assert_glyph_text(
        &h.frame,
        PANEL_X + 784 - 168 + 26,
        PANEL_Y + 29,
        "OFF (OPT-IN)",
        AMBER,
        WARN_SOFT,
    );
    // Re-enabling in Settings must NOT resurrect the invalidated prior reply.
    assert_eq!(h.press(0, ESC, Some(&mut link)), State::Ready);
    h.enable_ai_via_settings(&mut link);
    assert_eq!(h.press(LALT, KEY_A, Some(&mut link)), State::Ready);
    assert_glyph_text(&h.frame, ANSWER_X, ANSWER_Y, "Ready for a local question.", INK, NIGHT);

    h.retire();
}

#[test]
fn overlay_preserves_notes_edits_blocks_click_through_and_avoids_modal_conflicts() {
    let mut h = Harness::boot();
    let mut link = FakeLink::healthy();
    assert_eq!(h.step(20, Some(&mut link)), State::Ready);
    h.enable_ai_via_settings(&mut link);

    // Open Notes and type an unsaved draft.
    assert_eq!(h.press(LALT, KEY_2, Some(&mut link)), State::Ready);
    assert_eq!(h.session.focus(), Some(App::Notes));
    h.type_text("Private note", Some(&mut link));
    let notes = App::Notes.client();
    let (nx, ny) = (notes.x as usize, notes.y as usize);
    // Caret sits at column 12 (nx + 67 + 12*8), overlapping the trailing blank pixel of 'e'.
    assert_glyph_text(&h.frame, nx + 68, ny + 98, "Private not", INK, RAIL);
    assert_eq!(px(&h.frame, nx + 67 + 12 * GLYPH_W, ny + 98), ACCENT.to_pixel(FORMAT));

    // Toggle Local AI overlay over Notes.
    assert_eq!(h.press(LALT, KEY_A, Some(&mut link)), State::Ready);
    assert_eq!(h.session.focus(), Some(App::Notes));

    // Clicking desktop tabs, Close button, or Notes interior must NOT click through.
    assert_eq!(h.click(230, 33, Some(&mut link)), State::Ready);
    assert_eq!(h.click(1030, H as i32 - 23, Some(&mut link)), State::Ready);
    assert_eq!(h.click(nx as i32 + 80, ny as i32 + 100, Some(&mut link)), State::Ready);
    assert_eq!(h.session.focus(), Some(App::Notes));

    // Desktop shortcuts while overlay is open must NOT switch apps or start modals.
    assert_eq!(h.press(LCTRL, KEY_Q, Some(&mut link)), State::Ready);
    assert_eq!(h.press(LCTRL, KEY_W, Some(&mut link)), State::Ready);
    assert_eq!(h.press(LCTRL, KEY_S, Some(&mut link)), State::Ready);
    assert_eq!(h.press(LALT, KEY_1, Some(&mut link)), State::Ready);
    assert_eq!(h.session.focus(), Some(App::Notes));

    // Share only the typed question; never expose Notes text.
    h.type_text("Hello AI", Some(&mut link));
    assert_eq!(h.press(0, ENTER, Some(&mut link)), State::Ready);
    assert_eq!(h.step(20, Some(&mut link)), State::Ready);
    assert_eq!(link.submitted.len(), 1);
    assert_eq!(link.submitted[0].1, "Hello AI");
    assert!(!link.submitted[0].1.contains("Private"));
    let id = link.submitted[0].0;
    link.push_reply(id, Ok("Reply OK"));
    assert_eq!(h.step(20, Some(&mut link)), State::Ready);
    assert_glyph_text(&h.frame, ANSWER_X, ANSWER_Y, "Reply OK", INK, NIGHT);

    // Esc followed by a trailing key in the same batch must NOT type through into Notes.
    h.input.press_key(0, ESC);
    h.input.press_ascii(b'Z');
    assert_eq!(h.step(20, Some(&mut link)), State::Ready);
    assert_eq!(h.session.focus(), Some(App::Notes));
    assert_glyph_text(&h.frame, nx + 68, ny + 98, "Private not", INK, RAIL);
    assert_eq!(px(&h.frame, nx + 67 + 12 * GLYPH_W, ny + 98), ACCENT.to_pixel(FORMAT));
    // Confirm the cell immediately after "Private note" is untouched RAIL (no leaked 'Z').
    assert_eq!(px(&h.frame, nx + 68 + 12 * GLYPH_W + 4, ny + 98), RAIL.to_pixel(FORMAT));

    // While a Notes Save modal is open, Alt+A must NOT create a modal conflict.
    assert_eq!(h.press(LCTRL, KEY_S, Some(&mut link)), State::Question);
    assert_eq!(h.press(LALT, KEY_A, Some(&mut link)), State::Question);
    h.type_text("mynote", Some(&mut link));
    assert_eq!(h.step(20, Some(&mut link)), State::Question);
    assert_eq!(h.press(LCTRL, ENTER, Some(&mut link)), State::Ready);
    assert_glyph_text(&h.frame, 20, H - 27, "Saved in session memory.", MINT, SIDE);

    // Files still works cleanly and lists the newly saved note.
    assert_eq!(h.press(LALT, KEY_1, Some(&mut link)), State::Ready);
    assert_eq!(h.session.focus(), Some(App::Files));
    let files = App::Files.client();
    let (fx, fy) = (files.x as usize, files.y as usize);
    assert_glyph_text(&h.frame, fx + 172, fy + 58, "NAME  +     3 FILES", MUTED, NIGHT);
    assert_glyph_text(&h.frame, fx + 195, fy + 138, "mynote.txt", INK, NIGHT);

    h.retire();
}

#[test]
fn link_present_but_worker_silent_or_down_stays_honest_and_refuses_consent() {
    let mut h = Harness::boot();
    let mut silent = FakeLink::silent();

    // Link configured, no health packets yet -> footer shows Alt A, worker unavailable.
    assert_eq!(h.step(20, Some(&mut silent)), State::Ready);
    assert_glyph_text(&h.frame, 438, H - 27, "Alt A", INK, ELEVATED);
    assert_eq!(h.press(LALT, KEY_5, Some(&mut silent)), State::Ready);
    assert_eq!(h.press(0, ENTER, Some(&mut silent)), State::Ready);
    assert_glyph_text(&h.frame, 1057, 29, "AI off", SOFT, SIDE);

    assert_eq!(h.press(LALT, KEY_A, Some(&mut silent)), State::Ready);
    assert_glyph_text(
        &h.frame,
        PANEL_X + 784 - 168 + 26,
        PANEL_Y + 29,
        "UNAVAILABLE",
        RED,
        DANGER_SOFT,
    );
    assert_glyph_text(
        &h.frame,
        PANEL_X + 52,
        PANEL_Y + 170,
        "Worker status   /   Unavailable",
        RED,
        NIGHT,
    );

    // Worker reports Down (flags bit 2 = 0): still cannot enable or submit.
    silent.custom_health.push_back(Some(mon1_packet(1, h.now_ms + 20, false)));
    assert_eq!(h.step(20, Some(&mut silent)), State::Ready);
    assert_glyph_text(
        &h.frame,
        PANEL_X + 784 - 168 + 26,
        PANEL_Y + 29,
        "WORKER DOWN",
        RED,
        DANGER_SOFT,
    );
    assert_glyph_text(
        &h.frame,
        PANEL_X + 52,
        PANEL_Y + 170,
        "Worker status   /   Down",
        RED,
        NIGHT,
    );

    h.retire();
}

#[test]
fn virtual_uart_heartbeat_is_expiring_and_cannot_restore_consent() {
    fn pulse(seq:u64,stamp:u64)->[u8;48]{
        let mut msg=[0;48];
        msg[..4].copy_from_slice(b"AIP1");
        msg[4..12].copy_from_slice(&seq.to_le_bytes());
        msg[12..20].copy_from_slice(&stamp.to_le_bytes());
        msg
    }
    for scenario in 0..4 {
        let mut h=Harness::boot();
        let mut link=FakeLink::silent();
        link.custom_health.push_back(Some(pulse(1,20)));
        h.step(20,Some(&mut link));
        h.enable_ai_via_settings(&mut link);
        let mut bad=pulse(2,h.now_ms);
        match scenario {
            0=>bad[47]=1, // reserved bits
            1=>bad=pulse(1,h.now_ms), // replay
            2=>bad=pulse(2,h.now_ms+500), // future
            _=>{} // quiet expiration
        }
        if scenario==3 {
            h.step(1001,Some(&mut link));
        } else {
            link.custom_health.push_back(Some(bad));
            h.step(20,Some(&mut link));
        }
        link.custom_health.push_back(Some(pulse(3,h.now_ms)));
        h.step(20,Some(&mut link));
        h.press(LALT,KEY_A,Some(&mut link));
        h.type_text("still blocked",Some(&mut link));
        h.press(0,ENTER,Some(&mut link));
        h.step(20,Some(&mut link));
        assert!(link.submitted.is_empty());
        h.retire();
    }
}
