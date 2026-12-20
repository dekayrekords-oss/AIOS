//! Host tests for the DESKTOP-1 window manager and compositor.
//!
//! `kernel/src/desktop/wm.rs` is pure — no device, no `crate::` item, no global
//! state beyond its own optional one — so it compiles into this host crate
//! through `#[path]` exactly like `graphics/surface.rs`, and the rules the
//! kernel runs are the rules asserted here: frame geometry, z-order, hit
//! testing, damage accounting, clipping, drag-by-title-bar, focus and key
//! routing.

#![cfg(test)]
#![allow(dead_code)]

#[path = "../../kernel/src/desktop/wm.rs"]
pub mod wm;

// Real close paths. The pure siblings are the kernel sources. `compositor`,
// `info`, and `llm_bridge_glue` stand in for kernel services this crate does
// not link. `crate::` paths stay in the kernel text and resolve through
// `desktop_host`, re-exported from the crate root. The guest build still uses
// the real modules.
#[path = "../../kernel/src/desktop/look.rs"]
mod look;
#[path = "../../kernel/src/desktop/launcher.rs"]
mod launcher;
#[path = "../../kernel/src/desktop/termwin.rs"]
mod termwin;
#[path = "../../kernel/src/desktop/topbar.rs"]
mod topbar;
#[path = "../../kernel/src/desktop/sysinfo.rs"]
mod sysinfo;
#[path = "../../kernel/src/desktop/layout.rs"]
mod layout;
#[path = "../../kernel/src/desktop/assistant.rs"]
mod assistant;
#[path = "../../kernel/src/desktop/assistant_window.rs"]
mod assistant_window;
#[path = "../../kernel/src/desktop/session.rs"]
mod session;
#[path = "../../kernel/src/arch/x86_64/serial_rx.rs"]
mod serial_rx;

use std::sync::atomic::{AtomicUsize, Ordering};

use aios_ps2kbd::{Action, Key, KeyEvent, Modifiers};
use aios_text_render::PixelFormat;

use wm::{
    client_rect, title_bar_rect, Compositor, Rect, Rgb, ScreenInfo, Theme, Wallpaper, WinId,
    WindowKind, WmError, BORDER, BUTTON_LEFT, DRAG_MIN_VISIBLE, MAX_DAMAGE_RECTS, MAX_WINDOWS,
    TITLE_BAR_H, TITLE_MAX,
};

const FMT: PixelFormat = PixelFormat::GOP_BGR;

fn screen(w: usize, h: usize) -> ScreenInfo {
    ScreenInfo::new(w, h, FMT)
}

/// One compositor global is shared by this file and by `session`'s and
/// `assistant_window`'s close tests. CI still passes `--test-threads=1`.
fn host_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|poison| poison.into_inner())
}

fn comp(w: usize, h: usize) -> Compositor {
    Compositor::new(screen(w, h)).expect("screen accepted")
}

#[test]
fn failed_or_partial_present_retries_full_damage() {
    let mut c = comp(320, 200);
    assert_eq!(c.compose_and_present(|_, _, _| 0), 0);
    assert_eq!(c.compose_and_present(|report, _, _| {
        assert!(report.full);
        report.pixels - 1
    }), 0);
    assert_eq!(c.compose_and_present(|report, _, _| {
        assert!(report.full);
        report.pixels
    }), 320 * 200);
    assert_eq!(c.compose_and_present(|_, _, _| panic!("no damage to present")), 0);
}

fn key(k: Key, action: Action, alt: bool) -> KeyEvent {
    KeyEvent {
        key: k,
        action,
        mods: Modifiers {
            alt,
            ..Modifiers::default()
        },
        extended: false,
        make: 0,
    }
}

/// The frame a window of `w` x `h` gets at `(x, y)`, and where its client is.
#[test]
fn geometry_is_frame_plus_decoration() {
    let frame = Rect::new(10, 20, 100, 60);
    assert_eq!(
        title_bar_rect(frame),
        Rect::new(11, 21, 98, TITLE_BAR_H as u32),
        "the title bar sits inside the border"
    );
    assert_eq!(
        client_rect(frame),
        Rect::new(11, 41, 98, 60 - 2 * BORDER as u32 - TITLE_BAR_H as u32),
        "the client starts below the title bar, inside the border"
    );
    // A frame one pixel too small has no client at all.
    assert!(client_rect(Rect::new(0, 0, 2, TITLE_BAR_H as u32 + 2 * BORDER as u32)).is_empty());

    // Half-open edges: adjacent rects tile without overlap.
    let a = Rect::new(0, 0, 10, 10);
    assert!(a.contains(0, 0) && a.contains(9, 9));
    assert!(!a.contains(10, 0) && !a.contains(0, 10));
    assert!(a.contains_rect(&Rect::new(2, 2, 4, 4)));
    assert!(!a.contains_rect(&Rect::new(2, 2, 9, 4)));
    assert_eq!(
        a.intersect(&Rect::new(5, 5, 10, 10)),
        Some(Rect::new(5, 5, 5, 5))
    );
    assert_eq!(a.intersect(&Rect::new(20, 20, 4, 4)), None);
    assert_eq!(a.union(&Rect::new(5, 5, 10, 10)), Rect::new(0, 0, 15, 15));
    assert_eq!(
        a.union(&Rect::new(0, 0, 0, 0)),
        a,
        "an empty operand is ignored"
    );
}

#[test]
fn create_window_refuses_bad_geometry_and_caps_the_table() {
    let mut c = comp(640, 480);
    assert_eq!(
        c.create_window("tiny", Rect::new(0, 0, 2, 2)),
        Err(WmError::InvalidRect),
        "a frame with no client area is refused"
    );
    assert_eq!(c.window_count(), 0, "a refusal leaves no window behind");

    // A panel only needs one pixel.
    let panel = c
        .create_window_with("bar", Rect::new(0, 0, 1, 1), WindowKind::Panel)
        .expect("1x1 panel");
    assert_eq!(c.window_kind(panel), Some(WindowKind::Panel));
    assert_eq!(c.window_client_rect(panel), Some(Rect::new(0, 0, 1, 1)));

    // Ids are unique and never reused.
    let a = c.create_window("a", Rect::new(0, 0, 64, 64)).unwrap();
    let b = c.create_window("b", Rect::new(0, 0, 64, 64)).unwrap();
    assert_ne!(a, b);
    assert!(a.is_valid() && !WinId::INVALID.is_valid());
    assert!(c.destroy_window(a));
    let d = c.create_window("d", Rect::new(0, 0, 64, 64)).unwrap();
    assert!(d != a && d != b, "an id is never handed out twice");

    // The table is capped.
    let mut c2 = comp(640, 480);
    for i in 0..MAX_WINDOWS {
        c2.create_window("w", Rect::new(0, 0, 32, 32))
            .unwrap_or_else(|e| panic!("window {i} refused: {e:?}"));
    }
    assert_eq!(
        c2.create_window("one too many", Rect::new(0, 0, 32, 32)),
        Err(WmError::TooManyWindows)
    );

    // An absurd client surface is refused before anything is allocated.
    let mut c3 = comp(640, 480);
    assert_eq!(
        c3.create_window("huge", Rect::new(0, 0, 4000, 4000)),
        Err(WmError::OutOfMemory)
    );
    assert_eq!(c3.window_count(), 0, "a refusal leaves no window behind");

    // A zero-sized or oversized screen is refused outright.
    assert!(matches!(
        Compositor::new(screen(0, 480)),
        Err(WmError::ScreenTooLarge)
    ));
    assert!(matches!(
        Compositor::new(screen(wm::MAX_SCREEN_W + 1, 480)),
        Err(WmError::ScreenTooLarge)
    ));
}

#[test]
fn titles_truncate_on_a_char_boundary() {
    let mut c = comp(320, 240);
    let long = "é".repeat(TITLE_MAX); // 2 bytes each, so this is twice the cap
    let w = c.create_window(&long, Rect::new(0, 0, 200, 100)).unwrap();
    let title = c.window_title(w).unwrap();
    assert!(title.len() <= TITLE_MAX, "title kept {} bytes", title.len());
    assert!(title.chars().all(|ch| ch == 'é'), "no half character");

    assert!(c.set_title(w, "short"));
    assert_eq!(c.window_title(w), Some("short"));
    assert!(!c.set_title(WinId(999), "nope"));
}

#[test]
fn z_order_raise_and_hit_test() {
    let mut c = comp(400, 300);
    let a = c.create_window("a", Rect::new(0, 0, 200, 200)).unwrap();
    let b = c.create_window("b", Rect::new(50, 50, 200, 200)).unwrap();
    let d = c.create_window("d", Rect::new(100, 100, 100, 100)).unwrap();
    assert_eq!(c.z_order(), vec![a, b, d], "newest on top");
    assert_eq!(c.focused(), Some(d), "a new frame takes focus");

    // Overlap resolves to the topmost window.
    assert_eq!(c.window_at(120, 120), Some(d));
    assert_eq!(c.window_at(60, 60), Some(b));
    assert_eq!(c.window_at(10, 10), Some(a));
    assert_eq!(c.window_at(390, 290), None);

    assert!(c.raise(a));
    assert_eq!(c.z_order(), vec![b, d, a]);
    assert_eq!(
        c.window_at(120, 120),
        Some(a),
        "the raised window wins the hit"
    );
    assert_eq!(c.focused(), Some(d), "raise does not move focus");

    assert!(c.focus(b));
    assert_eq!(c.z_order(), vec![d, a, b], "focus raises");
    assert_eq!(c.focused(), Some(b));

    assert!(c.destroy_window(b));
    assert_eq!(c.z_order(), vec![d, a]);
    assert_eq!(c.focused(), Some(a), "focus falls to the topmost frame");
    assert!(c.destroy_window(a));
    assert!(c.destroy_window(d));
    assert_eq!(c.focused(), None, "no windows, no focus");
}

#[test]
fn compose_paints_wallpaper_frames_and_client_pixels() {
    let mut c = comp(320, 240);
    c.set_wallpaper(Wallpaper::Solid(Rgb::rgb(10, 20, 30)));
    let w = c
        .create_window("hello", Rect::new(10, 10, 100, 60))
        .unwrap();
    let theme = Theme::DEFAULT;
    let focused_border = theme.border_focused.to_pixel(FMT);
    let focused_title = theme.title_bg_focused.to_pixel(FMT);
    let client_bg = theme.client_bg.to_pixel(FMT);

    let report = c.compose();
    assert!(report.full, "the first compose is a full repaint");
    assert_eq!(report.rect_count, 1);
    assert_eq!(report.pixels, 320 * 240);

    assert_eq!(
        c.back_buffer_pixel(0, 0),
        Some(Rgb::rgb(10, 20, 30).to_pixel(FMT))
    );
    assert_eq!(
        c.back_buffer_pixel(10, 10),
        Some(focused_border),
        "frame corner is border"
    );
    assert_eq!(
        c.back_buffer_pixel(11, 11),
        Some(focused_title),
        "title bar"
    );
    let client = client_rect(Rect::new(10, 10, 100, 60));
    assert_eq!(
        c.back_buffer_pixel(client.x as usize, client.y as usize),
        Some(client_bg),
        "client starts cleared to the theme background"
    );

    // Drawing into the surface shows up at the client origin, and only there.
    let ink = Rgb::rgb(255, 0, 0).to_pixel(FMT);
    c.with_window_surface(w, |s| {
        assert_eq!((s.width(), s.height()), (98, 38));
        s.fill_rect(0, 0, 4, 4, ink);
    })
    .expect("surface");
    c.damage_window_rect(w, Rect::new(0, 0, 4, 4));
    let report = c.compose();
    assert_eq!(report.rect_count, 1);
    assert_eq!(
        report.pixels, 16,
        "only the damaged client rect is recomposited"
    );
    assert_eq!(
        c.back_buffer_pixel(client.x as usize, client.y as usize),
        Some(ink)
    );
    assert_eq!(
        c.back_buffer_pixel(client.x as usize + 4, client.y as usize),
        Some(client_bg),
        "the fill did not spill"
    );

    // A second window on top covers the first; z-order decides the pixels.
    let top = c.create_window("top", Rect::new(20, 20, 100, 60)).unwrap();
    c.compose();
    assert_eq!(
        c.back_buffer_pixel(20, 20),
        Some(theme.border_focused.to_pixel(FMT))
    );
    assert!(c.destroy_window(top));
    c.compose();
    assert_eq!(c.focused(), Some(w), "focus falls back to the frame below");
    assert_eq!(
        c.back_buffer_pixel(10, 10),
        Some(theme.border_focused.to_pixel(FMT)),
        "and that frame is drawn focused, not unfocused"
    );
}

#[test]
fn off_screen_windows_are_clipped_not_written() {
    let mut c = comp(200, 200);
    let theme = Theme::DEFAULT;
    c.set_wallpaper(Wallpaper::Solid(Rgb::BLACK));
    // Half off the left edge: the visible half must still paint correctly.
    let half = c
        .create_window("half", Rect::new(-50, 10, 100, 60))
        .unwrap();
    c.compose();
    // Entirely off-screen: nothing to paint, nothing to blit.
    let gone = c
        .create_window("gone", Rect::new(-500, -500, 100, 60))
        .unwrap();
    assert_eq!(c.window_client_rect(half).map(|r| r.x), Some(-49));
    assert_eq!(c.window_client_rect(gone).map(|r| r.x), Some(-499));

    let report = c.compose();
    assert_eq!(
        report.rect_count, 1,
        "the fully off-screen window contributes no rect"
    );
    assert_eq!(
        report.rects()[0],
        wm::DamageRect {
            x: 0,
            y: 10,
            w: 50,
            h: 60
        }
    );

    let bar = title_bar_rect(Rect::new(-50, 10, 100, 60));
    assert!(bar.x < 0 && bar.right() > 0);
    assert_eq!(
        c.focused(),
        Some(gone),
        "the newest frame holds focus, off-screen or not"
    );
    assert_eq!(
        c.back_buffer_pixel(0, bar.y as usize),
        Some(theme.title_bg.to_pixel(FMT)),
        "the visible part of an off-screen title bar is painted, unfocused"
    );
    // Every pixel of the back buffer is a legal word and the buffer is intact.
    assert_eq!(c.back_buffer().len(), 200 * 200);
    assert_eq!(c.back_buffer_pixel(200, 0), None);
    assert_eq!(c.back_buffer_pixel(0, 200), None);
}

#[test]
fn damage_is_reported_once_then_cleared() {
    let mut c = comp(300, 200);
    let w = c.create_window("w", Rect::new(10, 10, 80, 60)).unwrap();
    let first = c.compose();
    assert!(!first.is_empty());
    let second = c.compose();
    assert!(second.is_empty(), "compose clears the damage list");
    assert_eq!(second.pixels, 0);

    assert!(c.damage_window(w));
    let third = c.compose();
    assert_eq!(third.rect_count, 1);
    assert_eq!(
        third.rects()[0],
        wm::DamageRect {
            x: 10,
            y: 10,
            w: 80,
            h: 60
        }
    );

    c.damage_all();
    let full = c.compose();
    assert!(full.full && full.rect_count == 1 && full.pixels == 300 * 200);

    assert!(
        !c.damage_window(WinId(4242)),
        "an unknown id damages nothing"
    );
}

#[test]
fn damage_rect_is_clipped_to_the_client_area() {
    let mut c = comp(300, 200);
    let w = c.create_window("w", Rect::new(10, 10, 80, 60)).unwrap();
    c.compose();
    let client = client_rect(Rect::new(10, 10, 80, 60));
    // A rect that runs past the client is clipped, not painted past it.
    c.damage_window_rect(w, Rect::new(client.w as i32 - 4, 0, 40, 40));
    let report = c.compose();
    assert_eq!(report.rect_count, 1);
    let r = report.rects()[0];
    assert_eq!(r.x as i32, client.right() - 4);
    assert_eq!(r.w, 4, "clipped to the client's right edge");

    // A rect entirely outside the client marks nothing.
    c.damage_window_rect(w, Rect::new(1000, 1000, 4, 4));
    assert!(c.compose().is_empty());
    assert!(!c.damage_window_rect(WinId(7), Rect::new(0, 0, 1, 1)));
}

#[test]
fn damage_list_merges_past_the_cap() {
    let mut c = comp(400, 400);
    c.compose();
    for i in 0..(MAX_DAMAGE_RECTS as i32 + 8) {
        c.damage_rect(Rect::new(i * 4, 0, 2, 2));
    }
    let report = c.compose();
    assert_eq!(
        report.rect_count, MAX_DAMAGE_RECTS,
        "the report never exceeds the cap"
    );
    assert!(
        report.dropped_rects > 0,
        "the overflow was merged, and counted"
    );
}

#[test]
fn drag_by_the_title_bar_moves_and_clamps() {
    let mut c = comp(400, 300);
    let w = c.create_window("w", Rect::new(100, 100, 200, 100)).unwrap();
    let bar = title_bar_rect(Rect::new(100, 100, 200, 100));

    // Press inside the title bar starts a drag.
    c.set_pointer(bar.x + 20, bar.y + 5);
    let st = c.handle_pointer(0, 0, BUTTON_LEFT);
    assert_eq!(st.drag, Some(w));
    assert_eq!(st.hover, Some(w));

    // Motion carries the window with the cursor.
    c.handle_pointer(10, 5, BUTTON_LEFT);
    assert_eq!(c.window_rect(w), Some(Rect::new(110, 105, 200, 100)));

    // Release ends it; further motion moves only the cursor.
    let st = c.handle_pointer(0, 0, 0);
    assert_eq!(st.drag, None);
    c.handle_pointer(10, 0, 0);
    assert_eq!(c.window_rect(w), Some(Rect::new(110, 105, 200, 100)));

    // Dragging up cannot hide the title bar off the top.
    c.set_pointer(bar.x + 20, bar.y + 5);
    c.handle_pointer(0, 0, BUTTON_LEFT);
    c.handle_pointer(0, -1000, BUTTON_LEFT);
    assert_eq!(c.window_rect(w).unwrap().y, 0, "clamped to the top edge");

    // Dragging left keeps the grab point under the cursor, so the window stops
    // when the cursor does — and a grab near the right end of the title bar is
    // what actually reaches the DRAG_MIN_VISIBLE clamp.
    c.handle_pointer(-1000, 0, BUTTON_LEFT);
    let frame = c.window_rect(w).unwrap();
    assert!(
        frame.right() >= DRAG_MIN_VISIBLE,
        "window slid off the left edge: right={}",
        frame.right()
    );
    c.handle_pointer(0, 0, 0);
    let frame = c.window_rect(w).unwrap();
    c.set_pointer(frame.right() - 4, frame.y + 5);
    c.handle_pointer(0, 0, BUTTON_LEFT);
    c.handle_pointer(-1000, 0, BUTTON_LEFT);
    assert_eq!(
        c.window_rect(w).unwrap().x,
        -(200 - DRAG_MIN_VISIBLE),
        "clamped so DRAG_MIN_VISIBLE pixels stay reachable"
    );

    // Dragging down cannot push the title bar below the screen.
    c.handle_pointer(0, 1000, BUTTON_LEFT);
    assert_eq!(
        c.window_rect(w).unwrap().y,
        300 - TITLE_BAR_H,
        "clamped so the title bar stays on screen"
    );
}

#[test]
fn press_focuses_and_raises_but_only_the_title_bar_drags() {
    let mut c = comp(400, 300);
    let a = c.create_window("a", Rect::new(0, 0, 200, 200)).unwrap();
    let b = c.create_window("b", Rect::new(150, 150, 200, 200)).unwrap();
    assert_eq!(c.focused(), Some(b));

    // Press in a's client area: focus and raise, but no drag.
    c.set_pointer(50, 100);
    let st = c.handle_pointer(0, 0, BUTTON_LEFT);
    assert_eq!(c.focused(), Some(a));
    assert_eq!(c.z_order(), vec![b, a]);
    assert_eq!(st.drag, None, "the client area does not start a drag");

    // A press on empty desktop changes nothing.
    c.handle_pointer(0, 0, 0);
    c.set_pointer(390, 5);
    let st = c.handle_pointer(0, 0, BUTTON_LEFT);
    assert_eq!(st.hover, None);
    assert_eq!(c.focused(), Some(a), "empty desktop leaves focus alone");

    // Right and middle buttons are tracked and otherwise ignored.
    let st = c.handle_pointer(0, 0, wm::BUTTON_RIGHT | wm::BUTTON_MIDDLE);
    assert_eq!(st.buttons, wm::BUTTON_RIGHT | wm::BUTTON_MIDDLE);
    assert_eq!(c.focused(), Some(a));
    assert_eq!(st.drag, None);
}

#[test]
fn panel_is_never_focused_dragged_or_keyed() {
    let mut c = comp(400, 300);
    let bar = c
        .create_window_with("bar", Rect::new(0, 0, 400, 28), WindowKind::Panel)
        .unwrap();
    let w = c.create_window("w", Rect::new(20, 60, 200, 120)).unwrap();
    assert_eq!(c.focused(), Some(w), "a panel never takes focus");
    assert!(!c.focus(bar), "focusing a panel is refused");
    assert_eq!(c.focused(), Some(w));
    assert_eq!(c.window_client_rect(bar), Some(Rect::new(0, 0, 400, 28)));

    // A press on the panel neither focuses nor drags it.
    c.set_pointer(100, 10);
    let st = c.handle_pointer(0, 0, BUTTON_LEFT);
    assert_eq!(st.hover, Some(bar));
    assert_eq!(st.drag, None);
    assert_eq!(c.focused(), Some(w));
    c.handle_pointer(20, 10, BUTTON_LEFT);
    assert_eq!(
        c.window_rect(bar),
        Some(Rect::new(0, 0, 400, 28)),
        "panels do not move"
    );

    // Keys never reach a panel, even with a handler registered.
    assert!(c.set_key_handler(bar, |_, _| {}));
    let ev = key(Key::A, Action::Press, false);
    assert_eq!(c.handle_key(&ev), Some(w));
    assert_eq!(c.pending_keys(bar), 0);
}

#[test]
fn keys_go_to_the_focused_window_queue() {
    let mut c = comp(400, 300);
    let a = c.create_window("a", Rect::new(0, 0, 100, 100)).unwrap();
    let b = c.create_window("b", Rect::new(0, 0, 100, 100)).unwrap();
    assert_eq!(c.focused(), Some(b));

    assert_eq!(c.handle_key(&key(Key::A, Action::Press, false)), Some(b));
    assert_eq!(c.handle_key(&key(Key::B, Action::Press, false)), Some(b));
    assert_eq!(c.pending_keys(b), 2);
    assert_eq!(c.pending_keys(a), 0, "an unfocused window gets nothing");

    let first = c.poll_key(b).expect("queued");
    assert_eq!(first.key, Key::A);
    assert_eq!(
        c.poll_key_byte(b),
        Some(b'b'),
        "shell_byte translates the next key"
    );
    assert_eq!(c.poll_key(b), None, "the queue is drained");
    assert_eq!(c.dropped_keys(b), 0);

    // Focusing elsewhere redirects the next key.
    c.focus(a);
    assert_eq!(c.handle_key(&key(Key::C, Action::Press, false)), Some(a));
    assert_eq!(c.pending_keys(a), 1);
    assert!(c.clear_keys(a));
    assert_eq!(c.pending_keys(a), 0);

    // With no windows there is nowhere to route.
    let mut empty = comp(100, 100);
    assert_eq!(empty.handle_key(&key(Key::A, Action::Press, false)), None);
}

static HANDLER_CALLS: AtomicUsize = AtomicUsize::new(0);
static HANDLER_LAST: AtomicUsize = AtomicUsize::new(0);

fn counting_handler(win: WinId, ev: &KeyEvent) {
    HANDLER_CALLS.fetch_add(1, Ordering::Relaxed);
    HANDLER_LAST.store(win.raw() as usize, Ordering::Relaxed);
    assert_eq!(ev.key, Key::A);
}

#[test]
fn key_handler_receives_keys_and_the_queue_stays_empty() {
    HANDLER_CALLS.store(0, Ordering::Relaxed);
    let mut c = comp(200, 200);
    let w = c.create_window("w", Rect::new(0, 0, 100, 100)).unwrap();
    assert!(c.set_key_handler(w, counting_handler));
    assert_eq!(c.handle_key(&key(Key::A, Action::Press, false)), Some(w));
    assert_eq!(c.handle_key(&key(Key::A, Action::Repeat, false)), Some(w));
    assert_eq!(HANDLER_CALLS.load(Ordering::Relaxed), 2);
    assert_eq!(HANDLER_LAST.load(Ordering::Relaxed), w.raw() as usize);
    assert_eq!(c.pending_keys(w), 0, "a handler window queues nothing");
    assert_eq!(c.poll_key(w), None);
}

#[test]
fn alt_tab_cycles_focus_and_is_not_delivered() {
    let mut c = comp(300, 300);
    let a = c.create_window("a", Rect::new(0, 0, 100, 100)).unwrap();
    let b = c.create_window("b", Rect::new(0, 0, 100, 100)).unwrap();
    let d = c.create_window("d", Rect::new(0, 0, 100, 100)).unwrap();
    assert_eq!(c.focused(), Some(d));

    let tab = key(Key::Tab, Action::Press, true);
    assert_eq!(
        c.handle_key(&tab),
        Some(a),
        "wraps from the top to the bottom"
    );
    assert_eq!(c.focused(), Some(a));
    assert_eq!(c.handle_key(&tab), Some(b));
    assert_eq!(c.handle_key(&tab), Some(d));
    assert_eq!(c.focused(), Some(d));
    assert_eq!(c.pending_keys(a) + c.pending_keys(b) + c.pending_keys(d), 0);

    // Alt+Tab without Alt is an ordinary key and is delivered.
    let plain_tab = key(Key::Tab, Action::Press, false);
    assert_eq!(c.handle_key(&plain_tab), Some(d));
    assert_eq!(c.pending_keys(d), 1);
}

#[test]
fn cursor_is_painted_and_its_moves_are_damaged() {
    let mut c = comp(200, 200);
    c.set_wallpaper(Wallpaper::Solid(Rgb::BLACK));
    c.set_pointer(50, 50);
    c.compose();
    assert!(!c.cursor_visible(), "hidden until a driver shows it");

    c.set_cursor_visible(true);
    let report = c.compose();
    assert_eq!(
        report.rect_count, 1,
        "showing the cursor damages its sprite rect"
    );
    let fill = Theme::DEFAULT.cursor_fill.to_pixel(FMT);
    let outline = Theme::DEFAULT.cursor_outline.to_pixel(FMT);
    assert_eq!(
        c.back_buffer_pixel(50, 50),
        Some(outline),
        "the tip is outline"
    );
    assert_eq!(c.back_buffer_pixel(51, 52), Some(fill), "the body is fill");
    assert_eq!(c.back_buffer_pixel(60, 60), Some(Rgb::BLACK.to_pixel(FMT)));

    // Moving damages both the old and the new sprite position.
    c.handle_pointer(20, 0, 0);
    let report = c.compose();
    assert_eq!(report.rect_count, 2, "old and new cursor rects");
    assert_eq!(c.back_buffer_pixel(51, 52), Some(Rgb::BLACK.to_pixel(FMT)));
    assert_eq!(c.back_buffer_pixel(71, 52), Some(fill));

    // The pointer is clamped to the screen.
    let st = c.handle_pointer(-1000, -1000, 0);
    assert_eq!((st.x, st.y), (0, 0));
    let st = c.set_pointer(1000, 1000);
    assert_eq!((st.x, st.y), (199, 199));

    c.set_cursor_visible(false);
    c.compose();
    assert_eq!(c.back_buffer_pixel(51, 52), Some(Rgb::BLACK.to_pixel(FMT)));
}

#[test]
fn wallpaper_gradient_runs_top_to_bottom() {
    let mut c = comp(64, 64);
    let top = Rgb::rgb(0, 0, 0);
    let bottom = Rgb::rgb(255, 255, 255);
    c.set_wallpaper(Wallpaper::VerticalGradient { top, bottom });
    c.compose();
    assert_eq!(c.back_buffer_pixel(0, 0), Some(top.to_pixel(FMT)));
    assert_eq!(c.back_buffer_pixel(63, 63), Some(bottom.to_pixel(FMT)));
    let mid = c.back_buffer_pixel(0, 32).unwrap();
    let (r, _, _, _) = FMT.unpack(mid);
    assert!(r > 100 && r < 160, "mid row is interpolated, got {r}");

    c.set_wallpaper(Wallpaper::Checker {
        a: Rgb::rgb(255, 0, 0),
        b: Rgb::rgb(0, 0, 255),
        cell: 4,
    });
    c.compose();
    assert_eq!(
        c.back_buffer_pixel(0, 0),
        Some(Rgb::rgb(255, 0, 0).to_pixel(FMT))
    );
    assert_eq!(
        c.back_buffer_pixel(4, 0),
        Some(Rgb::rgb(0, 0, 255).to_pixel(FMT))
    );
    assert_eq!(
        c.back_buffer_pixel(4, 4),
        Some(Rgb::rgb(255, 0, 0).to_pixel(FMT))
    );
}

static REENTRANT_DRAWS: AtomicUsize = AtomicUsize::new(0);

/// A handler that calls back into the global `wm` — the only way a handler can
/// draw or mark damage. It must not run
/// inside the compositor borrow.
fn reentrant_handler(win: WinId, _ev: &KeyEvent) {
    let marked = wm::damage_window(win);
    let drew = wm::with_window_surface(win, |s| {
        s.fill_rect(0, 0, 2, 2, 0x00FF_00FF);
        true
    })
    .unwrap_or(false);
    if marked && drew {
        REENTRANT_DRAWS.fetch_add(1, Ordering::Relaxed);
    }
    // Composing from inside the handler is legal for the same reason.
    let _ = wm::compose();
}

#[test]
fn title_bar_height_is_a_theme_hook() {
    let mut c = comp(400, 300);
    assert_eq!(c.title_bar_height(), TITLE_BAR_H, "the default");
    assert!(c.set_title_bar_height(32));
    assert_eq!(c.title_bar_height(), 32);
    assert!(!c.set_title_bar_height(0), "zero is refused");
    assert!(
        !c.set_title_bar_height(wm::MAX_TITLE_BAR_H + 1),
        "too tall is refused"
    );
    assert_eq!(c.title_bar_height(), 32, "a refusal changes nothing");

    // The minimum frame height follows the bar: no client pixel, no window.
    assert_eq!(
        c.create_window("t", Rect::new(0, 0, 100, 34)),
        Err(WmError::InvalidRect),
        "a frame that leaves no room under a 32 px bar is refused"
    );
    let w = c.create_window("t", Rect::new(10, 10, 100, 80)).unwrap();
    assert_eq!(
        c.window_client_rect(w),
        Some(Rect::new(11, 11 + 32, 98, 80 - 2 - 32)),
        "the client starts below the taller bar"
    );

    // Painting and hit testing both use it.
    c.set_wallpaper(Wallpaper::Solid(Rgb::BLACK));
    c.compose();
    let theme = Theme::DEFAULT;
    assert_eq!(
        c.back_buffer_pixel(11, 11 + 31),
        Some(theme.title_bg_focused.to_pixel(FMT)),
        "the bar is 32 px tall"
    );
    assert_eq!(
        c.back_buffer_pixel(11, 11 + 32),
        Some(theme.client_bg.to_pixel(FMT)),
        "and the client starts right below it"
    );
    c.set_pointer(20, 11 + 30);
    assert_eq!(
        c.handle_pointer(0, 0, BUTTON_LEFT).drag,
        Some(w),
        "a press near the bottom of the taller bar still drags"
    );
    c.handle_pointer(0, 0, 0);
    c.set_pointer(20, 11 + 33);
    assert_eq!(
        c.handle_pointer(0, 0, BUTTON_LEFT).drag,
        None,
        "a press below it does not"
    );

    // A window's surface is sized at creation, so the height is frozen while
    // any window exists.
    assert!(!c.set_title_bar_height(20), "refused while windows exist");
    assert_eq!(c.title_bar_height(), 32);
    assert!(c.destroy_window(w));
    assert!(c.set_title_bar_height(20));
}

#[test]
fn cursor_sprite_and_hotspot_are_theme_hooks() {
    let mut c = comp(200, 200);
    c.set_wallpaper(Wallpaper::Solid(Rgb::BLACK));
    assert_eq!(c.cursor_sprite(), &wm::CURSOR_SPRITE, "the default arrow");
    assert_eq!(c.cursor_hotspot(), (0, 0));

    let block = [[2u8; wm::CURSOR_W]; wm::CURSOR_H];
    assert!(c.set_cursor_sprite(&block));
    assert!(c.set_cursor_hotspot(6, 9));
    assert_eq!(c.cursor_hotspot(), (6, 9));
    assert!(
        !c.set_cursor_hotspot(-1, 0),
        "outside the sprite is refused"
    );
    assert!(!c.set_cursor_hotspot(0, wm::CURSOR_H as i32));
    assert_eq!(c.cursor_hotspot(), (6, 9), "a refusal changes nothing");

    let mut bad = block;
    bad[0][0] = 3;
    assert!(!c.set_cursor_sprite(&bad), "a value above 2 is refused");
    assert_eq!(c.cursor_sprite()[0][0], 2, "and the sprite is untouched");

    c.set_pointer(50, 50);
    c.set_cursor_visible(true);
    c.compose();
    let fill = Theme::DEFAULT.cursor_fill.to_pixel(FMT);
    let black = Rgb::BLACK.to_pixel(FMT);
    assert_eq!(
        c.back_buffer_pixel(44, 41),
        Some(fill),
        "sprite (0,0) lands at pointer - hotspot"
    );
    assert_eq!(
        c.back_buffer_pixel(54, 58),
        Some(fill),
        "the block's far corner"
    );
    assert_eq!(
        c.back_buffer_pixel(56, 41),
        Some(black),
        "nothing past its right edge (44 + 12)"
    );
    assert_eq!(
        c.back_buffer_pixel(44, 60),
        Some(black),
        "nothing past its bottom edge (41 + 19)"
    );
}

#[test]
fn global_is_single_owner_and_reusable() {
    let lock = host_lock();
    let s = screen(320, 240);
    assert!(wm::init(s).is_ok());
    assert!(wm::is_ready());
    assert!(wm::init(s).is_ok(), "the same screen twice is a no-op");
    assert_eq!(
        wm::init(screen(640, 480)),
        Err(WmError::AlreadyInitialised),
        "a different screen is refused"
    );
    assert_eq!(wm::screen(), Some(s));

    let w = wm::create_window("global", Rect::new(10, 10, 100, 60)).unwrap();
    assert_eq!(wm::window_count(), 1);
    assert_eq!(wm::focused(), Some(w));
    assert_eq!(wm::window_title(w).as_deref(), Some("global"));
    assert!(!wm::compose().is_empty());
    assert!(wm::compose().is_empty());
    assert!(wm::with_back_buffer(|back, scr| back.len() == scr.words()).unwrap());
    assert_eq!(wm::handle_pointer(3, 4, 0).x, 3);

    // A handler may call back into wm:: — the route is decided inside the
    // borrow and the pointer is invoked after it has ended, so the callback's
    // own borrow is unaliased. Before the fix this took a second `&mut` of the
    // same cell; now a re-entrant entry would be refused and counted, so the
    // counter proves the handler really ran outside the borrow.
    let refusals_before = wm::reentrancy_refusals();
    REENTRANT_DRAWS.store(0, Ordering::Relaxed);
    assert!(wm::set_key_handler(w, reentrant_handler));
    assert_eq!(wm::handle_key(&key(Key::A, Action::Press, false)), Some(w));
    assert_eq!(
        REENTRANT_DRAWS.load(Ordering::Relaxed),
        1,
        "the handler's damage and draw both landed"
    );
    assert_eq!(
        wm::reentrancy_refusals(),
        refusals_before,
        "no re-entrant entry was refused"
    );
    assert_eq!(wm::pending_keys(w), 0, "a handler window queues nothing");
    let client = wm::window_client_rect(w).expect("client rect");
    assert_eq!(
        wm::back_buffer_pixel(client.x as usize, client.y as usize),
        Some(0x00FF_00FF),
        "the pixels the handler drew are on screen"
    );

    assert!(wm::destroy_window(w));
    assert_eq!(wm::window_count(), 0);
    drop(lock);
}

// ---------------------------------------------------------------- surfaces

/// A `PixelAllocator` that counts what it hands out and gives back, and refuses
/// once a word budget is spent — the seam the kernel fills with page-allocator
/// frames, exercised here without a device.
struct CountingPixels {
    live: AtomicUsize,
    allocs: AtomicUsize,
    frees: AtomicUsize,
    budget: usize,
}

impl CountingPixels {
    const fn new(budget: usize) -> Self {
        Self {
            live: AtomicUsize::new(0),
            allocs: AtomicUsize::new(0),
            frees: AtomicUsize::new(0),
            budget,
        }
    }

    fn live(&self) -> usize {
        self.live.load(Ordering::Relaxed)
    }
}

impl wm::PixelAllocator for CountingPixels {
    fn alloc(&self, words: usize) -> Option<wm::PixelBuf> {
        if self.live() + words > self.budget {
            return None;
        }
        self.live.fetch_add(words, Ordering::Relaxed);
        self.allocs.fetch_add(1, Ordering::Relaxed);
        wm::HEAP_PIXELS.alloc(words)
    }

    unsafe fn free(&self, buf: wm::PixelBuf) {
        self.live.fetch_sub(buf.words(), Ordering::Relaxed);
        self.frees.fetch_add(1, Ordering::Relaxed);
        wm::HEAP_PIXELS.free(buf);
    }
}

#[test]
fn every_surface_comes_from_the_allocator_and_goes_back() {
    static PIXELS: CountingPixels = CountingPixels::new(4 * 1024 * 1024);
    let mut c = Compositor::new_with(screen(320, 200), &PIXELS).expect("screen accepted");
    let back_words = 320 * 200;
    assert_eq!(
        PIXELS.live(),
        back_words,
        "the back buffer is the allocator's, not the heap's"
    );

    let a = c
        .create_window("a", Rect::new(0, 0, 100, 80))
        .expect("window a");
    let b = c
        .create_window("b", Rect::new(10, 10, 120, 90))
        .expect("window b");
    let both = PIXELS.live();
    assert!(both > back_words, "two client surfaces were allocated");

    assert!(c.destroy_window(a));
    assert!(c.destroy_window(b));
    assert_eq!(
        PIXELS.live(),
        back_words,
        "destroying a window gives its surface back"
    );
    assert_eq!(
        PIXELS.allocs.load(Ordering::Relaxed),
        PIXELS.frees.load(Ordering::Relaxed) + 1,
        "every allocation but the back buffer has been returned"
    );
}

#[test]
fn a_refused_surface_is_out_of_memory_and_leaves_nothing_behind() {
    // Room for the back buffer and one small client, and no more.
    static TIGHT: CountingPixels = CountingPixels::new(320 * 200 + 64 * 64);
    let mut c = Compositor::new_with(screen(320, 200), &TIGHT).expect("screen accepted");
    let before = TIGHT.live();
    let first = c.create_window("fits", Rect::new(0, 0, 64, 64));
    assert!(first.is_ok(), "the surface that fits is created");
    let after_first = TIGHT.live();
    assert!(
        after_first > before,
        "the first client surface was allocated"
    );

    let second = c.create_window("too big", Rect::new(0, 0, 200, 150));
    assert_eq!(
        second,
        Err(WmError::OutOfMemory),
        "a refused surface is a refusal, not a half-made window"
    );
    assert_eq!(
        TIGHT.live(),
        after_first,
        "a refused allocation leaves the allocator exactly as it was"
    );
    assert_eq!(c.window_count(), 1, "and no window is left behind");
}

#[test]
fn a_refused_back_buffer_refuses_the_compositor() {
    static NONE: CountingPixels = CountingPixels::new(0);
    assert_eq!(
        Compositor::new_with(screen(320, 200), &NONE).err(),
        Some(WmError::OutOfMemory),
        "no back buffer, no compositor"
    );
    assert_eq!(NONE.live(), 0, "and nothing was allocated on the way out");
}

// ------------------------------------------------- keyboard path (DESKTOP-2)

#[test]
fn alt_tab_is_the_focus_chord_and_a_plain_tab_is_not() {
    use wm::is_focus_chord;

    assert!(is_focus_chord(&key(Key::Tab, Action::Press, true)));
    assert!(is_focus_chord(&key(Key::Tab, Action::Repeat, true)));
    assert!(
        !is_focus_chord(&key(Key::Tab, Action::Release, true)),
        "a release is not a chord"
    );
    assert!(
        !is_focus_chord(&key(Key::Tab, Action::Press, false)),
        "a plain Tab belongs to the launcher, not the window manager"
    );
    assert!(
        !is_focus_chord(&key(Key::A, Action::Press, true)),
        "Alt with another key is not the chord"
    );
}

#[test]
fn the_focus_chord_cycles_focus_and_is_never_queued() {
    let mut c = comp(320, 200);
    let a = c
        .create_window("a", Rect::new(0, 0, 100, 80))
        .expect("window a");
    let b = c
        .create_window("b", Rect::new(10, 10, 100, 80))
        .expect("window b");
    assert_eq!(c.focused(), Some(b), "the newest frame takes focus");

    c.handle_key(&key(Key::Tab, Action::Press, true));
    assert_eq!(c.focused(), Some(a), "Alt+Tab cycles to the next frame");
    assert_eq!(c.pending_keys(a), 0);
    assert_eq!(
        c.pending_keys(b),
        0,
        "the chord is consumed, never queued for a window"
    );
}

#[test]
fn a_key_that_makes_no_byte_does_not_hide_the_key_behind_it() {
    let mut c = comp(320, 200);
    let w = c
        .create_window("t", Rect::new(0, 0, 100, 80))
        .expect("window");

    // A release makes no byte; a press behind it does. `poll_key_byte` must
    // keep taking events until one yields a byte, or the caller reads an idle
    // keyboard while a real key is still queued.
    c.handle_key(&key(Key::A, Action::Release, false));
    c.handle_key(&key(Key::A, Action::Press, false));
    assert_eq!(c.pending_keys(w), 2);

    assert_eq!(c.poll_key_byte(w), Some(b'a'));
    assert_eq!(
        c.poll_key_byte(w),
        None,
        "and the queue is really empty afterwards"
    );
}

#[test]
fn serial_rx_floating_bus_returns_none_without_reading_data_port() {
    let mut lsr_reads = 0usize;
    let mut rbr_reads = 0usize;
    let polled = serial_rx::poll_byte(
        || {
            lsr_reads += 1;
            serial_rx::LSR_FLOATING
        },
        || {
            rbr_reads += 1;
            0xFF
        },
    );
    assert_eq!(polled, None, "floating COM1 LSR=0xFF must not report a received byte");
    assert_eq!(lsr_reads, 1);
    assert_eq!(rbr_reads, 0, "floating COM1 must not read the unclaimed RBR port");
}

#[test]
fn serial_rx_drains_line_errors_and_preserves_valid_bytes_including_0xff() {
    for lsr in 0u8..=u8::MAX {
        for payload in [0x00u8, b'a', b'\n', 0xFF] {
            let mut lsr_reads = 0usize;
            let mut rbr_reads = 0usize;
            let got = serial_rx::poll_byte(
                || {
                    lsr_reads += 1;
                    lsr
                },
                || {
                    rbr_reads += 1;
                    payload
                },
            );
            assert_eq!(lsr_reads, 1, "lsr={lsr:#04x} must read status once");
            if lsr == serial_rx::LSR_FLOATING || lsr & serial_rx::LSR_DR == 0 {
                assert_eq!(got, None, "lsr={lsr:#04x} payload={payload:#04x}");
                assert_eq!(rbr_reads, 0, "lsr={lsr:#04x} must not touch RBR");
            } else if lsr & serial_rx::LSR_RX_LINE_ERR != 0 {
                assert_eq!(got, None, "errored frame lsr={lsr:#04x} must be dropped");
                assert_eq!(
                    rbr_reads, 1,
                    "errored frame lsr={lsr:#04x} must pop RBR once so DR clears"
                );
            } else {
                assert_eq!(
                    got,
                    Some(payload),
                    "clean frame lsr={lsr:#04x} must deliver payload={payload:#04x}"
                );
                assert_eq!(rbr_reads, 1, "clean frame lsr={lsr:#04x} reads RBR once");
            }
        }
    }
}

#[test]
fn serial_read_byte_routes_through_shared_rx_policy() {
    fn fn_body<'a>(source: &'a str, signature: &str) -> &'a str {
        source
            .split_once(signature)
            .expect("function exists")
            .1
            .split_once("\n}")
            .expect("function closes")
            .0
    }
    fn compact(source: &str) -> String {
        source.chars().filter(|c| !c.is_whitespace()).collect()
    }

    let serial = include_str!("../../kernel/src/arch/x86_64/serial.rs");
    assert!(compact(serial).contains(compact("#[path = \"serial_rx.rs\"] mod serial_rx;").as_str()));
    assert_eq!(
        compact(fn_body(serial, "pub fn read_byte() -> Option<u8> {")),
        compact("serial_rx::poll_byte(read_lsr, || in_u8(COM1))"),
        "serial::read_byte must delegate exclusively to serial_rx::poll_byte"
    );

    let shell = include_str!("../../kernel/src/shell.rs");
    let read_line = fn_body(shell, "fn read_line(buf: &mut [u8; LINE_MAX]) -> usize {");
    let poll_pos = read_line
        .find("keyboard.or_else(|| arch::serial_read_byte())")
        .expect("shell::read_line falls back to arch::serial_read_byte");
    let service_pos = read_line
        .find("crate::input::fb_service();")
        .expect("shell::read_line runs desktop/fb service when idle");
    assert!(poll_pos < service_pos);
}

#[derive(Clone, Copy)]
struct OutByte {
    aux: bool,
    data: u8,
}

fn out_status(front: Option<&OutByte>) -> u8 {
    match front {
        None => 0,
        Some(byte) if byte.aux => aios_ps2kbd::STATUS_OBF | aios_ps2kbd::STATUS_AUX,
        Some(_) => aios_ps2kbd::STATUS_OBF,
    }
}

struct PortScan {
    bytes: std::cell::RefCell<std::collections::VecDeque<OutByte>>,
    data_reads: std::cell::Cell<usize>,
    depth: std::cell::Cell<u32>,
    in_irq: std::cell::Cell<bool>,
    pushed: std::cell::RefCell<Vec<u8>>,
    mouse_ready: bool,
}

impl PortScan {
    fn new(mouse_ready: bool, bytes: &[OutByte]) -> Self {
        Self {
            bytes: std::cell::RefCell::new(bytes.iter().copied().collect()),
            data_reads: std::cell::Cell::new(0),
            depth: std::cell::Cell::new(0),
            in_irq: std::cell::Cell::new(false),
            pushed: std::cell::RefCell::new(Vec::new()),
            mouse_ready,
        }
    }

    fn status(&self) -> u8 {
        let bytes = self.bytes.borrow();
        out_status(bytes.front())
    }

    fn pop_data(&self) -> u8 {
        let aux = self.bytes.borrow().front().map(|byte| byte.aux).unwrap_or(false);
        if self.mouse_ready && aux {
            assert!(
                aios_ps2kbd::aux_port_held(),
                "a live aux byte is read only while the shared owner is held"
            );
            if self.in_irq.get() {
                assert_eq!(self.depth.get(), 0, "IRQ12 already runs with IF clear");
            } else {
                assert_eq!(self.depth.get(), 1, "the shell masks IF before the aux read");
            }
        }
        self.data_reads.set(self.data_reads.get() + 1);
        self.bytes.borrow_mut().pop_front().expect("data byte").data
    }
}

fn scan_port(port: &PortScan, held: &mut u32, queue: &mut aios_ps2kbd::InputQueue) {
    let mut class = aios_ps2kbd::Classifier::new();
    let mut dec = aios_ps2kbd::Decoder::new();
    aios_ps2kbd::scan_controller(
        16,
        port.mouse_ready,
        held,
        &mut class,
        &mut dec,
        queue,
        || port.status(),
        || port.pop_data(),
        || {},
        |byte| port.pushed.borrow_mut().push(byte),
        || {
            port.depth.set(port.depth.get() + 1);
            1
        },
        |flags| {
            assert_eq!(flags, 1);
            port.depth.set(port.depth.get() - 1);
        },
    );
    assert_eq!(port.depth.get(), 0, "IF is restored before the poll returns");
}

fn only_key(queue: &mut aios_ps2kbd::InputQueue) -> aios_ps2kbd::KeyEvent {
    let event = match queue.pop() {
        Some(aios_ps2kbd::InputEvent::Key(event)) => event,
        other => panic!("expected one key, got {other:?}"),
    };
    assert!(queue.pop().is_none(), "the key is the only event");
    event
}

#[test]
fn stuck_aux_byte_is_reclaimed_so_the_keyboard_behind_it_is_read() {
    let port = PortScan::new(
        true,
        &[
            OutByte { aux: true, data: 0x08 },
            OutByte { aux: false, data: 0x1E },
        ],
    );
    let mut held = 0u32;
    let mut queue = aios_ps2kbd::InputQueue::new();
    scan_port(&port, &mut held, &mut queue);
    assert_eq!(held, 1, "the first aux sample is left for IRQ12");
    assert_eq!(port.data_reads.get(), 0);
    assert!(port.pushed.borrow().is_empty());
    assert!(queue.pop().is_none());

    scan_port(&port, &mut held, &mut queue);
    assert_eq!(held, 0);
    assert_eq!(port.pushed.borrow().as_slice(), &[0x08]);
    assert_eq!(port.data_reads.get(), 2, "aux byte, then the keyboard byte");
    let key = only_key(&mut queue);
    assert_eq!(key.key, Key::A);
    assert_eq!(key.action, Action::Press);

    let mut held = 7u32;
    let mut queue = aios_ps2kbd::InputQueue::new();
    // Status 0xFF is an absent controller, not a data byte of 0xFF.
    let mut class = aios_ps2kbd::Classifier::new();
    let mut dec = aios_ps2kbd::Decoder::new();
    let mut reads = 0u32;
    aios_ps2kbd::scan_controller(
        16,
        true,
        &mut held,
        &mut class,
        &mut dec,
        &mut queue,
        || 0xFF,
        || {
            reads += 1;
            0xFF
        },
        || {},
        |_| panic!("absent status must not publish"),
        || 1,
        |_| {},
    );
    assert_eq!(reads, 0);
    assert_eq!(held, 0);
    assert!(queue.pop().is_none());

    let typed = PortScan::new(true, &[OutByte { aux: false, data: 0xFF }]);
    let mut held = 4u32;
    let mut queue = aios_ps2kbd::InputQueue::new();
    scan_port(&typed, &mut held, &mut queue);
    assert_eq!(typed.data_reads.get(), 1, "a real 0xFF data byte is consumed");
    assert!(typed.pushed.borrow().is_empty());
    assert_eq!(held, 0);
    assert!(queue.pop().is_none(), "the decoder rejects a bare 0xFF scan byte");

    let early = PortScan::new(
        false,
        &[
            OutByte { aux: true, data: 0x08 },
            OutByte { aux: false, data: 0x1E },
        ],
    );
    let mut held = 3u32;
    let mut queue = aios_ps2kbd::InputQueue::new();
    scan_port(&early, &mut held, &mut queue);
    assert_eq!(early.data_reads.get(), 2);
    assert!(early.pushed.borrow().is_empty(), "no mouse IRQ means no aux hold");
    assert_eq!(held, 0);
    let key = only_key(&mut queue);
    assert_eq!(key.key, Key::A);

    let burst = PortScan::new(
        true,
        &[
            OutByte { aux: true, data: 0x08 },
            OutByte { aux: true, data: 0x09 },
            OutByte { aux: false, data: 0x1E },
        ],
    );
    let mut held = 0u32;
    let mut queue = aios_ps2kbd::InputQueue::new();
    scan_port(&burst, &mut held, &mut queue);
    scan_port(&burst, &mut held, &mut queue);
    assert_eq!(burst.pushed.borrow().as_slice(), &[0x08]);
    assert_eq!(burst.data_reads.get(), 1, "one poll reclaims one aux byte");
    assert_eq!(held, 1);
    assert!(queue.pop().is_none());
    scan_port(&burst, &mut held, &mut queue);
    assert_eq!(burst.pushed.borrow().as_slice(), &[0x08, 0x09]);
    let key = only_key(&mut queue);
    assert_eq!(key.key, Key::A);
}

#[test]
fn irq_between_polls_leaves_the_keyboard_byte_for_the_shell() {
    let port = PortScan::new(
        true,
        &[
            OutByte { aux: true, data: 0x08 },
            OutByte { aux: false, data: 0x1E },
        ],
    );
    let mut held = 0u32;
    let mut queue = aios_ps2kbd::InputQueue::new();
    scan_port(&port, &mut held, &mut queue);
    assert_eq!(held, 1);

    port.in_irq.set(true);
    let took = aios_ps2kbd::take_aux_irq(|| port.status(), || port.pop_data(), |byte| {
        port.pushed.borrow_mut().push(byte)
    });
    port.in_irq.set(false);
    assert!(took);
    assert_eq!(port.pushed.borrow().as_slice(), &[0x08]);

    let before = port.pushed.borrow().len();
    scan_port(&port, &mut held, &mut queue);
    assert_eq!(port.pushed.borrow().len(), before, "the shell does not publish it again");
    assert_eq!(held, 0);
    let key = only_key(&mut queue);
    assert_eq!(key.key, Key::A);
    assert_eq!(key.action, Action::Press);
}

#[test]
fn stale_aux_sample_does_not_publish_the_keyboard_byte() {
    let port = PortScan::new(
        true,
        &[
            OutByte { aux: true, data: 0x08 },
            OutByte { aux: false, data: 0x1E },
        ],
    );
    let mut held = 0u32;
    let mut queue = aios_ps2kbd::InputQueue::new();
    scan_port(&port, &mut held, &mut queue);
    assert_eq!(held, 1);
    assert_eq!(port.data_reads.get(), 0);

    let inject = std::cell::Cell::new(true);
    let mut class = aios_ps2kbd::Classifier::new();
    let mut dec = aios_ps2kbd::Decoder::new();
    aios_ps2kbd::scan_controller(
        16,
        true,
        &mut held,
        &mut class,
        &mut dec,
        &mut queue,
        || {
            if inject.get() && !port.in_irq.get() && !aios_ps2kbd::aux_port_held() {
                inject.set(false);
                let stale = port.status();
                port.in_irq.set(true);
                let took = aios_ps2kbd::take_aux_irq(
                    || port.status(),
                    || port.pop_data(),
                    |byte| port.pushed.borrow_mut().push(byte),
                );
                port.in_irq.set(false);
                assert!(took, "the other CPU took the aux byte the shell had sampled");
                return stale;
            }
            if aios_ps2kbd::aux_port_held() && !port.in_irq.get() {
                assert_eq!(port.depth.get(), 1, "the recheck runs with IF clear");
            }
            port.status()
        },
        || port.pop_data(),
        || {},
        |_| panic!("the keyboard byte behind a stolen aux byte is not aux traffic"),
        || {
            port.depth.set(port.depth.get() + 1);
            1
        },
        |flags| {
            assert_eq!(flags, 1);
            port.depth.set(port.depth.get() - 1);
        },
    );
    assert_eq!(port.depth.get(), 0);
    assert_eq!(port.pushed.borrow().as_slice(), &[0x08]);
    assert_eq!(held, 0);
    let key = only_key(&mut queue);
    assert_eq!(key.key, Key::A);
    assert_eq!(key.action, Action::Press);
}

#[test]
fn i8042_service_delegates_reclaim_to_the_shared_port_owner() {
    fn body<'a>(source: &'a str, signature: &str) -> &'a str {
        source
            .split_once(signature)
            .unwrap_or_else(|| panic!("missing {signature}"))
            .1
            .split_once("\n}")
            .unwrap_or_else(|| panic!("unclosed {signature}"))
            .0
    }
    fn compact(source: &str) -> String {
        source.chars().filter(|c| !c.is_whitespace()).collect()
    }

    let i8042 = include_str!("../../kernel/src/input/i8042.rs");
    let service = compact(body(i8042, "fn service(d: &mut Driver, budget: u32) {"));
    assert!(service.contains(&compact("scan_controller(")));
    assert!(service.contains(&compact("aux_push,")));
    assert!(service.contains(&compact("mask_for_aux_reclaim")));
    assert!(service.contains(&compact("in_port(STATUS)")));
    assert!(service.contains(&compact("in_port(DATA)")));
    assert!(service.contains(&compact("aux_pop()")));
    assert!(
        !service.contains(&compact("status & STATUS_AUX != 0 && d.mouse_ready")),
        "the keyboard scan no longer stops on a live aux status"
    );

    let irq = compact(body(i8042, "pub fn on_mouse_irq() {"));
    assert!(irq.contains(&compact("take_aux_irq(")));
    assert!(irq.contains(&compact("aux_push")));
    assert!(irq.contains(&compact("in_port(STATUS)")));
    assert!(!irq.contains(&compact("flags_and_cli")));

    let mask = body(i8042, "fn mask_for_aux_reclaim() -> u64 {");
    let restore = body(i8042, "fn restore_after_aux_reclaim(flags: u64) {");
    let port = body(i8042, "fn in_port(port: u16) -> u8 {");
    for (name, text) in [("mask", mask), ("restore", restore), ("in_port", port)] {
        assert!(!text.contains("nomem"), "{name} must stay ordered with the owner");
    }
    assert!(!mask.contains("nostack"), "pushfq uses the stack");
    assert!(!restore.contains("nostack"), "popfq uses the stack");
}

struct SessionCleanup;

impl Drop for SessionCleanup {
    fn drop(&mut self) {
        session::reset_for_test();
        llm_bridge_glue::reset();
    }
}

fn boot_test_session() {
    session::reset_for_test();
    llm_bridge_glue::reset();
    assert!(session::boot(), "host desktop session must boot at 1280x800");
}

fn left_click_at(x: i32, y: i32) {
    wm::set_pointer(x, y);
    wm::handle_pointer(0, 0, BUTTON_LEFT);
    wm::handle_pointer(0, 0, 0);
}

#[test]
fn clicking_a_window_dismisses_launcher_menu_and_delivers_keys_to_focused_window() {
    let lock = host_lock();
    let cleanup = SessionCleanup;
    boot_test_session();

    let term = session::terminal_window();
    let assistant = assistant_window::win().expect("assistant window opens at 1280x800");
    assert_eq!(wm::focused(), Some(term));

    // Open the launcher menu over the top-left of the terminal.
    assert_eq!(session::route_key(b'\t'), None);
    let menu = session::menu_window();
    assert!(menu.is_valid(), "Tab opens the launcher menu");
    assert_eq!(wm::popup_active(menu), Some(true));
    assert_eq!(
        session::route_key(b'x'),
        None,
        "a visible topmost menu owns keyboard bytes"
    );

    // Clicking the exposed terminal raises it over the menu's rectangle; the
    // session tick must tear the occluded menu down so subsequent typing (even
    // digit '1') reaches the terminal instead of being swallowed or closing it.
    left_click_at(600, 200);
    assert_eq!(wm::focused(), Some(term));
    assert_eq!(wm::popup_active(menu), Some(false));
    session::service();
    assert!(!session::menu_window().is_valid());
    assert!(wm::window_rect(menu).is_none());

    assert_eq!(session::route_key(b'h'), Some(b'h'));
    assert_eq!(wm::handle_key(&key(Key::H, Action::Press, false)), Some(term));
    assert_eq!(
        session::route_key(b'1'),
        Some(b'1'),
        "digit '1' must not toggle-close the terminal once the menu was dismissed"
    );
    assert_eq!(
        wm::handle_key(&key(Key::Digit1, Action::Press, false)),
        Some(term)
    );
    assert_eq!(session::terminal_window(), term);
    assert_eq!(session::poll_key(), Some(b'h'));
    assert_eq!(session::poll_key(), Some(b'1'));
    assert_eq!(session::poll_key(), None);

    // Same-drain batch: clicking the assistant window and typing '2' before the
    // next `session::service()` tick must dismiss the menu inside `route_key`
    // and deliver '2' to the newly focused assistant without closing it.
    assert_eq!(session::route_key(b'\t'), None);
    let second_menu = session::menu_window();
    assert!(second_menu.is_valid());
    left_click_at(1100, 200);
    assert_eq!(wm::focused(), Some(assistant));
    assert_eq!(
        session::route_key(b'2'),
        Some(b'2'),
        "digit '2' after focusing Assistant must reach Assistant rather than closing it"
    );
    assert!(!session::menu_window().is_valid());
    assert_eq!(assistant_window::win(), Some(assistant));
    assert_eq!(
        wm::handle_key(&key(Key::Digit2, Action::Press, false)),
        Some(assistant)
    );
    assert_eq!(wm::poll_key_byte(assistant), Some(b'2'));

    drop(cleanup);
    drop(lock);
}

#[test]
fn focus_chord_dismisses_launcher_menu_so_newly_focused_window_receives_keys() {
    let lock = host_lock();
    let cleanup = SessionCleanup;
    boot_test_session();

    let term = session::terminal_window();
    assert_eq!(wm::focused(), Some(term));

    assert_eq!(session::route_key(b'\t'), None);
    let menu = session::menu_window();
    assert!(menu.is_valid());
    assert_eq!(wm::popup_active(menu), Some(true));

    // `Alt+Tab` routes directly to `wm::handle_key`, raising the next frame
    // window above the panel menu. The very next routed key must dismiss the
    // superseded menu and reach the newly focused window.
    let chord = key(Key::Tab, Action::Press, true);
    assert!(wm::is_focus_chord(&chord));
    let next = wm::handle_key(&chord).expect("focus chord focuses next frame");
    assert_ne!(next, term);
    assert_eq!(wm::focused(), Some(next));
    assert_eq!(wm::popup_active(menu), Some(false));

    assert_eq!(session::route_key(b'a'), Some(b'a'));
    assert!(!session::menu_window().is_valid());
    assert!(wm::window_rect(menu).is_none());
    assert_eq!(wm::handle_key(&key(Key::A, Action::Press, false)), Some(next));
    assert_eq!(session::route_key(b'1'), Some(b'1'));
    assert_eq!(
        wm::handle_key(&key(Key::Digit1, Action::Press, false)),
        Some(next)
    );
    assert_eq!(session::terminal_window(), term);
    assert_eq!(wm::poll_key_byte(next), Some(b'a'));
    assert_eq!(wm::poll_key_byte(next), Some(b'1'));

    drop(cleanup);
    drop(lock);
}

#[test]
fn outside_click_on_bar_or_desktop_dismisses_launcher_menu_while_hover_and_inside_click_keep_it() {
    let lock = host_lock();
    let cleanup = SessionCleanup;
    boot_test_session();

    // Close the assistant via the launcher so `(1100, 200)` exposes wallpaper.
    assert_eq!(session::route_key(b'\t'), None);
    assert_eq!(session::route_key(b'2'), None);
    assert!(assistant_window::win().is_none());
    assert_eq!(wm::set_pointer(1100, 200).hover, None);

    // Reopen the launcher menu; mere pointer motion outside it and a left-click
    // inside the menu panel itself must both leave the menu active.
    assert_eq!(session::route_key(b'\t'), None);
    let menu = session::menu_window();
    assert!(menu.is_valid());
    assert_eq!(wm::set_pointer(100, 80).hover, Some(menu));

    wm::set_pointer(600, 200);
    wm::handle_pointer(15, 10, 0);
    wm::set_pointer(1100, 200);
    wm::handle_pointer(-5, 5, 0);
    left_click_at(100, 80);
    session::service();
    assert_eq!(session::menu_window(), menu);
    assert_eq!(wm::popup_active(menu), Some(true));
    assert_eq!(session::route_key(b'x'), None, "active menu still consumes keys");

    // Left-clicking the top bar panel outside the menu dismisses it.
    let bar = session::bar_window();
    assert_eq!(wm::set_pointer(200, 10).hover, Some(bar));
    left_click_at(200, 10);
    session::service();
    assert!(!session::menu_window().is_valid());
    assert_eq!(session::route_key(b'k'), Some(b'k'));

    // Left-clicking empty desktop wallpaper outside the menu also dismisses it.
    assert_eq!(session::route_key(b'\t'), None);
    let third_menu = session::menu_window();
    assert!(third_menu.is_valid());
    left_click_at(1100, 200);
    session::service();
    assert!(!session::menu_window().is_valid());
    assert_eq!(session::route_key(b'm'), Some(b'm'));

    drop(cleanup);
    drop(lock);
}

/// `session` asks the compositor glue to boot and to present. Installing and
/// presenting against the real window manager lets session tests run `boot`.
mod compositor {
    use super::wm;

    pub fn init_from_graphics() -> Result<wm::Startup, &'static str> {
        wm::init_with_ownership(super::screen(1280, 800), &wm::HEAP_PIXELS)
            .map_err(|_| "compositor refused host screen")
    }

    pub fn present() -> usize {
        wm::compose_and_present(|report, _, _| report.pixels)
    }
}

/// The numbers `session` formats into the bar. The close tests do not read them.
mod info {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct WallClock {
        pub hour: u8,
        pub minute: u8,
        pub second: u8,
    }

    pub struct SystemInfo {
        pub uptime_secs: u64,
        pub cpu_online: u32,
        pub cpu_total: u32,
        pub mem_total_kb: u64,
        pub mem_used_kb: u64,
        pub clock: Option<WallClock>,
    }

    pub fn read() -> SystemInfo {
        SystemInfo {
            uptime_secs: 0,
            cpu_online: 0,
            cpu_total: 0,
            mem_total_kb: 0,
            mem_used_kb: 0,
            clock: None,
        }
    }
}

/// Records the transport calls `assistant_window::close` and `open` make.
/// The real glue stays in its own host tests; this crate cannot link it.
mod llm_bridge_glue {
    use std::sync::atomic::{AtomicUsize, Ordering};

    static STARTS: AtomicUsize = AtomicUsize::new(0);
    static STOPS: AtomicUsize = AtomicUsize::new(0);

    pub fn reset() {
        STARTS.store(0, Ordering::SeqCst);
        STOPS.store(0, Ordering::SeqCst);
    }

    pub fn starts() -> usize {
        STARTS.load(Ordering::SeqCst)
    }

    pub fn stops() -> usize {
        STOPS.load(Ordering::SeqCst)
    }

    pub fn start_transport() -> bool {
        STARTS.fetch_add(1, Ordering::SeqCst);
        true
    }

    pub fn stop() {
        STOPS.fetch_add(1, Ordering::SeqCst);
    }

    pub fn submit(_prompt: &str, _req_id: u64) -> bool {
        false
    }

    pub fn failure_reason() -> Option<&'static str> {
        None
    }

    pub fn service<F>(_apply: &mut F) {}
}
