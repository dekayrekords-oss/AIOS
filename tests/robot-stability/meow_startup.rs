//! Focused tests for the unified MEOW OS startup desktop (`feature = "startup"`).
//! Exercises production `work_runtime::Session::start` and `work_path::Path::begin`
//! through the audited PS/2 `Handoff` and real pixel transfers (no screenshot files,
//! no synthetic hardware events, no test-only backdoors).
#![forbid(unsafe_code)]

use aios_ps2kbd::{
    Decoder, InputAudit, InputConsumer, InputEvent, InputQueue, MouseButton, MouseDecoder,
    SequencedInput,
};
use aios_text_render::{glyph_or_fallback, PixelFormat, GLYPH_W};
use desktop_apps::{
    app_surface::{
        ACCENT, ACCENT_TEXT, AMBER, DANGER_SOFT, ELEVATED, INK, MINT, MUTED, NIGHT, PANEL, RAIL,
        RED, SELECT, SIDE, SOFT, WARN_SOFT,
    },
    look::Rgb,
    wm::HEAP_PIXELS,
};
use std::collections::BTreeSet;
use work_path::{Drain, Feed, Format, Mode, Output, Path, Reason};
use work_runtime::{Session, State};
use work_shell::{gauges::Counters, App, H, W};

const FORMAT: PixelFormat = PixelFormat::GOP_BGR;
const ESC: u8 = 0x01;
const KEY_1: u8 = 0x02;
const KEY_2: u8 = 0x03;
const KEY_3: u8 = 0x04;
const KEY_4: u8 = 0x05;
const KEY_5: u8 = 0x06;
const TAB: u8 = 0x0f;
const KEY_Q: u8 = 0x10;
const KEY_W: u8 = 0x11;
const ENTER: u8 = 0x1c;
const LCTRL: u8 = 0x1d;
const KEY_J: u8 = 0x24;
const KEY_K: u8 = 0x25;
const KEY_M: u8 = 0x32;
const LALT: u8 = 0x38;

const CARD_X: usize = (W - 628) / 2;
const CARD_Y: usize = (H - 286) / 2 - 5;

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

    fn mouse_packet(&mut self, dx: i32, dy_screen: i32, pressed: bool) {
        let dy = -dy_screen;
        assert!((-255..=255).contains(&dx) && (-255..=255).contains(&dy));
        let header = 8
            | u8::from(pressed)
            | u8::from(dx < 0) * 16
            | u8::from(dy < 0) * 32;
        for byte in [header, dx as u8, dy as u8] {
            if let Some(packet) = self.mouse.push(byte) {
                assert_eq!(packet.buttons & !1, 0);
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
        assert_eq!(session.frames(), 0);
        assert_eq!(session.focus(), Some(App::Files));
        assert_eq!(session.state(), State::Ready);
        assert_eq!(session.stopped(), None);
        assert_eq!(session.project_version(), None);
        assert_eq!(session.occupied().unwrap().0, 1);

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

    fn send_batch(&mut self) -> State {
        self.now_ms += 10;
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

    fn press(&mut self, modifier: u8, scancode: u8) -> State {
        self.input.press_key(modifier, scancode);
        self.send_batch()
    }

    fn empty_drain(&mut self) -> State {
        self.now_ms += 10;
        let audit = self.input.audit();
        let frame = &mut self.frame;
        self.session
            .turn(self.now_ms, &[], audit, |buf| {
                frame.clear();
                frame.extend_from_slice(buf);
                buf.len()
            })
            .unwrap()
    }

    fn move_pointer(&mut self, x: i32, y: i32, held: bool) {
        while self.input.position() != (x, y) {
            let (cx, cy) = self.input.position();
            self.input
                .mouse_packet((x - cx).clamp(-115, 115), (y - cy).clamp(-115, 115), held);
            self.send_batch();
        }
    }

    fn click(&mut self, x: i32, y: i32) -> State {
        self.move_pointer(x, y, false);
        self.input.mouse_packet(0, 0, true);
        self.send_batch();
        self.input.mouse_packet(0, 0, false);
        self.send_batch()
    }

    fn measure(&mut self, counters: Counters) -> bool {
        let frame = &mut self.frame;
        self.session
            .measure(Some(counters), |buf| {
                frame.clear();
                frame.extend_from_slice(buf);
                buf.len()
            })
            .unwrap()
    }

    fn retire(self) {
        self.session.retire();
    }
}

struct Display {
    mode: Mode,
    pixels: Vec<u32>,
}

impl Display {
    fn new() -> Self {
        let mode = Mode {
            width: W,
            height: H,
            stride: W,
            bytes: W * H * 4,
            identity: 0x1000_0000,
            format: Format::Bgr,
        };
        Self {
            mode,
            pixels: vec![0; W * H],
        }
    }
}

impl Output for Display {
    fn mode(&self) -> Option<Mode> {
        Some(self.mode)
    }

    fn write(&mut self, expected: Mode, x: usize, y: usize, words: &[u32]) -> usize {
        if expected != self.mode || y >= self.mode.height || x + words.len() > self.mode.width {
            return 0;
        }
        let start = y * self.mode.stride + x;
        self.pixels[start..start + words.len()].copy_from_slice(words);
        words.len()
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

fn column_sample(frame: &[u32], x: usize, y0: usize, y1: usize) -> Vec<u32> {
    (y0..y1).step_by(8).map(|y| px(frame, x, y)).collect()
}

fn assert_wallpaper_visible(sample: &[u32]) {
    let night_px = NIGHT.to_pixel(FORMAT);
    let unique: BTreeSet<u32> = sample.iter().copied().collect();
    assert!(
        unique.len() >= 10,
        "expected multi-tone dawn landscape wallpaper, got only {} distinct colors",
        unique.len()
    );
    assert!(
        sample.iter().any(|&p| p != 0 && p != night_px),
        "wallpaper sample must not be blank or solid NIGHT"
    );
}

#[test]
fn startup_first_frame_shows_desktop_cat_tabs_focused_files_listing_and_limits() {
    assert_eq!((W, H), (1280, 800));
    let mut h = Harness::boot();

    // Top rail: MEOW cat emblem + MEOW OS brand.
    assert_eq!(px(&h.frame, 24 + 8, 25 + 11), ACCENT.to_pixel(FORMAT));
    assert_eq!(px(&h.frame, 24 + 4, 25 + 7), ELEVATED.to_pixel(FORMAT));
    assert_eq!(
        px(&h.frame, 24 + 6, 25 + 7),
        Rgb::rgb(37, 44, 56).to_pixel(FORMAT)
    );
    assert_glyph_text(&h.frame, 47, 29, "MEOW", INK, RAIL);
    assert_glyph_text(&h.frame, 83, 29, "OS", ACCENT_TEXT, RAIL);

    // Five app tabs with Alt 1..5 and focused Files.
    let tabs = [
        ("Files", "Alt 1", true),
        ("Notes", "Alt 2", false),
        ("Canvas", "Alt 3", false),
        ("Monitor", "Alt 4", false),
        ("Settings", "Alt 5", false),
    ];
    for (i, (title, shortcut, focused)) in tabs.into_iter().enumerate() {
        let tx = 144 + i * 178;
        let tile_bg = if focused { ELEVATED } else { RAIL };
        let key_bg = if focused { SELECT } else { SIDE };
        let key_fg = if focused { ACCENT_TEXT } else { SOFT };
        assert_glyph_text(&h.frame, tx + 40, 17, title, INK, tile_bg);
        assert_glyph_text(&h.frame, tx + 122, 17, shortcut, key_fg, key_bg);
        if focused {
            assert_glyph_text(&h.frame, tx + 40, 35, "Focused", ACCENT_TEXT, tile_bg);
        } else {
            assert_glyph_text(&h.frame, tx + 40, 35, "Launch", MUTED, tile_bg);
        }
    }

    // Real AI off pill + startup 160px memory-session indicator in top rail.
    assert_glyph_text(&h.frame, 1057, 29, "AI off", SOFT, SIDE);
    assert_glyph_text(&h.frame, 1128, 19, "MEMORY SESSION", AMBER, WARN_SOFT);
    assert_glyph_text(&h.frame, 1128, 37, "No disk save", INK, WARN_SOFT);

    // Bottom footer: original hints/buttons + startup 160px Console switch hint.
    assert_glyph_text(&h.frame, 26, H - 27, "Alt 1-5", INK, ELEVATED);
    assert_glyph_text(&h.frame, 230, H - 27, "Alt Tab", INK, ELEVATED);
    assert_glyph_text(&h.frame, 878, H - 27, "Hide", INK, ELEVATED);
    assert_glyph_text(&h.frame, 1034, H - 27, "Close", RED, DANGER_SOFT);
    assert_glyph_text(&h.frame, 1124, H - 36, "Ctrl Q", INK, ELEVATED);
    assert_glyph_text(&h.frame, 1182, H - 36, "Leave desk", SOFT, RAIL);
    assert_glyph_text(&h.frame, 1120, H - 19, "Switch to Console", MUTED, RAIL);

    // Focused Files window: preauthorized local memory directory & seeded entries.
    let files_client = App::Files.client();
    let (fx, fy, fh) = (
        files_client.x as usize,
        files_client.y as usize,
        files_client.h as usize,
    );
    assert_glyph_text(&h.frame, fx + 172, fy + 19, "Places  /  Projects", INK, RAIL);
    assert_glyph_text(&h.frame, fx + 38, fy + 86, "Projects", ACCENT_TEXT, SELECT);
    assert_glyph_text(&h.frame, fx + 172, fy + 58, "NAME  +     2 FILES", MUTED, NIGHT);
    assert_glyph_text(&h.frame, fx + 195, fy + 86, "Field-notes.txt", INK, SELECT);
    assert_glyph_text(&h.frame, fx + 195, fy + 112, "Guide.txt", INK, NIGHT);
    assert_glyph_text(
        &h.frame,
        fx + 16,
        fy + fh - 35,
        "Local memory   /   Unsaved on disk",
        SOFT,
        RAIL,
    );

    // Unobstructed dawn landscape terrain visible alongside Files.
    assert_wallpaper_visible(&column_sample(&h.frame, 1040, 80, 740));

    // Verify Files is already inside Projects without having opened or auto-confirmed any file.
    assert_eq!(h.press(0, ENTER), State::Question);
    assert_glyph_text(&h.frame, CARD_X + 36, CARD_Y + 30, "MEOW OS     /     SESSION MEMORY", MINT, PANEL);
    assert_glyph_text(&h.frame, CARD_X + 52, CARD_Y + 148, "Projects  /  Field-notes.txt", INK, NIGHT);
    assert_eq!(h.press(0, ESC), State::Ready);
    assert_eq!(h.session.focus(), Some(App::Files));
    assert_eq!(h.session.occupied().unwrap().0, 1);

    assert_eq!(h.press(0, KEY_J), State::Ready);
    assert_eq!(h.press(0, ENTER), State::Question);
    assert_glyph_text(&h.frame, CARD_X + 52, CARD_Y + 148, "Projects  /  Guide.txt", INK, NIGHT);
    assert_eq!(h.press(0, ESC), State::Ready);
    assert_eq!(h.session.focus(), Some(App::Files));

    h.retire();
}

#[test]
fn startup_keyboard_launch_focus_and_explicit_file_open_preserve_confirmation() {
    let mut h = Harness::boot();

    // Alt 2..5 launch and focus all remaining apps; Alt Tab rotates focus.
    assert_eq!(h.press(LALT, KEY_2), State::Ready);
    assert_eq!(h.session.focus(), Some(App::Notes));
    assert_eq!(h.session.occupied().unwrap().0, 2);

    assert_eq!(h.press(LALT, TAB), State::Ready);
    assert_eq!(h.session.focus(), Some(App::Files));

    assert_eq!(h.press(LALT, KEY_3), State::Ready);
    assert_eq!(h.session.focus(), Some(App::Canvas));
    assert_eq!(h.press(LALT, KEY_4), State::Ready);
    assert_eq!(h.session.focus(), Some(App::Monitor));
    assert!(h.session.counter_due());
    assert!(h.measure(Counters {
        cpus: 4,
        allocated_pages: 512,
        total_pages: 2048,
        used_bytes: 1_048_576,
        heap_bytes: 8_388_608,
    }));
    let mon = App::Monitor.client();
    assert_glyph_text(
        &h.frame,
        mon.x as usize + mon.w as usize - 207,
        mon.y as usize + 24,
        "MEMORY WORKSPACE",
        MINT,
        SIDE,
    );

    // Settings cannot fabricate AI on without a healthy worker.
    assert_eq!(h.press(LALT, KEY_5), State::Ready);
    assert_eq!(h.session.focus(), Some(App::Settings));
    assert_eq!(h.session.occupied().unwrap().0, 5);
    assert_eq!(h.press(0, ENTER), State::Ready);
    assert_glyph_text(&h.frame, 1057, 29, "AI off", SOFT, SIDE);

    // Close Settings, Monitor, Canvas, then switch to and close blank Notes, returning to Files.
    for _ in 0..3 {
        assert_eq!(h.press(LCTRL, KEY_W), State::Ready);
    }
    assert_eq!(h.session.focus(), Some(App::Files));
    assert_eq!(h.press(LALT, TAB), State::Ready);
    assert_eq!(h.session.focus(), Some(App::Notes));
    assert_eq!(h.press(LCTRL, KEY_W), State::Ready);
    assert_eq!(h.session.focus(), Some(App::Files));
    assert_eq!(h.session.occupied().unwrap().0, 1);

    // Explicit file open still requires a quiet boundary before Ctrl+Enter confirms.
    assert_eq!(h.press(0, KEY_K), State::Ready);
    assert_eq!(h.press(0, ENTER), State::Question);
    assert_eq!(h.press(LCTRL, ENTER), State::Question);
    assert_eq!(h.session.focus(), Some(App::Files));
    assert_eq!(h.empty_drain(), State::Question);
    assert_eq!(h.press(LCTRL, ENTER), State::Ready);
    assert_eq!(h.session.focus(), Some(App::Notes));

    let notes = App::Notes.client();
    let (nx, ny) = (notes.x as usize, notes.y as usize);
    assert_glyph_text(&h.frame, nx + 18, ny + 56, "Field-notes.txt", INK, SIDE);
    assert_glyph_text(&h.frame, nx + 76, ny + 98, "IELD NOTES", INK, RAIL);
    assert_glyph_text(
        &h.frame,
        nx + 68,
        ny + 142,
        "Keep changes in this session only.",
        INK,
        NIGHT,
    );

    // Cleanly close Notes and Files to verify full resource cleanup.
    assert_eq!(h.press(LCTRL, KEY_W), State::Ready);
    assert_eq!(h.session.focus(), Some(App::Files));
    assert_eq!(h.press(LCTRL, KEY_W), State::Ready);
    assert_eq!(h.session.focus(), None);
    assert_eq!(h.session.occupied().unwrap(), (0, 0));

    h.retire();
}

#[test]
fn hide_and_close_last_app_preserve_wallpaper_no_invisible_shortcuts_and_tray_launch() {
    let mut h = Harness::boot();
    let right_wallpaper_before = column_sample(&h.frame, 1040, 80, 740);

    // Hide the only open app (Files) with Alt+M: wallpaper stays uncovered.
    assert_eq!(h.press(LALT, KEY_M), State::Ready);
    assert_eq!(h.session.focus(), None);
    assert_eq!(h.session.occupied().unwrap().0, 1);
    assert_eq!(column_sample(&h.frame, 1040, 80, 740), right_wallpaper_before);
    assert_wallpaper_visible(&column_sample(&h.frame, 220, 120, 520));
    assert_glyph_text(&h.frame, 144 + 40, 35, "Hidden", AMBER, NIGHT);
    assert_glyph_text(&h.frame, 1128, 19, "MEMORY SESSION", AMBER, WARN_SOFT);
    assert_glyph_text(&h.frame, 1120, H - 19, "Switch to Console", MUTED, RAIL);

    // Clicking inside the old welcome ALT 1 shortcut box must NOT launch anything.
    assert_eq!(h.click(250, 380), State::Ready);
    assert_eq!(h.session.focus(), None);

    // Clicking the Files tray tile at its original coordinates restores and focuses Files.
    assert_eq!(h.click(230, 33), State::Ready);
    assert_eq!(h.session.focus(), Some(App::Files));

    // Clicking the footer Close button at its original coordinates closes Files cleanly.
    assert_eq!(h.click(1030, H as i32 - 23), State::Ready);
    assert_eq!(h.session.focus(), None);
    assert_eq!(h.session.occupied().unwrap(), (0, 0));
    assert_wallpaper_visible(&column_sample(&h.frame, 220, 120, 520));

    // Clicking inside the old welcome ALT 2 shortcut box must NOT launch anything.
    assert_eq!(h.click(520, 380), State::Ready);
    assert_eq!(h.session.focus(), None);

    // Clicking the Notes tray tile launches Notes; clicking the original Hide button hides it.
    assert_eq!(h.click(408, 33), State::Ready);
    assert_eq!(h.session.focus(), Some(App::Notes));
    assert_eq!(h.click(880, H as i32 - 23), State::Ready);
    assert_eq!(h.session.focus(), None);

    // Keyboard launch from empty desktop still works.
    assert_eq!(h.press(LALT, KEY_1), State::Ready);
    assert_eq!(h.session.focus(), Some(App::Files));

    h.retire();
}

#[test]
fn startup_work_path_leave_confirmation_and_clean_console_handoff() {
    let mut input = Producer::new();
    let mut display = Display::new();
    let hz = 1_000_000;
    let mut tick = 1_000_000;
    let drain = |audit| Drain {
        feed: Feed::default(),
        audit,
        neutral: true,
    };

    let mut path = Path::begin(drain(input.audit()), &HEAP_PIXELS, hz, tick, &mut display).unwrap();
    assert_eq!(path.frames(), 1);
    assert_eq!(path.focus(), Some(App::Files));
    assert_eq!(path.state(), State::Ready);
    assert_eq!(path.stopped(), None);
    assert_glyph_text(&display.pixels, 1128, 19, "MEMORY SESSION", AMBER, WARN_SOFT);
    assert_glyph_text(&display.pixels, 1120, H - 19, "Switch to Console", MUTED, RAIL);

    // Ctrl+Q asks for explicit confirmation and warns about memory loss + Console switch.
    input.press_key(LCTRL, KEY_Q);
    let (batch, audit) = input.take_batch();
    tick += 10_000;
    assert_eq!(
        path.poll(tick, &batch, drain(audit), &mut display),
        Ok(State::Question)
    );
    assert_glyph_text(
        &display.pixels,
        CARD_X + 36,
        CARD_Y + 101,
        "All files and drawings in session memory will be lost.",
        SOFT,
        PANEL,
    );
    assert_glyph_text(
        &display.pixels,
        CARD_X + 52,
        CARD_Y + 148,
        "Clears temporary workspace and switches to Console.",
        INK,
        NIGHT,
    );
    assert_glyph_text(
        &display.pixels,
        20,
        H - 27,
        "Confirm clears session memory and switches to Console. Esc stays.",
        AMBER,
        SIDE,
    );

    // Ctrl+Enter without a preceding empty drain cannot confirm exit.
    input.press_key(LCTRL, ENTER);
    let (batch, audit) = input.take_batch();
    tick += 10_000;
    assert_eq!(
        path.poll(tick, &batch, drain(audit), &mut display),
        Ok(State::Question)
    );
    assert_eq!(path.stopped(), None);

    // Empty drain then Esc cancels cleanly back to Ready.
    tick += 10_000;
    assert_eq!(
        path.poll(tick, &[], drain(input.audit()), &mut display),
        Ok(State::Question)
    );
    input.press_key(0, ESC);
    let (batch, audit) = input.take_batch();
    tick += 10_000;
    assert_eq!(
        path.poll(tick, &batch, drain(audit), &mut display),
        Ok(State::Ready)
    );
    assert_eq!(path.focus(), Some(App::Files));
    assert_eq!(path.stopped(), None);

    // Explicit Ctrl+Q -> empty drain -> Ctrl+Enter exits cleanly and clears output for Console.
    input.press_key(LCTRL, KEY_Q);
    let (batch, audit) = input.take_batch();
    tick += 10_000;
    assert_eq!(
        path.poll(tick, &batch, drain(audit), &mut display),
        Ok(State::Question)
    );
    tick += 10_000;
    assert_eq!(
        path.poll(tick, &[], drain(input.audit()), &mut display),
        Ok(State::Question)
    );
    input.press_key(LCTRL, ENTER);
    let (batch, audit) = input.take_batch();
    tick += 10_000;
    assert_eq!(
        path.poll(tick, &batch, drain(audit), &mut display),
        Ok(State::Exited)
    );
    assert_eq!(path.stopped(), Some(Reason::Closed));
    assert!(display.pixels.iter().all(|&word| word == 0));
    assert!(path.retire(&mut display));
}
