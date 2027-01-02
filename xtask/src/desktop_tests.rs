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

#[path = "filecmd_cat_tests.rs"]
mod filecmd_cat_tests;
#[path = "exfat_path_tests.rs"]
mod exfat_path_tests;

// Real close paths. The pure siblings are the kernel sources. `compositor`,
// `info`, and `llm_bridge_glue` stand in for kernel services this crate does
// not link. `crate::` paths stay in the kernel text and resolve through
// `desktop_host`, re-exported from the crate root. The guest build still uses
// the real modules.
#[path = "input_budget_tests.rs"]
mod input_budget_tests;
#[path = "shell_launch_tests.rs"]
mod shell_launch_tests;

#[path = "../../kernel/src/desktop/look.rs"]
mod look;
#[path = "../../kernel/src/desktop/launcher.rs"]
mod launcher;
#[path = "../../kernel/src/desktop/termwin.rs"]
mod termwin;
#[path = "../../kernel/src/desktop/topbar.rs"]
mod topbar;
#[path = "shell_caps_tests.rs"]
mod shell_caps_tests;
#[path = "vfs_path_tests.rs"]
mod vfs_path_tests;

#[path = "../../kernel/src/hardware/pci_scan.rs"]
mod pci_scan;
#[path = "pci_scan_tests.rs"]
mod pci_scan_tests;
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

#[path = "../../kernel/src/arch/x86_64/serial_probe.rs"]
mod serial_probe;
#[path = "../../kernel/src/spawn_refs.rs"]
mod spawn_refs;
#[path = "filecmd_ls_tests.rs"]
mod filecmd_ls_tests;
#[path = "tier_fallible_tests.rs"]
mod tier_fallible_tests;
#[path = "fatfs_buffer_tests.rs"]
mod fatfs_buffer_tests;
#[path = "fatfs_save_tests.rs"]
mod fatfs_save_tests;
#[path = "fatfs_chain_tests.rs"]
mod fatfs_chain_tests;
#[path = "fatfs_path_tests.rs"]
mod fatfs_path_tests;
#[path = "fatfs_listing_tests.rs"]
mod fatfs_listing_tests;
#[path = "fatfs_cache_tests.rs"]
mod fatfs_cache_tests;

use std::sync::atomic::{AtomicUsize, Ordering};

use aios_ps2kbd::{Action, Key, KeyEvent, Modifiers};
use aios_text_render::PixelFormat;

#[path = "exfat_dev_range_tests.rs"]
mod exfat_dev_range_tests;
#[path = "exfat_cluster_buffer_tests.rs"]
mod exfat_cluster_buffer_tests;
#[path = "exfat_dir_chain_tests.rs"]
mod exfat_dir_chain_tests;
#[path = "exfat_fat_update_tests.rs"]
mod exfat_fat_update_tests;
#[path = "exfat_lookup_entryset_tests.rs"]
mod exfat_lookup_entryset_tests;
#[path = "exfat_cow_overwrite_tests.rs"]
mod exfat_cow_overwrite_tests;
#[path = "exfat_repair_walk_tests.rs"]
mod exfat_repair_walk_tests;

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
fn focus_on_already_topmost_window_damages_and_repaints_its_frame() {
    let mut c = comp(320, 200);
    let theme = Theme::DEFAULT;
    let border = theme.border.to_pixel(FMT);
    let border_focused = theme.border_focused.to_pixel(FMT);
    let title_bg = theme.title_bg.to_pixel(FMT);
    let title_bg_focused = theme.title_bg_focused.to_pixel(FMT);
    assert_ne!(border, border_focused);
    assert_ne!(title_bg, title_bg_focused);

    // Two disjoint framed windows. For `a` at (10, 10, 120, 80), (10, 10) is
    // the top-left border pixel and (12, 12) is title-bar background outside
    // title text (which starts at x=15, y=13). Same for `b` at (160, 10) / (162, 12).
    let a = c.create_window("Alpha", Rect::new(10, 10, 120, 80)).unwrap();
    let b = c.create_window("Beta", Rect::new(160, 10, 120, 80)).unwrap();
    assert_eq!(c.z_order(), vec![a, b]);
    assert_eq!(c.focused(), Some(b));

    // Raise `a` to the top without moving focus: `a` is now topmost but unfocused.
    assert!(c.raise(a));
    assert_eq!(c.z_order(), vec![b, a]);
    assert_eq!(c.focused(), Some(b));
    let initial = c.compose();
    assert!(initial.full);
    assert_eq!(c.back_buffer_pixel(10, 10), Some(border));
    assert_eq!(c.back_buffer_pixel(12, 12), Some(title_bg));
    assert_eq!(c.back_buffer_pixel(160, 10), Some(border_focused));
    assert_eq!(c.back_buffer_pixel(162, 12), Some(title_bg_focused));

    // Direct focus() on already-topmost unfocused `a` must damage and repaint `a`
    // as well as `b`, even though `raise(a)` is a z-order no-op.
    let mut front = c.back_buffer().to_vec();
    assert!(c.focus(a));
    assert_eq!(c.focused(), Some(a));
    assert_eq!(c.z_order(), vec![b, a]);
    let mut rect_count = 0usize;
    let transferred = c.compose_and_present(|report, back, screen| {
        rect_count = report.rect_count;
        let mut total = 0usize;
        for rect in report.rects() {
            for row in 0..rect.h {
                let start = (rect.y + row) * screen.width + rect.x;
                front[start..start + rect.w].copy_from_slice(&back[start..start + rect.w]);
                total += rect.w;
            }
        }
        total
    });
    assert_eq!(
        c.back_buffer_pixel(10, 10),
        Some(border_focused),
        "focusing an already-topmost frame must repaint its border as focused"
    );
    assert_eq!(
        c.back_buffer_pixel(12, 12),
        Some(title_bg_focused),
        "focusing an already-topmost frame must repaint its title bar as focused"
    );
    assert_eq!(
        front[10 * 320 + 10],
        border_focused,
        "presented framebuffer must receive the newly focused frame's border"
    );
    assert_eq!(
        front[12 * 320 + 12],
        title_bg_focused,
        "presented framebuffer must receive the newly focused frame's title bar"
    );
    assert_eq!(c.back_buffer_pixel(160, 10), Some(border));
    assert_eq!(c.back_buffer_pixel(162, 12), Some(title_bg));
    assert_eq!(rect_count, 2, "both old and new focused frames must be damaged");
    assert_eq!(transferred, 2 * 120 * 80);

    // Re-focusing an already-focused topmost window stays a damage no-op.
    assert!(c.focus(a));
    assert!(
        c.compose().is_empty(),
        "re-focusing an already-focused topmost window must not queue damage"
    );

    // Pointer click inside an already-topmost unfocused frame must also repaint it.
    assert!(c.raise(b));
    c.compose();
    assert_eq!(c.z_order(), vec![a, b]);
    assert_eq!(c.focused(), Some(a));
    assert_eq!(c.back_buffer_pixel(160, 10), Some(border));
    c.set_pointer(200, 60);
    c.handle_pointer(0, 0, BUTTON_LEFT);
    assert_eq!(c.focused(), Some(b));
    let report = c.compose();
    assert_eq!(report.rect_count, 2);
    assert_eq!(c.back_buffer_pixel(160, 10), Some(border_focused));
    assert_eq!(c.back_buffer_pixel(162, 12), Some(title_bg_focused));
    assert_eq!(c.back_buffer_pixel(10, 10), Some(border));
    assert_eq!(c.back_buffer_pixel(12, 12), Some(title_bg));
    c.handle_pointer(0, 0, 0);

    // Alt+Tab onto an already-topmost unfocused frame must also repaint it.
    assert!(c.raise(a));
    c.compose();
    assert_eq!(c.z_order(), vec![b, a]);
    assert_eq!(c.focused(), Some(b));
    assert_eq!(c.back_buffer_pixel(10, 10), Some(border));
    assert_eq!(c.handle_key(&key(Key::Tab, Action::Press, true)), Some(a));
    assert_eq!(c.focused(), Some(a));
    let report = c.compose();
    assert_eq!(report.rect_count, 2);
    assert_eq!(c.back_buffer_pixel(10, 10), Some(border_focused));
    assert_eq!(c.back_buffer_pixel(12, 12), Some(title_bg_focused));
    assert_eq!(c.back_buffer_pixel(160, 10), Some(border));
    assert_eq!(c.back_buffer_pixel(162, 12), Some(title_bg));

    // Focusing a non-topmost frame must still deduplicate its frame damage cleanly.
    assert!(c.focus(b));
    let report = c.compose();
    assert_eq!(report.rect_count, 2);
    assert_eq!(report.dropped_rects, 0);
    assert_eq!(c.back_buffer_pixel(160, 10), Some(border_focused));
    assert_eq!(c.back_buffer_pixel(10, 10), Some(border));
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
fn damage_list_evicts_subsumed_and_coalesces_overlapping_rects() {
    let mut c = comp(400, 240);
    let bg = Rgb::rgb(10, 20, 30);
    c.set_wallpaper(Wallpaper::Solid(bg));
    let bg_px = bg.to_pixel(FMT);
    let bar = c
        .create_window_with("Bar", Rect::new(0, 0, 400, 28), WindowKind::Panel)
        .unwrap();
    let term = c
        .create_window("Terminal", Rect::new(10, 40, 200, 120))
        .unwrap();
    c.compose();

    // 1. Subsumed-rect eviction at MAX_DAMAGE_RECTS: fill 31 slots with small
    // client rects inside `term` and slot 31 with `bar`, then damage `term`'s
    // whole frame. Evicting the 31 covered rects avoids hitting the cap and
    // prevents merging `term` with `bar` across untouched wallpaper.
    for i in 0..(MAX_DAMAGE_RECTS as i32 - 1) {
        assert!(c.damage_window_rect(term, Rect::new(i * 4, 0, 2, 2)));
    }
    assert!(c.damage_window(bar));
    assert!(c.damage_window(term));
    let report = c.compose();
    assert_eq!(
        report.rect_count, 2,
        "covering term frame must evict all 31 subsumed client rects instead of overflowing"
    );
    assert_eq!(
        report.dropped_rects, 0,
        "evicting subsumed rects must avoid spurious cap overflow"
    );
    assert_eq!(report.pixels, 400 * 28 + 200 * 120);
    assert_eq!(
        report.rects()[0],
        wm::DamageRect {
            x: 0,
            y: 0,
            w: 400,
            h: 28
        }
    );
    assert_eq!(
        report.rects()[1],
        wm::DamageRect {
            x: 10,
            y: 40,
            w: 200,
            h: 120
        }
    );

    // 2. Window drag burst (matching i8042::drain_input_events before present):
    // 8 small drag steps of (2, 1) with visible cursor inside the title bar
    // must coalesce into 1 bounding rect instead of 11 overlapping rects (7.8x
    // pixel bloat) while repainting exposed wallpaper and moved border cleanly.
    c.set_pointer(50, 50);
    c.set_cursor_visible(true);
    c.compose();
    let st = c.handle_pointer(0, 0, BUTTON_LEFT);
    assert_eq!(st.drag, Some(term));
    c.compose();
    for _ in 0..8 {
        c.handle_pointer(2, 1, BUTTON_LEFT);
    }
    let report = c.compose();
    assert_eq!(
        report.rect_count, 1,
        "overlapping drag and cursor rects must coalesce into one rect"
    );
    assert_eq!(report.dropped_rects, 0);
    assert_eq!(
        report.rects()[0],
        wm::DamageRect {
            x: 10,
            y: 40,
            w: 216,
            h: 128
        }
    );
    assert_eq!(report.pixels, 216 * 128);
    assert_eq!(c.back_buffer_pixel(10, 40), Some(bg_px));
    assert_eq!(
        c.back_buffer_pixel(26, 48),
        Some(Theme::DEFAULT.border_focused.to_pixel(FMT))
    );
    c.handle_pointer(0, 0, 0);
    c.compose();

    // 3. Small overlapping cursor move coalesces old+new sprite rects (456 -> 280 px).
    c.set_pointer(300, 100);
    c.compose();
    c.handle_pointer(2, 1, 0);
    let report = c.compose();
    assert_eq!(report.rect_count, 1);
    assert_eq!(report.pixels, 14 * 20);
    assert_eq!(c.back_buffer_pixel(300, 100), Some(bg_px));
    assert_eq!(
        c.back_buffer_pixel(302, 101),
        Some(Theme::DEFAULT.cursor_outline.to_pixel(FMT))
    );

    // 4. Sparse crossing rects whose union would inflate area (40000 > 1600)
    // must NOT be coalesced.
    c.damage_rect(Rect::new(0, 100, 200, 4));
    c.damage_rect(Rect::new(100, 0, 4, 200));
    let report = c.compose();
    assert_eq!(report.rect_count, 2);
    assert_eq!(report.pixels, 200 * 4 + 4 * 200);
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
fn partial_damage_never_bleeds_title_text_outside_clip() {
    let mut c = comp(320, 200);
    c.set_wallpaper(Wallpaper::Solid(Rgb::rgb(10, 20, 30)));
    let theme = Theme::DEFAULT;
    let title_fg = theme.title_fg.to_pixel(FMT);
    let cursor_outline = theme.cursor_outline.to_pixel(FMT);
    let overlay_px = Rgb::rgb(40, 180, 90).to_pixel(FMT);
    let edit_px = Rgb::rgb(220, 40, 40).to_pixel(FMT);
    assert_ne!(overlay_px, title_fg);
    assert_ne!(cursor_outline, title_fg);

    // Lower framed window at (10, 10, 240, 120): title bar is (11, 11, 238, 20),
    // client is (11, 31, 238, 98). At default TITLE_BAR_H=20, title text renders
    // at scale 2 starting at (15, 13): 'T' (index 0) inks (15, 13) and 'T' in
    // "Tool" (index 9) inks (159, 13).
    let lower = c
        .create_window("Terminal Tool", Rect::new(10, 10, 240, 120))
        .unwrap();
    // Foreground overlay panel (same geometry relationship as the Launcher menu
    // over the Terminal title bar) covers the left half of `lower`'s title bar
    // while leaving `lower`'s lower client area and right title half exposed.
    let overlay = c
        .create_window_with("Launcher", Rect::new(10, 10, 120, 50), WindowKind::Panel)
        .unwrap();
    c.with_window_surface(overlay, |s| {
        s.fill_rect(0, 0, s.width(), s.height(), overlay_px);
    })
    .expect("overlay surface");

    // Park the visible cursor tip on the exposed 'T' of "Tool" before the first
    // full compose so the initial back buffer has clean overlay + cursor pixels.
    c.set_pointer(159, 13);
    c.set_cursor_visible(true);
    let initial = c.compose();
    assert!(initial.full);
    assert_eq!(c.back_buffer_pixel(15, 13), Some(overlay_px));
    assert_eq!(c.back_buffer_pixel(159, 13), Some(cursor_outline));

    // Damage only a 16x16 client-area edit at client (4, 50) -> screen (15, 81),
    // disjoint from both the title bar (y=11..31) and the overlay (y=10..60).
    c.with_window_surface(lower, |s| {
        s.fill_rect(4, 50, 16, 16, edit_px);
    })
    .expect("lower surface");
    assert!(c.damage_window_rect(lower, Rect::new(4, 50, 16, 16)));
    let before: Vec<u32> = c.back_buffer().to_vec();
    let report = c.compose();
    assert_eq!(report.rect_count, 1);
    let dmg = report.rects()[0];
    assert_eq!(
        dmg,
        wm::DamageRect {
            x: 15,
            y: 81,
            w: 16,
            h: 16
        }
    );

    assert_eq!(c.back_buffer_pixel(15, 81), Some(edit_px));
    assert_eq!(
        c.back_buffer_pixel(15, 13),
        Some(overlay_px),
        "partial client damage must not bleed occluded title text onto foreground overlay"
    );
    assert_eq!(
        c.back_buffer_pixel(159, 13),
        Some(cursor_outline),
        "partial client damage must not overwrite cursor resting on the title bar"
    );
    for y in 0..200usize {
        for x in 0..320usize {
            let inside = x >= dmg.x && x < dmg.x + dmg.w && y >= dmg.y && y < dmg.y + dmg.h;
            if !inside {
                assert_eq!(
                    c.back_buffer()[y * 320 + x],
                    before[y * 320 + x],
                    "partial compose modified pixel ({x}, {y}) outside damage rect"
                );
            }
        }
    }

    // End-to-end present check: when the foreground overlay is damaged first
    // (e.g. Launcher menu paint) and the lower client area is damaged second in
    // the same compose_and_present batch, unclipped title text during rect[1]
    // overwrites rect[0] in `back` before `present` blits `rect[0]` to the
    // hardware framebuffer, stamping ghost title text over the live overlay.
    let mut front = c.back_buffer().to_vec();
    assert!(c.damage_window(overlay));
    assert!(c.damage_window_rect(lower, Rect::new(4, 50, 16, 16)));
    let transferred = c.compose_and_present(|report, back, screen| {
        assert_eq!(report.rect_count, 2);
        let mut total = 0usize;
        for rect in report.rects() {
            for row in 0..rect.h {
                let start = (rect.y + row) * screen.width + rect.x;
                front[start..start + rect.w].copy_from_slice(&back[start..start + rect.w]);
                total += rect.w;
            }
        }
        total
    });
    assert_eq!(transferred, 120 * 50 + 16 * 16);
    assert_eq!(
        front[13 * 320 + 15],
        overlay_px,
        "presented framebuffer must not receive ghost title text over foreground overlay"
    );

    // Moving the cursor off the exposed right half of the title bar must restore
    // the exposed title glyph inside the cursor damage rect while keeping the
    // occluded left half of the title bar untouched under the overlay.
    c.set_pointer(260, 150);
    c.compose();
    assert_eq!(
        c.back_buffer_pixel(159, 13),
        Some(title_fg),
        "partial title-bar damage must repaint exposed title glyphs inside the clip"
    );
    assert_eq!(
        c.back_buffer_pixel(15, 13),
        Some(overlay_px),
        "partial damage on the exposed right title half must not bleed over the occluded left half"
    );
    assert_eq!(c.back_buffer_pixel(260, 150), Some(cursor_outline));

    // Destroying the overlay damages its footprint and reveals the covered title text.
    assert!(c.destroy_window(overlay));
    c.compose();
    assert_eq!(
        c.back_buffer_pixel(15, 13),
        Some(title_fg),
        "uncovered title text must repaint once the overlay closes"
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
fn focus_cycle_skips_panels_and_handles_absent_focus() {
    let mut c = comp(320, 240);
    let chord = key(Key::Tab, Action::Press, true);
    assert_eq!(c.focus_successor(None), None);
    assert_eq!(c.handle_key(&chord), None);

    let panel = c.create_window_with("panel", Rect::new(0, 0, 20, 20), WindowKind::Panel)
        .expect("panel");
    assert_eq!(c.focused(), None);
    assert_eq!(c.focus_successor(None), None);
    assert_eq!(c.handle_key(&chord), None);
    assert_eq!(c.pending_keys(panel), 0);

    let a = c.create_window("a", Rect::new(0, 0, 100, 80)).expect("frame a");
    assert_eq!(c.focus_successor(None), Some(a));
    assert_eq!(c.focus_successor(Some(panel)), Some(a));
    assert_eq!(c.handle_key(&chord), Some(a), "a single frame wraps to itself");
    assert_eq!(c.pending_keys(a), 0);

    let between = c.create_window_with("between", Rect::new(0, 0, 20, 20), WindowKind::Panel)
        .expect("middle panel");
    let b = c.create_window("b", Rect::new(0, 0, 100, 80)).expect("frame b");
    let top = c.create_window_with("top", Rect::new(0, 0, 20, 20), WindowKind::Panel)
        .expect("top panel");
    assert_eq!(c.focus_successor(None), Some(b), "absent focus chooses the last frame");
    assert_eq!(c.focus_successor(Some(WinId::INVALID)), Some(b), "unknown focus chooses the last frame");
    assert_eq!(c.focus_successor(Some(between)), Some(b), "a panel is not a focused frame");
    assert_eq!(c.focus_successor(Some(a)), Some(b), "skip the middle panel");
    assert_eq!(c.focus_successor(Some(b)), Some(a), "wrap past the top panel");
    assert_eq!(c.handle_key(&chord), Some(a));
    assert_eq!(c.focused(), Some(a));
    assert_eq!(c.z_order(), [panel, between, b, top, a]);
    assert_eq!(c.handle_key(&chord), Some(b));
    assert_eq!(c.focused(), Some(b));
    assert_eq!(c.z_order(), [panel, between, top, a, b]);
    for id in [panel, a, between, b, top] {
        assert_eq!(c.pending_keys(id), 0, "focus chords must never enter a key queue");
    }
}

#[test]
fn focus_cycle_preserves_full_table_and_key_queues() {
    let mut c = comp(320, 240);
    let mut order = [WinId::INVALID; MAX_WINDOWS];
    let mut frames = [WinId::INVALID; MAX_WINDOWS];
    let mut frame_count = 0;
    let typed = key(Key::A, Action::Press, false);
    for i in 0..MAX_WINDOWS {
        let kind = if i % 3 == 0 { WindowKind::Panel } else { WindowKind::Frame };
        let id = c.create_window_with("slot", Rect::new(0, 0, 100, 80), kind)
            .expect("fill window table");
        order[i] = id;
        if kind == WindowKind::Frame {
            frames[frame_count] = id;
            frame_count += 1;
            assert_eq!(c.handle_key(&typed), Some(id));
        }
    }
    assert_eq!(c.window_count(), MAX_WINDOWS);
    assert_eq!(c.focused(), Some(frames[frame_count - 1]));
    assert_eq!(c.create_window("overflow", Rect::new(0, 0, 100, 80)), Err(WmError::TooManyWindows));
    let chord = key(Key::Tab, Action::Press, true);
    for _ in 0..3 {
        for &next in &frames[..frame_count] {
            assert_eq!(c.handle_key(&chord), Some(next));
            assert_eq!(c.focused(), Some(next));
            let at = order.iter().position(|&id| id == next).expect("live frame");
            order[at..].rotate_left(1);
            assert_eq!(c.z_order().as_slice(), &order);
            assert_eq!(c.window_count(), MAX_WINDOWS, "cycling neither admits nor removes windows");
            for &id in &order {
                let is_frame = c.window_kind(id) == Some(WindowKind::Frame);
                assert_eq!(c.pending_keys(id), usize::from(is_frame), "the chord leaves every queue intact");
                assert!(c.window_client_rect(id).is_some(), "every client remains live");
            }
        }
    }
    assert_eq!(c.create_window("still full", Rect::new(0, 0, 100, 80)), Err(WmError::TooManyWindows));
    for &id in &frames[..frame_count] {
        assert_eq!(c.poll_key(id), Some(typed), "preserve the queued event exactly");
        assert_eq!(c.poll_key(id), None, "no chord was queued");
    }
    assert_eq!(c.window_count(), MAX_WINDOWS);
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
fn serial_probe_detects_present_16550_scratch_roundtrip() {
    use std::cell::Cell;
    // Model a present 16550: LSR is a normal value, SCR round-trips.
    // Non-zero sentinel proves the probe restores the saved SCR value.
    let scr = Cell::new(0x5Bu8);
    let base: u16 = 0x3F8;
    let lsr_port = base + serial_probe::LSR_OFFSET;
    let scr_port = base + serial_probe::SCR_OFFSET;
    let present = serial_probe::probe_present(
        |port| match port {
            p if p == lsr_port => 0x60, // THRE|TEMT, present UART
            p if p == scr_port => scr.get(),
            _ => panic!("unexpected read port {port:#06x}"),
        },
        |port, val| match port {
            p if p == scr_port => scr.set(val),
            _ => panic!("unexpected write port {port:#06x} val={val:#04x}"),
        },
        base,
    );
    assert!(present, "present 16550 with working SCR must be detected");
    assert_eq!(scr.get(), 0x5B, "probe must restore SCR on success");
}

#[test]
fn serial_probe_rejects_floating_bus_all_ff() {
    use std::cell::Cell;
    let writes = Cell::new(0usize);
    let base: u16 = 0x3F8;
    let lsr_port = base + serial_probe::LSR_OFFSET;
    let present = serial_probe::probe_present(
        |port| match port {
            p if p == lsr_port => 0xFF,
            _ => panic!("unexpected read port {port:#06x} on floating bus"),
        },
        |_port, _val| {
            writes.set(writes.get() + 1);
        },
        base,
    );
    assert!(!present, "floating bus 0xFF must be detected absent");
    assert_eq!(writes.get(), 0, "floating 0xFF LSR must not touch SCR");
}

#[test]
fn serial_probe_rejects_scratch_mismatch_and_restores() {
    use std::cell::Cell;
    let base: u16 = 0x3F8;
    let lsr_port = base + serial_probe::LSR_OFFSET;
    let scr_port = base + serial_probe::SCR_OFFSET;
    // Absent/odd port: reads return 0x00, writes ignored (scratch does not round-trip).
    let scr = Cell::new(0x00u8); // stuck value
    let writes: std::cell::RefCell<Vec<(u16, u8)>> = std::cell::RefCell::new(Vec::new());
    let present = serial_probe::probe_present(
        |port| match port {
            p if p == lsr_port => 0x00,
            p if p == scr_port => scr.get(),
            _ => panic!("unexpected read port {port:#06x}"),
        },
        |port, val| match port {
            p if p == scr_port => {
                writes.borrow_mut().push((port, val));
                // do not update scr: simulates no round-trip
            }
            _ => panic!("unexpected write port {port:#06x} val={val:#04x}"),
        },
        base,
    );
    assert!(!present, "scratch register mismatch must be detected absent");
    assert_eq!(
        *writes.borrow(),
        vec![(scr_port, 0x5A), (scr_port, 0x00)],
        "probe writes pattern then restores saved SCR on mismatch"
    );
}

#[test]
fn serial_probe_rejects_scratch_stuck_ff_after_non_ff_lsr() {
    use std::cell::Cell;
    let base: u16 = 0x3F8;
    let lsr_port = base + serial_probe::LSR_OFFSET;
    let scr_port = base + serial_probe::SCR_OFFSET;
    let scr = Cell::new(0xFFu8); // stuck at 0xFF
    let writes: std::cell::RefCell<Vec<(u16, u8)>> = std::cell::RefCell::new(Vec::new());
    let saw_lsr = Cell::new(false);
    let saw_scr = Cell::new(false);
    let present = serial_probe::probe_present(
        |port| match port {
            p if p == lsr_port => { saw_lsr.set(true); 0x60 }
            p if p == scr_port => { saw_scr.set(true); scr.get() }
            _ => panic!("unexpected read port {port:#06x}"),
        },
        |port, val| match port {
            p if p == scr_port => { writes.borrow_mut().push((port, val)); /* stuck */ }
            _ => panic!("unexpected write port {port:#06x} val={val:#04x}"),
        },
        base,
    );
    assert!(saw_lsr.get(), "probe must read LSR");
    assert!(saw_scr.get(), "probe must reach SCR step when LSR is not 0xFF");
    assert!(!present, "SCR that cannot round-trip must be detected absent");
    assert_eq!(
        *writes.borrow(),
        vec![(scr_port, 0x5A), (scr_port, 0xFF)],
        "probe writes pattern then restores saved SCR on stuck-FF mismatch"
    );
}

#[test]
fn serial_probe_state_machine_preserves_preprobe_and_counts_absent_loss() {
    // UNPROBED must not be treated as absent (early boot keeps B74 TX attempt).
    assert!(!serial_probe::port_absent(serial_probe::PORT_UNPROBED));
    assert!(!serial_probe::port_absent(serial_probe::PORT_PRESENT));
    assert!(serial_probe::port_absent(serial_probe::PORT_ABSENT));

    // Real TX-ready decision by probe state.
    // UNPROBED: preserve B74 (THRE bit alone, including floating 0xFF).
    assert!(serial_probe::lsr_tx_ready(serial_probe::LSR_FLOATING, serial_probe::PORT_UNPROBED), "unprobed keeps B74 THRE behavior");
    assert!(serial_probe::lsr_tx_ready(0x60, serial_probe::PORT_UNPROBED), "unprobed THRE ready");
    assert!(!serial_probe::lsr_tx_ready(0x00, serial_probe::PORT_UNPROBED), "unprobed THRE clear not ready");
    // PRESENT: reject floating 0xFF false-ready, accept real THRE.
    assert!(!serial_probe::lsr_tx_ready(serial_probe::LSR_FLOATING, serial_probe::PORT_PRESENT), "present floating 0xFF must not be treated as tx-ready");
    assert!(serial_probe::lsr_tx_ready(0x60, serial_probe::PORT_PRESENT), "present THRE+TEMT is tx-ready");
    assert!(serial_probe::lsr_tx_ready(serial_probe::LSR_THRE, serial_probe::PORT_PRESENT), "present THRE is tx-ready");
    assert!(!serial_probe::lsr_tx_ready(0x00, serial_probe::PORT_PRESENT), "present THRE clear not tx-ready");
    // ABSENT: never ready.
    assert!(!serial_probe::lsr_tx_ready(0x60, serial_probe::PORT_ABSENT), "absent is never tx-ready");
    assert!(!serial_probe::lsr_tx_ready(serial_probe::LSR_FLOATING, serial_probe::PORT_ABSENT), "absent floating is never tx-ready");

    // Absent-loss accounting used by serial::record_absent_loss(): atomic
    // swap(true) on TX_STUCK opens one episode only on the first loss of a run.
    assert!(serial_probe::absent_loss_opens_episode(false), "first absent loss opens an episode");
    assert!(!serial_probe::absent_loss_opens_episode(true), "continued stuck run does not open another episode");
    assert!(!serial_probe::absent_loss_opens_episode(true), "still stuck: no new episode");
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
        compact("if serial_probe::port_absent(SERIAL_PORT.load(Ordering::Relaxed)) { return None; } serial_rx::poll_byte(read_lsr, || in_u8(COM1))"),
        "serial::read_byte must skip port I/O only when COM1 is absent and otherwise delegate to serial_rx::poll_byte"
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
        || panic!("clean PortScan sample must not report an aux wire error"),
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
        || panic!("absent status must not report an aux wire error"),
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
    let took = aios_ps2kbd::take_aux_irq(
        || port.status(),
        || port.pop_data(),
        |byte| port.pushed.borrow_mut().push(byte),
        || panic!("clean aux sample must not report a wire error"),
    );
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
                    || panic!("clean aux sample must not report a wire error"),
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
        || panic!("clean sample must not report an aux wire error"),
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

#[derive(Clone, Copy)]
enum FakeMouseReply {
    Ack,
    AckAndMotion([u8; 2]),
    ErrorByteThenStream(u8),
    TimeoutThenLateStream,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FakeF5Reply {
    Ack,
    /// Aux device never answers `0xF5`, triggering `aux obf timeout` during cleanup.
    Timeout,
    /// Aux device floods `count` non-ACK bytes without `0xFA`.
    NonAckFlood { byte: u8, count: usize },
    /// Controller status floats to `0xFF` while polling for the `0xF5` response.
    FloatingStatus,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CleanupFault {
    None,
    /// Wedge IBF as soon as pre-unmask `prepare_irq12` refuses, so `0xD4` and `0xA7` time out.
    IbfOnEntry,
    /// Wedge IBF after `0xD4 0xF5`, so `0xA7` (`CMD_DISABLE_MOUSE`) times out.
    IbfBeforeDisableMouse,
    /// Wedge IBF after `0xA7`, so `CMD_WRITE_MODE(safe_mode)` times out.
    IbfBeforeWriteSafeMode,
    /// Wedge IBF after writing `safe_mode`, so `CMD_ENABLE_KBD` (`0xAE`) times out.
    IbfBeforeReenableKbd,
    /// Omit the cleanup `CMD_READ_MODE` reply, so cleanup readback hits `obf timeout`.
    ObfTimeoutOnReadback,
    /// Corrupt the restored cleanup command byte (`set_bits`, `clear_bits`).
    UnsafeReadback { set_bits: u8, clear_bits: u8 },
}

#[derive(Clone, Copy)]
struct FakeIoapicGsi12 {
    gate_present: bool,
    lo: u32,
    hi: u32,
    bsp_apic_id: u8,
    route_writes: u32,
    unmask_calls: u32,
    route_leaves_unmasked: bool,
    route_writes_wrong_vector: Option<u8>,
    route_writes_mode_bits: u32,
    unmask_leaves_masked: bool,
    unmask_corrupts_vector: Option<u8>,
    unmask_corrupts_mode_bits: u32,
    remask_clears_mask: bool,
    remask_ignores_write: bool,
    override_refused: bool,
}

impl FakeIoapicGsi12 {
    fn healthy() -> Self {
        Self {
            gate_present: true,
            lo: aios_ps2kbd::IOAPIC_REDIR_MASKED,
            hi: 0,
            bsp_apic_id: 0,
            route_writes: 0,
            unmask_calls: 0,
            route_leaves_unmasked: false,
            route_writes_wrong_vector: None,
            route_writes_mode_bits: 0,
            unmask_leaves_masked: false,
            unmask_corrupts_vector: None,
            unmask_corrupts_mode_bits: 0,
            remask_clears_mask: false,
            remask_ignores_write: false,
            override_refused: false,
        }
    }

    fn wrong_vector() -> Self {
        Self {
            route_writes_wrong_vector: Some(0x00),
            ..Self::healthy()
        }
    }
}

struct FakeI8042State {
    mode: u8,
    pending_cmd: Option<u8>,
    ctrl_out: std::collections::VecDeque<u8>,
    kbd_out: std::collections::VecDeque<u8>,
    aux_out: std::collections::VecDeque<u8>,
    out_latch: Option<OutByte>,
    aux_port_absent: bool,
    forced_mode_set_bits: u8,
    rejected_mode_bits: u8,
    kbd_reply: u8,
    mouse_reply: FakeMouseReply,
    aux_status_err: u8,
    f5_reply: FakeF5Reply,
    f5_status_err: u8,
    cleanup_fault: CleanupFault,
    ioapic: FakeIoapicGsi12,
    in_bring_up: bool,
    irq_mask_depth: u32,
    mask_transitions: u32,
    port_ops_before_unmask: u32,
    port_ops_after_unmask: u32,
    in_aux_phase: bool,
    in_aux_cleanup: bool,
    ibf_stuck: bool,
    status_floating: bool,
    kbd_scanning: bool,
    mouse_streaming: bool,
    mouse_disable_cmds: u32,
    late_aux_countdown: Option<u32>,
    ever_armed_mouse_int: bool,
    ever_asserted_irq12: bool,
}

impl FakeI8042State {
    fn new(mouse_reply: FakeMouseReply, route_ok: bool) -> Self {
        Self {
            // Reset state matching QEMU pckbd.c / PC AT i8042: IRQ1+IRQ12 on, translation off.
            mode: aios_ps2kbd::MODE_KBD_INT | aios_ps2kbd::MODE_MOUSE_INT,
            pending_cmd: None,
            ctrl_out: std::collections::VecDeque::new(),
            kbd_out: std::collections::VecDeque::new(),
            aux_out: std::collections::VecDeque::new(),
            out_latch: None,
            aux_port_absent: false,
            forced_mode_set_bits: 0,
            rejected_mode_bits: 0,
            kbd_reply: aios_ps2kbd::PS2_ACK,
            mouse_reply,
            aux_status_err: 0,
            f5_reply: FakeF5Reply::Ack,
            f5_status_err: 0,
            cleanup_fault: CleanupFault::None,
            ioapic: if route_ok {
                FakeIoapicGsi12::healthy()
            } else {
                FakeIoapicGsi12::wrong_vector()
            },
            in_bring_up: false,
            irq_mask_depth: 0,
            mask_transitions: 0,
            port_ops_before_unmask: 0,
            port_ops_after_unmask: 0,
            in_aux_phase: false,
            in_aux_cleanup: false,
            ibf_stuck: false,
            status_floating: false,
            kbd_scanning: false,
            mouse_streaming: false,
            mouse_disable_cmds: 0,
            late_aux_countdown: None,
            ever_armed_mouse_int: false,
            ever_asserted_irq12: false,
        }
    }

    fn note_bring_up_port_op(&mut self) {
        if !self.in_bring_up {
            return;
        }
        if self.ioapic.unmask_calls == 0 {
            self.port_ops_before_unmask += 1;
        } else {
            self.port_ops_after_unmask += 1;
        }
        assert!(
            aios_ps2kbd::aux_port_held(),
            "every bring-up/cleanup port op must hold the shared A25-367 OWNER"
        );
        assert_eq!(
            self.irq_mask_depth, 1,
            "local interrupts must be masked across every bring-up/cleanup port transaction"
        );
        assert_eq!(
            self.ioapic.unmask_calls, 0,
            "controller port I/O (including AUX cleanup) must never run during or after unmask"
        );
    }

    fn irq12_asserted_now(&self) -> bool {
        self.mode & aios_ps2kbd::MODE_MOUSE_INT != 0
            && matches!(self.out_latch, Some(OutByte { aux: true, .. }))
    }

    fn pump_latch(&mut self) {
        if self.out_latch.is_none() {
            if let Some(byte) = self.ctrl_out.pop_front() {
                self.out_latch = Some(OutByte {
                    aux: false,
                    data: byte,
                });
            } else if self.mode & aios_ps2kbd::MODE_DISABLE_KBD == 0
                && !self.kbd_out.is_empty()
            {
                let byte = self.kbd_out.pop_front().expect("kbd byte");
                self.out_latch = Some(OutByte {
                    aux: false,
                    data: byte,
                });
            } else if self.mode & aios_ps2kbd::MODE_DISABLE_MOUSE == 0
                && !self.aux_out.is_empty()
            {
                let byte = self.aux_out.pop_front().expect("aux byte");
                self.out_latch = Some(OutByte {
                    aux: true,
                    data: byte,
                });
            }
        }
        if self.irq12_asserted_now() {
            self.ever_asserted_irq12 = true;
        }
    }
}

struct FakeI8042 {
    state: std::cell::RefCell<FakeI8042State>,
}

impl FakeI8042 {
    const SPINS: u32 = 16;
    const MOUSE_VECTOR: u8 = 0x43;
    const SAVED_FLAGS: u64 = 0x202;

    fn new(mouse_reply: FakeMouseReply, route_ok: bool) -> Self {
        Self {
            state: std::cell::RefCell::new(FakeI8042State::new(mouse_reply, route_ok)),
        }
    }

    fn mask_irqs(&self) -> u64 {
        assert!(
            !aios_ps2kbd::aux_port_held(),
            "local interrupts must be masked before claiming OWNER"
        );
        let mut s = self.state.borrow_mut();
        assert_eq!(s.irq_mask_depth, 0);
        s.irq_mask_depth = 1;
        s.mask_transitions += 1;
        Self::SAVED_FLAGS
    }

    fn restore_irqs(&self, flags: u64) {
        assert_eq!(flags, Self::SAVED_FLAGS);
        assert!(
            !aios_ps2kbd::aux_port_held(),
            "OWNER must be released before restoring local interrupts"
        );
        let mut s = self.state.borrow_mut();
        assert_eq!(s.irq_mask_depth, 1);
        s.irq_mask_depth = 0;
    }

    fn read_status(&self) -> u8 {
        let mut s = self.state.borrow_mut();
        s.note_bring_up_port_op();
        if s.status_floating {
            return 0xFF;
        }
        if let Some(rem) = s.late_aux_countdown.as_mut() {
            if *rem == 0 {
                s.late_aux_countdown = None;
                // Late ACK + 3-byte packet arriving right after the host's `0xF4` poll window.
                s.mouse_streaming = true;
                s.aux_out.extend([aios_ps2kbd::PS2_ACK, 0x08, 0x04, 0x00]);
                s.pump_latch();
            } else {
                *rem -= 1;
            }
        }
        let mut status = out_status(s.out_latch.as_ref());
        if matches!(s.out_latch, Some(OutByte { aux: true, .. })) {
            status |= if s.in_aux_cleanup {
                s.f5_status_err
            } else {
                s.aux_status_err
            };
        }
        if s.ibf_stuck {
            status |= aios_ps2kbd::STATUS_IBF;
        }
        status
    }

    fn read_data(&self) -> u8 {
        let mut s = self.state.borrow_mut();
        s.note_bring_up_port_op();
        let byte = s
            .out_latch
            .take()
            .expect("i8042 data port read with OBF clear")
            .data;
        s.pump_latch();
        byte
    }

    fn write_cmd(&self, cmd: u8) {
        let mut s = self.state.borrow_mut();
        s.note_bring_up_port_op();
        s.pending_cmd = None;
        match cmd {
            aios_ps2kbd::CMD_DISABLE_KBD => {
                s.mode |= aios_ps2kbd::MODE_DISABLE_KBD;
            }
            aios_ps2kbd::CMD_ENABLE_KBD => {
                let keep_kbd_disabled = matches!(
                    s.cleanup_fault,
                    CleanupFault::UnsafeReadback { set_bits, .. }
                        if s.in_aux_cleanup && set_bits & aios_ps2kbd::MODE_DISABLE_KBD != 0
                );
                if !keep_kbd_disabled {
                    s.mode &= !aios_ps2kbd::MODE_DISABLE_KBD;
                }
                s.pump_latch();
            }
            aios_ps2kbd::CMD_DISABLE_MOUSE => {
                if s.in_aux_phase {
                    s.in_aux_cleanup = true;
                    if s.cleanup_fault == CleanupFault::IbfBeforeWriteSafeMode {
                        s.ibf_stuck = true;
                    }
                }
                s.mode |= aios_ps2kbd::MODE_DISABLE_MOUSE;
            }
            aios_ps2kbd::CMD_ENABLE_MOUSE => {
                s.in_aux_phase = true;
                if !s.aux_port_absent {
                    s.mode &= !aios_ps2kbd::MODE_DISABLE_MOUSE;
                }
                s.pump_latch();
            }
            aios_ps2kbd::CMD_IFACE_TEST => {
                s.ctrl_out.push_back(0x00);
                s.pump_latch();
            }
            aios_ps2kbd::CMD_READ_MODE => {
                if !(s.in_aux_cleanup && s.cleanup_fault == CleanupFault::ObfTimeoutOnReadback) {
                    let mode = s.mode;
                    s.ctrl_out.push_back(mode);
                    s.pump_latch();
                }
            }
            aios_ps2kbd::CMD_WRITE_MODE | aios_ps2kbd::CMD_WRITE_AUX => {
                s.pending_cmd = Some(cmd);
            }
            other => panic!("unexpected i8042 command {other:#04x}"),
        }
    }

    fn write_data(&self, byte: u8) {
        let mut s = self.state.borrow_mut();
        s.note_bring_up_port_op();
        match s.pending_cmd.take() {
            Some(aios_ps2kbd::CMD_WRITE_MODE) => {
                let mut next = (byte | s.forced_mode_set_bits) & !s.rejected_mode_bits;
                if s.aux_port_absent {
                    next |= aios_ps2kbd::MODE_DISABLE_MOUSE;
                }
                if s.in_aux_cleanup {
                    if let CleanupFault::UnsafeReadback {
                        set_bits,
                        clear_bits,
                    } = s.cleanup_fault
                    {
                        next = (next | set_bits) & !clear_bits;
                    }
                    if s.cleanup_fault == CleanupFault::IbfBeforeReenableKbd {
                        s.ibf_stuck = true;
                    }
                }
                s.mode = next;
                if s.mode & aios_ps2kbd::MODE_MOUSE_INT != 0 {
                    s.ever_armed_mouse_int = true;
                }
                s.pump_latch();
            }
            Some(aios_ps2kbd::CMD_WRITE_AUX) => {
                if s.mode & aios_ps2kbd::MODE_DISABLE_MOUSE == 0 {
                    match byte {
                        aios_ps2kbd::MOUSE_ENABLE_SCAN => match s.mouse_reply {
                            FakeMouseReply::Ack => {
                                s.mouse_streaming = true;
                                s.aux_out.push_back(aios_ps2kbd::PS2_ACK);
                            }
                            FakeMouseReply::AckAndMotion([b0, b1]) => {
                                s.mouse_streaming = true;
                                s.aux_out.extend([aios_ps2kbd::PS2_ACK, b0, b1]);
                            }
                            FakeMouseReply::ErrorByteThenStream(err) => {
                                s.mouse_streaming = true;
                                s.aux_out.extend([err, 0x08]);
                            }
                            FakeMouseReply::TimeoutThenLateStream => {
                                // Trigger late aux arrival right after `read_aux_response` exhausts
                                // `Self::SPINS`, before `CMD_DISABLE_MOUSE` inhibits the aux clock.
                                s.late_aux_countdown = Some(Self::SPINS);
                            }
                        },
                        aios_ps2kbd::MOUSE_DISABLE_SCAN => {
                            s.in_aux_cleanup = true;
                            s.mouse_disable_cmds += 1;
                            match s.f5_reply {
                                FakeF5Reply::Ack => {
                                    s.mouse_streaming = false;
                                    s.aux_out.push_back(aios_ps2kbd::PS2_ACK);
                                }
                                FakeF5Reply::Timeout => {}
                                FakeF5Reply::NonAckFlood { byte: b, count } => {
                                    for _ in 0..count {
                                        s.aux_out.push_back(b);
                                    }
                                }
                                FakeF5Reply::FloatingStatus => {
                                    s.status_floating = true;
                                }
                            }
                            if s.cleanup_fault == CleanupFault::IbfBeforeDisableMouse {
                                s.ibf_stuck = true;
                            }
                        }
                        other => panic!("unexpected aux device command {other:#04x}"),
                    }
                }
                s.pump_latch();
            }
            Some(other) => panic!("unhandled data command {other:#04x}"),
            None => {
                assert_eq!(byte, aios_ps2kbd::KBD_ENABLE_SCAN);
                let reply = s.kbd_reply;
                if reply == aios_ps2kbd::PS2_ACK {
                    s.kbd_scanning = true;
                }
                s.kbd_out.push_back(reply);
                s.pump_latch();
            }
        }
    }

    fn apply_route_masked(&self, vector: u8) {
        let mut s = self.state.borrow_mut();
        let is_remask = s.ioapic.route_writes > 0 || !s.ioapic.gate_present;
        s.ioapic.route_writes += 1;
        if is_remask && s.ioapic.remask_ignores_write {
            return;
        }
        let vec_byte = if s.ioapic.override_refused {
            0
        } else {
            s.ioapic.route_writes_wrong_vector.unwrap_or(vector) as u32
        };
        let mode_bits = if !is_remask {
            s.ioapic.route_writes_mode_bits
        } else {
            0
        };
        let mask = if !is_remask {
            if s.ioapic.route_leaves_unmasked {
                0
            } else {
                aios_ps2kbd::IOAPIC_REDIR_MASKED
            }
        } else if s.ioapic.remask_clears_mask {
            0
        } else {
            aios_ps2kbd::IOAPIC_REDIR_MASKED
        };
        s.ioapic.lo = vec_byte | mode_bits | mask;
    }

    fn prepare_irq12(&self) -> aios_ps2kbd::MaskedIrq12Outcome {
        assert!(!aios_ps2kbd::aux_port_held());
        assert_eq!(self.state.borrow().irq_mask_depth, 0);
        let outcome = aios_ps2kbd::verify_masked_irq12_route(
            Self::MOUSE_VECTOR,
            |_| self.state.borrow().ioapic.gate_present,
            |vector| self.apply_route_masked(vector),
            || self.state.borrow().ioapic.lo,
        );
        let override_refused = self.state.borrow().ioapic.override_refused;
        let outcome = aios_ps2kbd::classify_irq12_override_policy(outcome, override_refused);
        let expected = self.state.borrow().ioapic.bsp_apic_id;
        let outcome = aios_ps2kbd::verify_masked_irq12_destination(
            outcome, expected, || self.state.borrow().ioapic.hi,
        );
        if matches!(outcome, aios_ps2kbd::MaskedIrq12Outcome::Refused { .. }) {
            let mut s = self.state.borrow_mut();
            s.in_aux_cleanup = true;
            if s.cleanup_fault == CleanupFault::IbfOnEntry {
                s.ibf_stuck = true;
            }
        }
        outcome
    }

    fn unmask_irq12(&self) -> aios_ps2kbd::UnmaskIrq12Outcome {
        assert!(!aios_ps2kbd::aux_port_held());
        assert_eq!(self.state.borrow().irq_mask_depth, 0);
        aios_ps2kbd::unmask_irq12_route(
            Self::MOUSE_VECTOR,
            |vector| self.apply_route_masked(vector),
            || self.state.borrow().ioapic.lo,
            || {
                let mut s = self.state.borrow_mut();
                s.ioapic.unmask_calls += 1;
                if !s.ioapic.unmask_leaves_masked {
                    s.ioapic.lo &= !aios_ps2kbd::IOAPIC_REDIR_MASKED;
                }
                if let Some(bad) = s.ioapic.unmask_corrupts_vector {
                    s.ioapic.lo = (s.ioapic.lo & !0xFF) | bad as u32;
                }
                s.ioapic.lo |= s.ioapic.unmask_corrupts_mode_bits;
            },
        )
    }

    fn run_bring_up(&self) -> aios_ps2kbd::I8042InitReport {
        self.state.borrow_mut().in_bring_up = true;
        let report = aios_ps2kbd::bring_up_i8042(
            Self::SPINS,
            || self.read_status(),
            || self.read_data(),
            |cmd| self.write_cmd(cmd),
            |byte| self.write_data(byte),
            || self.mask_irqs(),
            |flags| self.restore_irqs(flags),
            || self.prepare_irq12(),
            || self.unmask_irq12(),
        );
        {
            let mut s = self.state.borrow_mut();
            s.in_bring_up = false;
            assert_eq!(s.irq_mask_depth, 0, "bring-up must restore local interrupt state");
            assert_eq!(s.port_ops_after_unmask, 0, "zero port I/O may run after unmask");
        }
        assert!(
            !aios_ps2kbd::aux_port_held(),
            "bring-up must release the shared port owner before returning"
        );
        report
    }

    fn push_kbd_bytes(&self, bytes: &[u8]) {
        let mut s = self.state.borrow_mut();
        assert!(s.kbd_scanning, "keyboard scan must be enabled");
        s.kbd_out.extend(bytes.iter().copied());
        s.pump_latch();
    }

    fn scan_into(&self, mouse_ready: bool, queue: &mut aios_ps2kbd::InputQueue) {
        let mut held = 0u32;
        let mut class = aios_ps2kbd::Classifier::new();
        let mut dec = aios_ps2kbd::Decoder::new();
        aios_ps2kbd::scan_controller(
            16,
            mouse_ready,
            &mut held,
            &mut class,
            &mut dec,
            queue,
            || self.read_status(),
            || self.read_data(),
            || {},
            |_| panic!("disarmed aux port must not publish irq12 aux bytes"),
            || panic!("disarmed aux port must not report aux wire errors"),
            || 1,
            |_| {},
        );
    }
}

#[test]
fn failed_mouse_enable_timeout_or_0xfc_disarms_aux_and_keeps_keyboard_live() {
    // 1. Mouse self-test / enable failure byte `0xFC` followed by stray aux byte;
    //    device acknowledges `0xF5` with `0xFA`, so cleanup verifies and keyboard lives.
    let fc = FakeI8042::new(FakeMouseReply::ErrorByteThenStream(0xFC), true);
    let report = fc.run_bring_up();
    assert!(report.ready);
    assert_eq!(report.reason, "ok");
    assert!(!report.mouse_ready);
    assert!(report.controller_isolated);
    assert_eq!(report.mouse_ack, 0xFC);
    assert_eq!(report.mouse_reason, "aux enable ack");
    assert_eq!(report.irq12_state, aios_ps2kbd::Irq12RouteState::Untouched);
    assert_eq!(report.post_unmask_fault, None);
    {
        let s = fc.state.borrow();
        assert!(!s.mouse_streaming, "0xF5 stopped the aux device");
        assert_eq!(s.mouse_disable_cmds, 1);
        assert_eq!(s.ioapic.unmask_calls, 0);
        assert!(!s.ever_armed_mouse_int, "MODE_MOUSE_INT stays clear before 0xFA");
        assert!(!s.ever_asserted_irq12, "failed 0xF4 probe never asserts IRQ12");
        assert!(aios_ps2kbd::kbd_only_mode_verified(s.mode));
        assert_eq!(report.mode_out, s.mode);
        assert!(s.out_latch.is_none(), "shared 0x60 output latch is drained");
    }
    fc.push_kbd_bytes(&[0x1E]);
    let mut queue = aios_ps2kbd::InputQueue::new();
    fc.scan_into(report.mouse_ready, &mut queue);
    let key = only_key(&mut queue);
    assert_eq!(key.key, Key::A);
    assert_eq!(key.action, Action::Press);

    // 2. Slow touchpad / empty jack: `0xF4` times out (`aux obf timeout`), and a
    // late `0xFA` + 3-byte motion packet arrives before `0xA7` inhibits the clock.
    let slow = FakeI8042::new(FakeMouseReply::TimeoutThenLateStream, true);
    let report = slow.run_bring_up();
    assert!(report.ready);
    assert!(!report.mouse_ready);
    assert!(report.controller_isolated);
    assert_eq!(report.mouse_ack, 0x00);
    assert_eq!(report.mouse_reason, "aux obf timeout");
    assert_eq!(report.post_unmask_fault, None);
    {
        let s = slow.state.borrow();
        assert_eq!(
            s.mouse_disable_cmds, 0,
            "timed-out port is inhibited at the controller without a second device spin"
        );
        assert_eq!(s.ioapic.unmask_calls, 0);
        assert!(!s.ever_armed_mouse_int);
        assert!(!s.ever_asserted_irq12);
        assert!(aios_ps2kbd::kbd_only_mode_verified(s.mode));
        assert_eq!(report.mode_out, s.mode);
        assert!(
            s.out_latch.is_none(),
            "late aux byte is drained and further motion stays inhibited behind MODE_DISABLE_MOUSE"
        );
        assert_eq!(
            s.aux_out.len(),
            3,
            "late 0xFA was drained from 0x60 while the 3 motion bytes stayed inhibited"
        );
    }
    slow.push_kbd_bytes(&[0x1E]);
    let mut queue = aios_ps2kbd::InputQueue::new();
    slow.scan_into(report.mouse_ready, &mut queue);
    let key = only_key(&mut queue);
    assert_eq!(key.key, Key::A);
    assert_eq!(key.action, Action::Press);
}

#[test]
fn failed_irq12_route_stops_streaming_mouse_and_disarms_controller_irq12() {
    // Masked redirection readback mismatches (`vector == 0x00` instead of `0x43`):
    // GSI 12 stays masked (`unmask_calls == 0`), AUX is disarmed under `OWNER`
    // while still masked, and bring-up fails closed to serial (`!report.ready`).
    let ctrl = FakeI8042::new(FakeMouseReply::AckAndMotion([0x08, 0x05]), false);
    let report = ctrl.run_bring_up();
    assert!(!report.ready, "masked IOAPIC mismatch must fail closed to serial");
    assert_eq!(report.reason, "irq12 route");
    assert!(!report.mouse_ready);
    assert!(report.controller_isolated);
    assert_eq!(report.mouse_ack, aios_ps2kbd::PS2_ACK);
    assert_eq!(report.mouse_reason, "irq12 route");
    assert_eq!(report.post_unmask_fault, None);
    {
        let s = ctrl.state.borrow();
        assert!(!s.mouse_streaming, "already-ACKed mouse is sent 0xF5 before leaving");
        assert_eq!(s.mouse_disable_cmds, 1);
        assert_eq!(s.mask_transitions, 3, "kbd init, aux enable, and pre-unmask disarm");
        assert!(!s.irq12_asserted_now(), "IRQ12 is disarmed before returning");
        assert!(aios_ps2kbd::kbd_only_mode_verified(s.mode));
        assert_eq!(report.mode_out, s.mode);
        assert!(s.out_latch.is_none(), "in-flight motion bytes are drained");
        assert_eq!(s.ioapic.unmask_calls, 0, "GSI 12 was never unmasked");
        assert_ne!(s.ioapic.lo & aios_ps2kbd::IOAPIC_REDIR_MASKED, 0);
        assert_eq!(
            report.irq12_state,
            aios_ps2kbd::Irq12RouteState::VerifiedMasked { lo: s.ioapic.lo }
        );
    }
}

#[test]
fn aux_mode_rejection_and_keyboard_init_failure_never_leave_aux_armed() {
    // Healthy dual-channel baseline: keyboard + mouse both come up with 0x4E,
    // and unmask runs once as the very last step after all port transactions.
    let ok = FakeI8042::new(FakeMouseReply::Ack, true);
    let ok_report = ok.run_bring_up();
    assert!(ok_report.ready);
    assert!(ok_report.mouse_ready);
    assert_eq!(ok_report.mouse_reason, "ok");
    assert_eq!(ok_report.post_unmask_fault, None);
    assert!(aios_ps2kbd::aux_enabled_mode_verified(ok_report.mode_out));
    assert_eq!(
        ok_report.irq12_state,
        aios_ps2kbd::Irq12RouteState::Active {
            lo: FakeI8042::MOUSE_VECTOR as u32
        }
    );
    {
        let s = ok.state.borrow();
        assert!(s.port_ops_before_unmask > 0);
        assert_eq!(s.port_ops_after_unmask, 0);
        assert_eq!(s.ioapic.route_writes, 1);
        assert_eq!(s.ioapic.unmask_calls, 1);
    }

    // Single-port controller that hardwires MODE_DISABLE_MOUSE = 1.
    let single_port = FakeI8042::new(FakeMouseReply::Ack, true);
    single_port.state.borrow_mut().aux_port_absent = true;
    let sp_report = single_port.run_bring_up();
    assert!(sp_report.ready);
    assert!(!sp_report.mouse_ready);
    assert!(sp_report.controller_isolated);
    assert_eq!(sp_report.mouse_reason, "aux mode");
    {
        let s = single_port.state.borrow();
        assert!(!s.mouse_streaming);
        assert!(!s.ever_armed_mouse_int);
        assert_eq!(s.ioapic.unmask_calls, 0);
        assert!(aios_ps2kbd::kbd_only_mode_verified(s.mode));
        assert_eq!(sp_report.mode_out, s.mode);
    }

    // Controller that enables the aux clock for `0xF4` -> `0xFA`, but refuses
    // `MODE_MOUSE_INT` in the command byte: must send `0xF5` and re-disable aux.
    let no_irq_bit = FakeI8042::new(FakeMouseReply::Ack, true);
    no_irq_bit.state.borrow_mut().rejected_mode_bits = aios_ps2kbd::MODE_MOUSE_INT;
    let nib_report = no_irq_bit.run_bring_up();
    assert!(nib_report.ready);
    assert!(!nib_report.mouse_ready);
    assert!(nib_report.controller_isolated);
    assert_eq!(nib_report.mouse_reason, "aux mode");
    {
        let s = no_irq_bit.state.borrow();
        assert!(!s.mouse_streaming);
        assert_eq!(s.mouse_disable_cmds, 1);
        assert_eq!(s.ioapic.unmask_calls, 0);
        assert!(aios_ps2kbd::kbd_only_mode_verified(s.mode));
        assert_eq!(nib_report.mode_out, s.mode);
    }

    // Keyboard `0xF4` self-test/reset failure (`0xFC`): aux was never armed and
    // keyboard clock is re-disabled before falling back to serial COM1.
    let kbd_fc = FakeI8042::new(FakeMouseReply::Ack, true);
    kbd_fc.state.borrow_mut().kbd_reply = 0xFC;
    let kbd_report = kbd_fc.run_bring_up();
    assert!(!kbd_report.ready);
    assert!(!kbd_report.mouse_ready);
    assert_eq!(kbd_report.ack, 0xFC);
    assert_eq!(kbd_report.reason, "enable ack");
    {
        let s = kbd_fc.state.borrow();
        assert!(!s.ever_armed_mouse_int);
        assert!(!s.mouse_streaming);
        assert_eq!(s.ioapic.unmask_calls, 0);
        assert_eq!(s.mode & aios_ps2kbd::MODE_MOUSE_INT, 0);
        assert_ne!(s.mode & aios_ps2kbd::MODE_DISABLE_MOUSE, 0);
        assert_ne!(s.mode & aios_ps2kbd::MODE_DISABLE_KBD, 0);
    }
}

#[test]
fn aux_cleanup_timeout_or_command_failure_fails_closed_without_fake_safe_mode() {
    for (fault, expected_reason) in [
        (CleanupFault::IbfOnEntry, "aux disarm ibf timeout"),
        (CleanupFault::IbfBeforeDisableMouse, "aux disarm ibf timeout"),
        (CleanupFault::IbfBeforeWriteSafeMode, "aux disarm ibf timeout"),
        (CleanupFault::IbfBeforeReenableKbd, "aux disarm ibf timeout"),
        (CleanupFault::ObfTimeoutOnReadback, "aux disarm obf timeout"),
    ] {
        let ctrl = FakeI8042::new(FakeMouseReply::Ack, false);
        ctrl.state.borrow_mut().cleanup_fault = fault;
        let report = ctrl.run_bring_up();
        assert!(
            !report.ready,
            "unconfirmed cleanup must fail closed to serial fallback ({expected_reason})"
        );
        assert!(!report.mouse_ready);
        assert!(!report.controller_isolated);
        assert_eq!(report.mouse_ack, aios_ps2kbd::PS2_ACK);
        assert_eq!(report.mouse_reason, "irq12 route");
        assert_eq!(report.reason, expected_reason);
        assert_eq!(ctrl.state.borrow().ioapic.unmask_calls, 0);
        assert!(
            aios_ps2kbd::aux_enabled_mode_verified(report.mode_out),
            "mode_out must retain the last confirmed armed byte rather than an unverified safe byte"
        );
    }
}

#[test]
fn aux_disable_f5_timeout_or_non_ack_isolates_controller_and_fails_closed() {
    // 1. `0xD4 0xF5` response timeout during pre-unmask AUX cleanup: controller
    //    isolation (`0xA7` + verified `kbd_only_mode`) still completes,
    //    `controller_isolated` is true, and bring-up fails closed (`ready = false`)
    //    with `"aux disarm f5 timeout"`.
    let f5_timeout = FakeI8042::new(FakeMouseReply::Ack, false);
    f5_timeout.state.borrow_mut().f5_reply = FakeF5Reply::Timeout;
    let ft_report = f5_timeout.run_bring_up();
    assert!(!ft_report.ready);
    assert!(!ft_report.mouse_ready);
    assert!(ft_report.controller_isolated);
    assert_eq!(ft_report.mouse_reason, "irq12 route");
    assert_eq!(ft_report.reason, "aux disarm f5 timeout");
    {
        let s = f5_timeout.state.borrow();
        assert_eq!(s.mouse_disable_cmds, 1);
        assert_eq!(s.ioapic.unmask_calls, 0);
        assert!(s.mouse_streaming, "device itself never acknowledged 0xF5");
        assert!(aios_ps2kbd::kbd_only_mode_verified(s.mode));
        assert_eq!(ft_report.mode_out, s.mode);
    }

    // 2. Eight non-ACK bytes (`0xFE` NACKs and `0x08` motion flood) without `0xFA`:
    //    controller isolation still verifies, and bring-up fails closed with
    //    `"aux disarm f5 ack"`.
    for non_ack in [0xFEu8, 0x08] {
        let flood = FakeI8042::new(FakeMouseReply::Ack, false);
        flood.state.borrow_mut().f5_reply = FakeF5Reply::NonAckFlood {
            byte: non_ack,
            count: 10,
        };
        let fl_report = flood.run_bring_up();
        assert!(!fl_report.ready);
        assert!(!fl_report.mouse_ready);
        assert!(fl_report.controller_isolated);
        assert_eq!(fl_report.mouse_reason, "irq12 route");
        assert_eq!(fl_report.reason, "aux disarm f5 ack");
        {
            let s = flood.state.borrow();
            assert_eq!(s.mouse_disable_cmds, 1);
            assert_eq!(s.ioapic.unmask_calls, 0);
            assert!(aios_ps2kbd::kbd_only_mode_verified(s.mode));
            assert_eq!(fl_report.mode_out, s.mode);
            assert!(s.out_latch.is_none(), "trailing aux flood bytes were drained");
        }
    }

    // 3. Status floats to `0xFF` while polling for the `0xF5` ACK: controller
    //    isolation cannot be verified, failing closed with `"aux disarm status 0xff"`.
    let float_bus = FakeI8042::new(FakeMouseReply::Ack, false);
    float_bus.state.borrow_mut().f5_reply = FakeF5Reply::FloatingStatus;
    let fb_report = float_bus.run_bring_up();
    assert!(!fb_report.ready);
    assert!(!fb_report.mouse_ready);
    assert!(!fb_report.controller_isolated);
    assert_eq!(fb_report.reason, "aux disarm status 0xff");

    // 4. `0xF5` timeout compounded with unsafe controller restore readback:
    //    `controller_isolated` stays false and `"aux disarm mode"` is reported.
    let compound = FakeI8042::new(FakeMouseReply::Ack, false);
    {
        let mut s = compound.state.borrow_mut();
        s.f5_reply = FakeF5Reply::Timeout;
        s.cleanup_fault = CleanupFault::UnsafeReadback {
            set_bits: aios_ps2kbd::MODE_MOUSE_INT,
            clear_bits: 0,
        };
    }
    let cp_report = compound.run_bring_up();
    assert!(!cp_report.ready);
    assert!(!cp_report.controller_isolated);
    assert_eq!(cp_report.reason, "aux disarm mode");
}

#[test]
fn unsafe_cleanup_or_initial_mode_readback_is_rejected_and_fails_closed() {
    // 1. Restore readback after pre-unmask mouse refusal leaves an unsafe mode bit:
    //    - MODE_MOUSE_INT still armed,
    //    - MODE_DISABLE_MOUSE still clear (aux clock still live),
    //    - MODE_TRANSLATE dropped,
    //    - MODE_DISABLE_KBD stuck set (`0xAE` failed to re-enable keyboard clock),
    //    - MODE_KBD_INT unexpectedly armed.
    for (set_bits, clear_bits) in [
        (aios_ps2kbd::MODE_MOUSE_INT, 0u8),
        (0, aios_ps2kbd::MODE_DISABLE_MOUSE),
        (0, aios_ps2kbd::MODE_TRANSLATE),
        (aios_ps2kbd::MODE_DISABLE_KBD, 0),
        (aios_ps2kbd::MODE_KBD_INT, 0),
    ] {
        let ctrl = FakeI8042::new(FakeMouseReply::Ack, false);
        ctrl.state.borrow_mut().cleanup_fault = CleanupFault::UnsafeReadback {
            set_bits,
            clear_bits,
        };
        let report = ctrl.run_bring_up();
        assert!(!report.ready, "unsafe restore readback must not report keyboard ready");
        assert!(!report.mouse_ready);
        assert!(!report.controller_isolated);
        assert_eq!(report.mouse_reason, "irq12 route");
        assert_eq!(report.reason, "aux disarm mode");
        assert!(
            !aios_ps2kbd::kbd_only_mode_verified(report.mode_out),
            "mode_out must expose the actual rejected readback byte"
        );
    }

    // 2. Initial keyboard-only mode readback: translation is checked first
    //    (`translation off`), and every other required keyboard-only bit
    //    (`MODE_KBD_INT == 0`, `MODE_MOUSE_INT == 0`, `MODE_DISABLE_KBD == 0`,
    //    `MODE_DISABLE_MOUSE != 0`) must also hold (`kbd mode`) before `0xF4`
    //    or any aux probe runs.
    let no_translate = FakeI8042::new(FakeMouseReply::Ack, true);
    no_translate.state.borrow_mut().rejected_mode_bits = aios_ps2kbd::MODE_TRANSLATE;
    let nt_report = no_translate.run_bring_up();
    assert!(!nt_report.ready);
    assert_eq!(nt_report.reason, "translation off");
    assert_eq!(nt_report.mouse_reason, "not probed");

    for (forced_set, rejected_clear) in [
        (aios_ps2kbd::MODE_MOUSE_INT, 0u8),
        (aios_ps2kbd::MODE_KBD_INT, 0),
        (aios_ps2kbd::MODE_DISABLE_KBD, 0),
        (0, aios_ps2kbd::MODE_DISABLE_MOUSE),
    ] {
        let ctrl = FakeI8042::new(FakeMouseReply::Ack, true);
        {
            let mut s = ctrl.state.borrow_mut();
            s.forced_mode_set_bits = forced_set;
            s.rejected_mode_bits = rejected_clear;
        }
        let report = ctrl.run_bring_up();
        assert!(!report.ready, "initial keyboard-only readback mismatch must fail closed");
        assert!(!report.mouse_ready);
        assert_eq!(report.ack, 0x00, "keyboard 0xF4 must not run after mode mismatch");
        assert_eq!(report.reason, "kbd mode");
        assert_eq!(report.mouse_reason, "not probed");
        assert!(!ctrl.state.borrow().kbd_scanning);
        assert!(!ctrl.state.borrow().mouse_streaming);
    }
}

#[test]
fn irq12_route_admission_verifies_initial_mask_and_reports_failed_remask() {
    // 1a. Missing IDT gate with boot mask set: refused while masked (`irq12 gate`)
    //     without touching the redirection register; AUX is disarmed before unmask
    //     and bring-up fails closed to serial.
    let no_gate = FakeI8042::new(FakeMouseReply::Ack, true);
    no_gate.state.borrow_mut().ioapic.gate_present = false;
    let ng_report = no_gate.run_bring_up();
    assert!(!ng_report.ready);
    assert!(!ng_report.mouse_ready);
    assert!(ng_report.controller_isolated);
    assert_eq!(ng_report.mouse_reason, "irq12 gate");
    assert_eq!(ng_report.reason, "irq12 gate");
    assert_eq!(ng_report.post_unmask_fault, None);
    {
        let s = no_gate.state.borrow();
        assert_eq!(s.ioapic.route_writes, 0);
        assert_eq!(s.ioapic.unmask_calls, 0);
        assert_eq!(s.mouse_disable_cmds, 1);
        assert_ne!(s.ioapic.lo & aios_ps2kbd::IOAPIC_REDIR_MASKED, 0);
        assert_eq!(
            ng_report.irq12_state,
            aios_ps2kbd::Irq12RouteState::VerifiedMasked { lo: s.ioapic.lo }
        );
        assert!(aios_ps2kbd::kbd_only_mode_verified(s.mode));
    }

    // 1b. Missing IDT gate AND boot mask was clear: attempts one masked write,
    //     disarms AUX before unmask, and fails closed to serial, classifying
    //     `VerifiedMasked` vs `RemaskFailed` from actual IOAPIC readback.
    let ungated_remasked = FakeI8042::new(FakeMouseReply::Ack, true);
    {
        let mut s = ungated_remasked.state.borrow_mut();
        s.ioapic.gate_present = false;
        s.ioapic.lo = 0x20;
    }
    let ur_report = ungated_remasked.run_bring_up();
    assert!(!ur_report.ready);
    assert!(ur_report.controller_isolated);
    assert_eq!(ur_report.mouse_reason, "irq12 gate");
    assert_eq!(ur_report.reason, "irq12 gate");
    assert_eq!(ur_report.post_unmask_fault, None);
    assert_eq!(
        ur_report.irq12_state,
        aios_ps2kbd::Irq12RouteState::VerifiedMasked {
            lo: ungated_remasked.state.borrow().ioapic.lo
        }
    );

    let ungated_stuck = FakeI8042::new(FakeMouseReply::Ack, true);
    {
        let mut s = ungated_stuck.state.borrow_mut();
        s.ioapic.gate_present = false;
        s.ioapic.lo = 0x20;
        s.ioapic.remask_ignores_write = true;
    }
    let us_report = ungated_stuck.run_bring_up();
    assert!(!us_report.ready);
    assert!(us_report.controller_isolated);
    assert_eq!(us_report.mouse_reason, "irq12 gate");
    assert_eq!(us_report.reason, "irq12 gate");
    assert_eq!(us_report.post_unmask_fault, None);
    assert_eq!(
        us_report.irq12_state,
        aios_ps2kbd::Irq12RouteState::RemaskFailed { lo: 0x20 }
    );

    // 2a. Masked redirection readback has non-Fixed delivery mode (`0x0400` NMI):
    //     detected while still masked (`unmask_calls == 0`), left masked, AUX
    //     disarmed under `OWNER`, and fails closed to serial (`irq12 route`).
    let bad_masked_mode = FakeI8042::new(FakeMouseReply::Ack, true);
    bad_masked_mode.state.borrow_mut().ioapic.route_writes_mode_bits = 0x0400;
    let bm_report = bad_masked_mode.run_bring_up();
    assert!(!bm_report.ready);
    assert!(bm_report.controller_isolated);
    assert_eq!(bm_report.mouse_reason, "irq12 route");
    assert_eq!(bm_report.reason, "irq12 route");
    assert_eq!(bm_report.post_unmask_fault, None);
    {
        let s = bad_masked_mode.state.borrow();
        assert_eq!(s.ioapic.unmask_calls, 0);
        assert_eq!(s.ioapic.route_writes, 1);
        assert_eq!(s.mouse_disable_cmds, 1);
        assert_eq!(
            bm_report.irq12_state,
            aios_ps2kbd::Irq12RouteState::VerifiedMasked { lo: s.ioapic.lo }
        );
    }

    // 2b. Pre-unmask redirection readback has bit 16 clear (`irq12 mask`):
    //     refused before `unmask()` runs, attempts one re-mask, disarms AUX, and
    //     fails closed to serial (`VerifiedMasked` vs `RemaskFailed`).
    let unmasked_early = FakeI8042::new(FakeMouseReply::Ack, true);
    unmasked_early.state.borrow_mut().ioapic.route_leaves_unmasked = true;
    let ue_report = unmasked_early.run_bring_up();
    assert!(!ue_report.ready);
    assert!(ue_report.controller_isolated);
    assert_eq!(ue_report.mouse_reason, "irq12 mask");
    assert_eq!(ue_report.reason, "irq12 mask");
    assert_eq!(ue_report.post_unmask_fault, None);
    {
        let s = unmasked_early.state.borrow();
        assert_eq!(s.ioapic.unmask_calls, 0, "must not unmask an unverified route");
        assert_eq!(s.ioapic.route_writes, 2, "initial route plus single re-mask");
        assert_eq!(s.mouse_disable_cmds, 1);
        assert_eq!(
            ue_report.irq12_state,
            aios_ps2kbd::Irq12RouteState::VerifiedMasked { lo: s.ioapic.lo }
        );
        assert!(aios_ps2kbd::kbd_only_mode_verified(s.mode));
    }

    let early_remask_failed = FakeI8042::new(FakeMouseReply::Ack, true);
    {
        let mut s = early_remask_failed.state.borrow_mut();
        s.ioapic.route_leaves_unmasked = true;
        s.ioapic.remask_clears_mask = true;
    }
    let erf_report = early_remask_failed.run_bring_up();
    assert!(!erf_report.ready);
    assert!(erf_report.controller_isolated);
    assert_eq!(erf_report.mouse_reason, "irq12 mask");
    assert_eq!(erf_report.reason, "irq12 mask");
    assert_eq!(
        erf_report.irq12_state,
        aios_ps2kbd::Irq12RouteState::RemaskFailed {
            lo: FakeI8042::MOUSE_VECTOR as u32
        }
    );

    // 3a. Post-unmask readback mismatch where the single re-mask succeeds
    //     (`unmask_leaves_masked = true`): fails closed to serial (`irq12 unmask`),
    //     records `PostUnmaskIrq12Fault`, and never touches port cleanup after unmask.
    let stuck_masked = FakeI8042::new(FakeMouseReply::Ack, true);
    stuck_masked.state.borrow_mut().ioapic.unmask_leaves_masked = true;
    let sm_report = stuck_masked.run_bring_up();
    assert!(!sm_report.ready);
    assert!(!sm_report.mouse_ready);
    assert!(!sm_report.controller_isolated);
    assert_eq!(sm_report.mouse_reason, "irq12 unmask");
    assert_eq!(sm_report.reason, "irq12 unmask");
    {
        let s = stuck_masked.state.borrow();
        let expected_lo = aios_ps2kbd::IOAPIC_REDIR_MASKED | FakeI8042::MOUSE_VECTOR as u32;
        assert_eq!(s.ioapic.unmask_calls, 1);
        assert_eq!(s.ioapic.route_writes, 2);
        assert_eq!(s.mouse_disable_cmds, 0, "cleanup never runs after unmask");
        assert_eq!(s.port_ops_after_unmask, 0);
        assert_eq!(
            sm_report.irq12_state,
            aios_ps2kbd::Irq12RouteState::VerifiedMasked { lo: expected_lo }
        );
        assert_eq!(
            sm_report.post_unmask_fault,
            Some(aios_ps2kbd::PostUnmaskIrq12Fault {
                unmasked_lo: expected_lo,
                remasked_lo: expected_lo,
            })
        );
    }

    // 3b. Post-unmask readback mismatch where the single re-mask write fails to
    //     set bit 16 (`unmask_corrupts_vector` or `unmask_corrupts_mode_bits` +
    //     `remask_ignores_write`): records `RemaskFailed { lo }` and
    //     `PostUnmaskIrq12Fault`, skips post-unmask port cleanup, and fails closed
    //     to serial (`irq12 remask`) without halting.
    let post_vec_fault = FakeI8042::new(FakeMouseReply::Ack, true);
    {
        let mut s = post_vec_fault.state.borrow_mut();
        s.ioapic.unmask_corrupts_vector = Some(0x21);
        s.ioapic.remask_ignores_write = true;
    }
    let pv_report = post_vec_fault.run_bring_up();
    assert!(!pv_report.ready);
    assert!(!pv_report.mouse_ready);
    assert!(!pv_report.controller_isolated);
    assert_eq!(pv_report.mouse_reason, "irq12 remask");
    assert_eq!(pv_report.reason, "irq12 remask");
    {
        let s = post_vec_fault.state.borrow();
        assert_eq!(s.ioapic.lo, 0x21);
        assert_eq!(s.ioapic.route_writes, 2);
        assert_eq!(s.ioapic.unmask_calls, 1);
        assert_eq!(s.mouse_disable_cmds, 0, "cleanup never runs after unmask");
        assert_eq!(s.port_ops_after_unmask, 0);
        assert_eq!(
            pv_report.irq12_state,
            aios_ps2kbd::Irq12RouteState::RemaskFailed { lo: 0x21 }
        );
        assert_eq!(
            pv_report.post_unmask_fault,
            Some(aios_ps2kbd::PostUnmaskIrq12Fault {
                unmasked_lo: 0x21,
                remasked_lo: 0x21,
            })
        );
    }

    let post_mode_fault = FakeI8042::new(FakeMouseReply::Ack, true);
    {
        let mut s = post_mode_fault.state.borrow_mut();
        s.ioapic.unmask_corrupts_mode_bits = 0x0400;
        s.ioapic.remask_ignores_write = true;
    }
    let pm_report = post_mode_fault.run_bring_up();
    let expected_pm_lo = 0x0400 | FakeI8042::MOUSE_VECTOR as u32;
    assert!(!pm_report.ready);
    assert!(!pm_report.controller_isolated);
    assert_eq!(pm_report.reason, "irq12 remask");
    assert_eq!(
        pm_report.irq12_state,
        aios_ps2kbd::Irq12RouteState::RemaskFailed { lo: expected_pm_lo }
    );
    assert_eq!(
        pm_report.post_unmask_fault,
        Some(aios_ps2kbd::PostUnmaskIrq12Fault {
            unmasked_lo: expected_pm_lo,
            remasked_lo: expected_pm_lo,
        })
    );
}

#[test]
fn port_transactions_hold_shared_owner_with_irqs_masked_and_never_run_after_unmask() {
    // 1. Pre-unmask route refusal after `0xF4 -> 0xFA`: trace every transaction
    //    single-threaded with non-blocking `aux_port_held()` checks, proving:
    //    - `mask_irqs` runs before `OWNER` is claimed (`!aux_port_held()`),
    //    - every port op (including `0xF4` and `0xF5` ACKs) runs with `OWNER`
    //      held and `irq_mask_depth == 1`,
    //    - `OWNER` is already released (`!aux_port_held()`) upon entering
    //      `restore_irqs` while `irq_mask_depth` is still `1`, and an immediate
    //      `take_aux_irq` probe at that boundary sees `0x60` already drained.
    let ctrl = FakeI8042::new(FakeMouseReply::Ack, false);
    let trace = std::cell::RefCell::new(Vec::<&'static str>::new());
    ctrl.state.borrow_mut().in_bring_up = true;
    let report = aios_ps2kbd::bring_up_i8042(
        FakeI8042::SPINS,
        || {
            assert!(aios_ps2kbd::aux_port_held());
            assert_eq!(ctrl.state.borrow().irq_mask_depth, 1);
            let status = ctrl.read_status();
            if status & (aios_ps2kbd::STATUS_OBF | aios_ps2kbd::STATUS_AUX)
                == (aios_ps2kbd::STATUS_OBF | aios_ps2kbd::STATUS_AUX)
            {
                assert!(
                    aios_ps2kbd::aux_port_held(),
                    "OWNER must stay held across STATUS_AUX observation and DATA read"
                );
            }
            status
        },
        || {
            assert!(aios_ps2kbd::aux_port_held());
            assert_eq!(ctrl.state.borrow().irq_mask_depth, 1);
            let was_aux = matches!(ctrl.state.borrow().out_latch, Some(OutByte { aux: true, .. }));
            let in_cleanup = ctrl.state.borrow().in_aux_cleanup;
            let in_aux = ctrl.state.borrow().in_aux_phase;
            let byte = ctrl.read_data();
            if was_aux && byte == aios_ps2kbd::PS2_ACK {
                if in_cleanup {
                    trace.borrow_mut().push("f5_ack_under_owner");
                } else if in_aux {
                    trace.borrow_mut().push("f4_ack_under_owner");
                }
            }
            byte
        },
        |cmd| {
            assert!(aios_ps2kbd::aux_port_held());
            assert_eq!(ctrl.state.borrow().irq_mask_depth, 1);
            ctrl.write_cmd(cmd);
        },
        |byte| {
            assert!(aios_ps2kbd::aux_port_held());
            assert_eq!(ctrl.state.borrow().irq_mask_depth, 1);
            ctrl.write_data(byte);
        },
        || {
            assert!(
                !aios_ps2kbd::aux_port_held(),
                "local interrupts must be masked before claiming OWNER"
            );
            trace.borrow_mut().push("mask");
            ctrl.mask_irqs()
        },
        |flags| {
            assert_eq!(
                ctrl.state.borrow().irq_mask_depth, 1,
                "local interrupts must remain masked until restore_irqs runs"
            );
            assert!(
                !aios_ps2kbd::aux_port_held(),
                "OWNER must already be released before restore_irqs restores local interrupts"
            );
            if ctrl.state.borrow().in_aux_cleanup {
                // Non-blocking `aux_port_held() == false` above guarantees
                // `OWNER` is free on this single thread; verify `take_aux_irq`
                // claims `OWNER`, observes `0x60` already drained after `0xF5`,
                // and releases `OWNER` cleanly.
                let took = aios_ps2kbd::take_aux_irq(
                    || {
                        assert!(aios_ps2kbd::aux_port_held());
                        out_status(ctrl.state.borrow().out_latch.as_ref())
                    },
                    || panic!("disarm_aux must drain 0x60 before releasing OWNER"),
                    |_| panic!("no aux byte may remain for IRQ12 after disarm_aux"),
                    || panic!("no aux wire error may remain for IRQ12 after disarm_aux"),
                );
                assert!(!took);
                assert!(!aios_ps2kbd::aux_port_held());
                trace.borrow_mut().push("irq_probe_after_owner_release");
            }
            ctrl.restore_irqs(flags);
            trace.borrow_mut().push("restore");
        },
        || {
            assert!(!aios_ps2kbd::aux_port_held());
            assert_eq!(ctrl.state.borrow().irq_mask_depth, 0);
            trace.borrow_mut().push("prepare_masked");
            ctrl.prepare_irq12()
        },
        || panic!("unmask must never run after a masked route refusal"),
    );
    ctrl.state.borrow_mut().in_bring_up = false;

    assert!(!report.ready, "pre-unmask route mismatch fails closed to serial");
    assert!(report.controller_isolated);
    assert_eq!(report.reason, "irq12 route");
    assert_eq!(
        trace.borrow().as_slice(),
        &[
            "mask",
            "restore",
            "mask",
            "f4_ack_under_owner",
            "restore",
            "prepare_masked",
            "mask",
            "f5_ack_under_owner",
            "irq_probe_after_owner_release",
            "restore",
        ]
    );

    // 2. Healthy dual-channel unmask: `OWNER` is already released and local
    //    interrupts are restored when `unmask` runs as the final step, and zero
    //    port operations follow `unmask`.
    let ok = FakeI8042::new(FakeMouseReply::Ack, true);
    let ok_trace = std::cell::RefCell::new(Vec::<&'static str>::new());
    ok.state.borrow_mut().in_bring_up = true;
    let ok_report = aios_ps2kbd::bring_up_i8042(
        FakeI8042::SPINS,
        || ok.read_status(),
        || ok.read_data(),
        |cmd| ok.write_cmd(cmd),
        |byte| ok.write_data(byte),
        || {
            assert!(!aios_ps2kbd::aux_port_held());
            ok_trace.borrow_mut().push("mask");
            ok.mask_irqs()
        },
        |flags| {
            assert!(!aios_ps2kbd::aux_port_held());
            ok.restore_irqs(flags);
            ok_trace.borrow_mut().push("restore");
        },
        || {
            assert!(!aios_ps2kbd::aux_port_held());
            ok_trace.borrow_mut().push("prepare_masked");
            ok.prepare_irq12()
        },
        || {
            assert!(
                !aios_ps2kbd::aux_port_held(),
                "OWNER must be released before GSI 12 is unmasked"
            );
            assert_eq!(ok.state.borrow().irq_mask_depth, 0);
            ok_trace.borrow_mut().push("unmask");
            let out = ok.unmask_irq12();
            assert!(!aios_ps2kbd::aux_port_held());
            out
        },
    );
    ok.state.borrow_mut().in_bring_up = false;

    assert!(ok_report.ready && ok_report.mouse_ready);
    assert_eq!(
        ok_trace.borrow().as_slice(),
        &["mask", "restore", "mask", "restore", "prepare_masked", "unmask"]
    );
    assert!(ok.state.borrow().port_ops_before_unmask > 0);
    assert_eq!(ok.state.borrow().port_ops_after_unmask, 0);

    // 3. Streaming mouse (`AckAndMotion`) with verified masked route, followed
    //    by post-unmask readback failure: proves ALL port operations ran before
    //    `unmask()` and ZERO port cleanup operations run after `unmask()`.
    for remask_ignores_write in [false, true] {
        let post = FakeI8042::new(FakeMouseReply::AckAndMotion([0x08, 0x05]), true);
        {
            let mut s = post.state.borrow_mut();
            s.ioapic.unmask_corrupts_vector = Some(0x21);
            s.ioapic.remask_ignores_write = remask_ignores_write;
        }
        let post_report = post.run_bring_up();
        assert!(!post_report.ready);
        assert!(!post_report.mouse_ready);
        assert!(!post_report.controller_isolated);
        let s = post.state.borrow();
        assert!(s.port_ops_before_unmask > 0);
        assert_eq!(s.port_ops_after_unmask, 0, "no port access after unmask");
        assert_eq!(s.mouse_disable_cmds, 0, "0xF5 cleanup never runs after unmask");
        assert_eq!(s.mask_transitions, 2, "only kbd init and pre-unmask aux enable ran");
        assert_eq!(s.ioapic.unmask_calls, 1);
        assert_eq!(s.ioapic.route_writes, 2, "masked setup plus one post-unmask re-mask");
    }
}

#[test]
fn i8042_bring_up_wires_transactional_aux_init_and_verified_irq12_unmask() {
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
    assert!(
        !i8042.contains("halt_unsafe_irq12") && !i8042.contains("asm!(\"hlt\""),
        "r4 removes the boot-CPU halt path in favour of masked verification + serial fallback"
    );

    let init = compact(body(i8042, "pub fn init() {"));
    assert!(init.contains(&compact("if let Some(fault) = d.post_unmask_fault { log_irq12_unmask_fault(fault); }")));
    assert!(init.contains(&compact("post-unmask readback failed ({reason}) aux_cleanup=skipped_after_unmask")));
    assert!(init.contains(&compact("fail-closed ({reason}) controller_isolated=true")));
    assert!(init.contains(&compact("aux cleanup failed ({reason}) controller_isolated=false")));

    let bring_up = compact(body(i8042, "fn bring_up(d: &mut Driver) -> Result<(), &'static str> {"));
    assert!(bring_up.contains(&compact("bring_up_i8042(IO_SPINS,")));
    assert!(bring_up.contains(&compact("|| in_port(STATUS),")));
    assert!(bring_up.contains(&compact("|| in_port(DATA),")));
    assert!(bring_up.contains(&compact("mask_for_aux_reclaim,")));
    assert!(bring_up.contains(&compact("restore_after_aux_reclaim,")));
    assert!(bring_up.contains(&compact("prepare_mouse_irq12,")));
    assert!(bring_up.contains(&compact("unmask_mouse_irq12,")));
    assert!(bring_up.contains(&compact("d.post_unmask_fault = report.post_unmask_fault;")));

    let prepare = compact(body(i8042, "fn prepare_mouse_irq12() -> MaskedIrq12Outcome {"));
    assert!(prepare.contains(&compact("verify_masked_irq12_route(")));
    assert!(prepare.contains(&compact("verify_masked_irq12_destination(")));
    assert!(prepare.contains(&compact("read_redirection(MOUSE_GSI).1")));
    assert!(prepare.contains(&compact("idt_gate_present,")));
    assert!(prepare.contains(&compact("route_redirection(MOUSE_GSI, vector)")));
    assert!(prepare.contains(&compact("read_redirection(MOUSE_GSI).0")));
    assert!(!prepare.contains(&compact("unmask(MOUSE_GSI)")));

    let unmask = compact(body(i8042, "fn unmask_mouse_irq12() -> UnmaskIrq12Outcome {"));
    assert!(unmask.contains(&compact("unmask_irq12_route(")));
    assert!(unmask.contains(&compact("unmask(MOUSE_GSI)")));

    let log_fault = compact(body(i8042, "fn log_irq12_unmask_fault(fault: PostUnmaskIrq12Fault) {"));
    let cli_pos = log_fault
        .find(&compact("let flags = mask_for_aux_reclaim();"))
        .expect("mask interrupts before fatal raw serial output");
    let raw_pos = log_fault
        .find(&compact("write_raw_serial_bounded("))
        .expect("emit bounded raw fatal serial output");
    let restore_pos = log_fault
        .find(&compact("restore_after_aux_reclaim(flags);"))
        .expect("restore flags after raw serial output");
    assert!(cli_pos < raw_pos && raw_pos < restore_pos);

    let out_port = body(i8042, "fn out_u8(port: u16, val: u8) {");
    assert!(!out_port.contains("nomem"), "port writes must stay ordered with OWNER and cli");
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

fn assert_first_borrow_refusal_rolls_back(
    arm: impl FnOnce() -> wm::BorrowRefusal,
    expected_log: &str,
) {
    session::reset_for_test();
    llm_bridge_glue::reset();
    let logs = crate::desktop_host::captured_logs::capture();
    let presents_before = compositor::transfer_calls();
    let refusals_before = wm::reentrancy_refusals();
    let refusal = arm();

    // The hook attempts a real nested global borrow and the existing `with`
    // guard refuses it. No surface callback or hardware blit substitutes a
    // fabricated successful paint/present result.
    assert!(!session::boot(), "a refused first paint/damage cannot commit");
    drop(refusal);
    assert_eq!(wm::reentrancy_refusals(), refusals_before.wrapping_add(1));
    assert!(!session::is_running());
    assert_eq!(compositor::transfer_calls(), presents_before,
        "a refused initial paint must not reach the device transfer callback");
    assert_eq!(llm_bridge_glue::starts(), 0, "a failed frame cannot start transport");
    assert!(!wm::compositor_installed(), "rollback releases this attempt's owner");
    assert_eq!(wm::window_count(), 0);
    assert!(!session::bar_window().is_valid());
    assert!(!session::terminal_window().is_valid());
    assert!(session::fb_takeover_allowed(), "complete rollback leaves the fallback usable");
    let refused_logs = logs.take();
    assert_eq!(refused_logs.iter().filter(|line| line.as_str() == expected_log).count(), 1);
    assert!(!refused_logs.iter().any(|line| line == session::READY_MARKER));

    // One refusal does not make the session terminal: a new complete attempt
    // paints and presents, then emits exactly one READY.
    assert!(session::boot(), "a clean attempt after complete rollback can retry");
    assert!(session::is_running());
    assert_eq!(compositor::transfer_calls(), presents_before + 1);
    assert_eq!(logs.take().iter().filter(|line| line.as_str() == session::READY_MARKER).count(), 1);
}

#[test]
fn first_initial_paint_begin_borrow_refusal_rolls_back_before_ready_and_allows_retry() {
    let _lock = host_lock();
    let _cleanup = SessionCleanup;
    session::reset_for_test();
    llm_bridge_glue::reset();
    let logs = crate::desktop_host::captured_logs::capture();
    let presents_before = compositor::transfer_calls();
    let refusals_before = wm::reentrancy_refusals();
    let refusal = wm::refuse_initial_paint_begin_borrow_for_test();

    // Refuse only `wm::begin_initial_paint` (leaving `with_window_surface` and
    // `damage_all` unrefused) so only `paint_bar`'s initial-paint registration
    // branch can reject this boot attempt.
    assert!(!session::boot(), "a refused begin_initial_paint cannot commit");
    drop(refusal);
    assert_eq!(wm::reentrancy_refusals(), refusals_before.wrapping_add(1));
    assert!(!session::is_running());
    assert_eq!(
        compositor::transfer_calls(),
        presents_before,
        "a refused begin_initial_paint must not reach the device transfer callback"
    );
    assert_eq!(llm_bridge_glue::starts(), 0, "a failed frame cannot start transport");
    assert!(!wm::compositor_installed(), "rollback releases this attempt's owner");
    assert_eq!(wm::window_count(), 0);
    assert!(!session::bar_window().is_valid());
    assert!(!session::terminal_window().is_valid());
    assert!(session::fb_takeover_allowed(), "complete rollback leaves the fallback usable");
    let refused_logs = logs.take();
    assert_eq!(
        refused_logs
            .iter()
            .filter(|line| line.as_str() == "[DESKTOP] the AIOS window paint was refused; rolling back")
            .count(),
        1,
        "begin_initial_paint refusal must log the AIOS paint reason exactly once"
    );
    assert_eq!(
        refused_logs
            .iter()
            .filter(|line| line.as_str() == "[DESKTOP] first frame was not presented")
            .count(),
        1,
        "exhausted refused present must log the first-frame failure once"
    );
    assert!(!refused_logs.iter().any(|line| line == session::READY_MARKER));

    // Also verify `begin_initial_paint` returns false directly when no
    // compositor is installed, then that a clean retry boots normally and a
    // real live compositor borrow refuses `begin_initial_paint`.
    fn noop_damage_reporter(_: wm::InitialRefusal) {}
    assert!(!wm::begin_initial_paint(noop_damage_reporter));

    assert!(session::boot(), "a clean attempt after complete rollback can retry");
    assert!(session::is_running());
    assert_eq!(compositor::transfer_calls(), presents_before + 1);
    assert_eq!(
        logs.take()
            .iter()
            .filter(|line| line.as_str() == session::READY_MARKER)
            .count(),
        1
    );

    let live_refusals = wm::reentrancy_refusals();
    let nested = wm::with_back_buffer(|_, _| wm::begin_initial_paint(noop_damage_reporter));
    assert_eq!(nested, Some(false), "live compositor borrow must refuse begin_initial_paint");
    assert_eq!(wm::reentrancy_refusals(), live_refusals.wrapping_add(1));
}

#[test]
fn first_window_paint_borrow_refusals_roll_back_before_ready_and_allow_retry() {
    let _lock = host_lock();
    let _cleanup = SessionCleanup;
    for (paint, title) in [(1, "AIOS"), (2, "Terminal"), (3, "System info")] {
        let expected = format!("[DESKTOP] the {title} window paint was refused; rolling back");
        assert_first_borrow_refusal_rolls_back(
            || wm::refuse_surface_borrow_for_test(paint),
            &expected,
        );
    }
}

#[test]
fn first_damage_borrow_refusal_rolls_back_before_ready_and_allows_retry() {
    let _lock = host_lock();
    let _cleanup = SessionCleanup;
    assert_first_borrow_refusal_rolls_back(
        wm::refuse_damage_borrow_for_test,
        "[DESKTOP] first-frame damage for AIOS / Terminal / System info was refused; rolling back",
    );
}


#[test]
fn initial_paint_status_does_not_change_runtime_damage_refusal_policy() {
    let _lock = host_lock();
    let _cleanup = SessionCleanup;
    boot_test_session();
    let logs = crate::desktop_host::captured_logs::capture();
    let before = compositor::transfer_calls();
    let refusals = wm::reentrancy_refusals();
    let refusal = wm::refuse_damage_borrow_for_test();
    wm::damage_all();
    drop(refusal);
    assert_eq!(wm::reentrancy_refusals(), refusals.wrapping_add(1));
    wm::damage_all();
    assert!(compositor::present() > 0, "runtime refusal must not poison later presentation");
    assert_eq!(compositor::transfer_calls(), before + 1);
    assert!(session::is_running());
    assert!(logs.take().is_empty(), "only initial painting owes a first-frame diagnostic");
}

#[test]
fn initial_damage_reporter_runs_once_after_window_manager_borrow_is_released() {
    let _lock = host_lock();
    let _cleanup = SessionCleanup;
    boot_test_session();
    static REPORTS: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
    fn report_damage(kind: wm::InitialRefusal) {
        assert_eq!(kind, wm::InitialRefusal::Damage);
        assert!(wm::is_ready(), "the reporter must run outside the compositor borrow");
        REPORTS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    }
    REPORTS.store(0, core::sync::atomic::Ordering::Relaxed);
    assert!(wm::begin_initial_paint(report_damage));
    let before = compositor::transfer_calls();
    let refusals = wm::reentrancy_refusals();
    let refusal = wm::refuse_damage_borrow_for_test();
    wm::damage_all();
    drop(refusal);
    assert_eq!(wm::reentrancy_refusals(), refusals.wrapping_add(1));
    for _ in 0..3 {
        assert_eq!(compositor::present(), 0);
    }
    assert_eq!(REPORTS.load(core::sync::atomic::Ordering::Relaxed), 1);
    assert_eq!(wm::reentrancy_refusals(), refusals.wrapping_add(1), "reporting must not re-enter a live borrow");
    assert_eq!(compositor::transfer_calls(), before, "consuming log debt must not reopen transfer");
}

#[test]
fn first_focus_borrow_refusal_rolls_back_before_ready_and_allows_retry() {
    let _lock = host_lock();
    let _cleanup = SessionCleanup;
    assert_first_borrow_refusal_rolls_back(
        wm::refuse_focus_borrow_for_test,
        "[DESKTOP] the Terminal window focus was refused; rolling back",
    );
    let term = session::terminal_window();
    assert_eq!(
        wm::focused(),
        Some(term),
        "clean retry must leave keyboard focus on Terminal"
    );
    let live_refusals = wm::reentrancy_refusals();
    let nested = wm::with_back_buffer(|_, _| wm::focus(term));
    assert_eq!(nested, Some(false), "live compositor borrow must refuse focus");
    assert_eq!(wm::reentrancy_refusals(), live_refusals.wrapping_add(1));
}

#[test]
fn first_cursor_visible_borrow_refusal_rolls_back_before_ready_and_allows_retry() {
    let _lock = host_lock();
    let _cleanup = SessionCleanup;
    assert_first_borrow_refusal_rolls_back(
        wm::refuse_cursor_visible_borrow_for_test,
        "[DESKTOP] first-frame cursor visibility was refused; rolling back",
    );
    assert!(wm::cursor_visible(), "clean retry must leave the cursor visible");
    wm::set_cursor_visible(false);
    assert!(!wm::cursor_visible());
    let live_refusals = wm::reentrancy_refusals();
    let nested = wm::with_back_buffer(|_, _| wm::set_cursor_visible(true));
    assert_eq!(nested, Some(()));
    assert!(
        !wm::cursor_visible(),
        "live compositor borrow must refuse set_cursor_visible"
    );
    assert_eq!(wm::reentrancy_refusals(), live_refusals.wrapping_add(1));
}

#[test]
fn initial_paint_status_does_not_change_runtime_focus_and_cursor_refusal_policy() {
    let _lock = host_lock();
    let _cleanup = SessionCleanup;
    boot_test_session();
    let logs = crate::desktop_host::captured_logs::capture();
    let before = compositor::transfer_calls();
    let refusals = wm::reentrancy_refusals();

    assert!(!wm::focus(session::bar_window()), "panels are never focusable");
    assert_eq!(wm::reentrancy_refusals(), refusals);
    wm::damage_all();
    assert!(compositor::present() > 0, "runtime panel focus refusal must not poison presentation");
    assert_eq!(compositor::transfer_calls(), before + 1);

    let refusal = wm::refuse_focus_borrow_for_test();
    assert!(!wm::focus(session::terminal_window()));
    drop(refusal);
    assert_eq!(wm::reentrancy_refusals(), refusals.wrapping_add(1));
    wm::damage_all();
    assert!(compositor::present() > 0, "runtime focus borrow refusal must not poison presentation");
    assert_eq!(compositor::transfer_calls(), before + 2);

    let refusal = wm::refuse_cursor_visible_borrow_for_test();
    wm::set_cursor_visible(false);
    drop(refusal);
    assert_eq!(wm::reentrancy_refusals(), refusals.wrapping_add(2));
    assert!(wm::cursor_visible(), "refused runtime hide must keep the cursor visible");
    wm::damage_all();
    assert!(compositor::present() > 0, "runtime cursor borrow refusal must not poison presentation");
    assert_eq!(compositor::transfer_calls(), before + 3);
    assert!(session::is_running());
    assert!(logs.take().is_empty(), "only initial painting owes a first-frame diagnostic");
}

#[test]
fn initial_focus_and_cursor_reporters_run_once_outside_borrow() {
    let _lock = host_lock();
    let _cleanup = SessionCleanup;
    boot_test_session();
    static FOCUS_REPORTS: AtomicUsize = AtomicUsize::new(0);
    static CURSOR_REPORTS: AtomicUsize = AtomicUsize::new(0);
    fn report_setup(kind: wm::InitialRefusal) {
        assert!(wm::is_ready(), "the reporter must run outside the compositor borrow");
        match kind {
            wm::InitialRefusal::Focus => {
                FOCUS_REPORTS.fetch_add(1, Ordering::Relaxed);
            }
            wm::InitialRefusal::Cursor => {
                CURSOR_REPORTS.fetch_add(1, Ordering::Relaxed);
            }
            wm::InitialRefusal::Damage => panic!("unexpected damage report"),
        }
    }
    FOCUS_REPORTS.store(0, Ordering::Relaxed);
    CURSOR_REPORTS.store(0, Ordering::Relaxed);

    assert!(wm::begin_initial_paint(report_setup));
    let before = compositor::transfer_calls();
    let refusals = wm::reentrancy_refusals();
    assert!(
        !wm::focus(session::bar_window()),
        "panel focus must refuse during initial paint"
    );
    assert_eq!(
        wm::reentrancy_refusals(),
        refusals,
        "non-borrow focus refusal must not count as reentrancy"
    );
    assert_eq!(
        wm::with_back_buffer(|_, _| wm::compose_and_present(|_, _, _| 1)),
        Some(0),
        "contended compose_and_present must still block transfer"
    );
    assert_eq!(
        FOCUS_REPORTS.load(Ordering::Relaxed),
        0,
        "contended borrow must leave the focus diagnostic pending"
    );
    assert_eq!(wm::reentrancy_refusals(), refusals.wrapping_add(1));
    for _ in 0..3 {
        assert_eq!(compositor::present(), 0);
    }
    assert_eq!(FOCUS_REPORTS.load(Ordering::Relaxed), 1);
    assert_eq!(CURSOR_REPORTS.load(Ordering::Relaxed), 0);
    assert_eq!(
        wm::reentrancy_refusals(),
        refusals.wrapping_add(1),
        "reporting must not re-enter a live borrow"
    );
    assert_eq!(
        compositor::transfer_calls(),
        before,
        "consuming log debt must not reopen transfer"
    );

    assert!(wm::begin_initial_paint(report_setup));
    let refusals_cursor = wm::reentrancy_refusals();
    let refusal = wm::refuse_cursor_visible_borrow_for_test();
    wm::set_cursor_visible(true);
    drop(refusal);
    assert_eq!(wm::reentrancy_refusals(), refusals_cursor.wrapping_add(1));
    for _ in 0..3 {
        assert_eq!(compositor::present(), 0);
    }
    assert_eq!(CURSOR_REPORTS.load(Ordering::Relaxed), 1);
    assert_eq!(FOCUS_REPORTS.load(Ordering::Relaxed), 1);
    assert_eq!(
        wm::reentrancy_refusals(),
        refusals_cursor.wrapping_add(1),
        "reporting must not re-enter a live borrow"
    );
    assert_eq!(
        compositor::transfer_calls(),
        before,
        "consuming log debt must not reopen transfer"
    );
}

fn bar_pixels(bar: WinId) -> Vec<u32> {
    wm::with_window_surface(bar, |surface| surface.words().to_vec()).expect("bar surface")
}

fn assert_terminal_refusal_pixels(bar: WinId, text: &str) {
    let actual = bar_pixels(bar);
    let client = wm::window_client_rect(bar).expect("bar client");
    let (w, h) = (client.w as usize, client.h as usize);
    let look = look::Look::DEFAULT;
    let mut expected = vec![look.bar_bg.to_pixel(FMT); w * h];
    let mut surface = aios_text_render::Surface::new(&mut expected, w, h, w, FMT)
        .expect("expected bar");
    // Both messages fit at scale 2 on the real host session's 1280-wide bar.
    look::draw_text(&mut surface, topbar::PAD_X, (h - 2 * look::GLYPH_PX) / 2,
        text, look.bar_fg, 2);
    assert_eq!(actual, expected, "the visible bar must contain the exact refusal and retry hint");
}

#[test]
fn terminal_reopen_refusal_is_visible_in_bar_and_preserves_ownership() {
    let lock = host_lock();
    let cleanup = SessionCleanup;
    boot_test_session();
    let bar = session::bar_window();
    let baseline = bar_pixels(bar);
    let initial_count = wm::window_count();
    let original = session::terminal_window();
    assert_eq!(session::route_key(b'\t'), None);
    assert_eq!(session::route_key(b'1'), None);
    assert!(!session::terminal_window().is_valid());
    assert!(wm::window_rect(original).is_none());
    assert_eq!(bar_pixels(bar), baseline, "ordinary close does not change the bar");
    // Another frame can overlap the bar (for example after a user drags it).
    // The refusal must raise the existing bar without taking this frame's focus.
    let covering = wm::create_window("overlap", Rect::new(0, 0, 240, 100)).expect("overlapping frame");
    let closed_count = wm::window_count();
    assert_eq!(closed_count, initial_count);
    assert_eq!(wm::set_pointer(topbar::PAD_X as i32 + 2, 6).hover, Some(covering));
    wm::set_pointer(1200, 700);
    let previous_focus = wm::focused();

    assert_eq!(session::route_key(b'\t'), None);
    let menu = session::menu_window();
    assert!(menu.is_valid());
    let refusal = compositor::refuse_allocations();
    assert_eq!(session::route_key(b'1'), None);
    assert!(!session::terminal_window().is_valid());
    assert!(!session::menu_window().is_valid());
    assert!(wm::window_rect(menu).is_none());
    assert_eq!(wm::window_count(), closed_count, "no terminal or notice window is published");
    assert_eq!(wm::focused(), previous_focus, "refusal does not steal focus");
    assert!(session::is_running());
    assert_terminal_refusal_pixels(bar, "Terminal refused: out of memory; Tab, 1 retries");
    let notice = bar_pixels(bar);
    let changed = notice.iter().zip(&baseline).position(|(new, old)| new != old)
        .expect("the refusal changes the bar pixels");
    let width = wm::window_client_rect(bar).expect("bar client").w as usize;
    assert_eq!(wm::back_buffer_pixel(changed % width, changed / width), Some(notice[changed]),
        "a changed notice pixel reaches the composed frame");
    assert_eq!(wm::set_pointer(topbar::PAD_X as i32 + 2, 6).hover, Some(bar),
        "the refusal bar is above the overlapping frame");
    session::service();
    assert_eq!(bar_pixels(bar), notice, "idle service does not erase the refusal");
    assert_eq!(session::route_key(b'x'), Some(b'x'), "no invisible launcher owns input");
    drop(refusal);
    drop(cleanup);
    drop(lock);
}

#[test]
fn terminal_reopen_notice_retries_a_busy_bar_and_clears_after_success() {
    let lock = host_lock();
    let cleanup = SessionCleanup;
    boot_test_session();
    let bar = session::bar_window();
    let baseline = bar_pixels(bar);
    let initial_count = wm::window_count();
    assert_eq!(session::route_key(b'\t'), None);
    assert_eq!(session::route_key(b'1'), None);
    assert_eq!(session::route_key(b'\t'), None);
    let menu = session::menu_window();

    // Hold the real global compositor borrow. Creation and the immediate bar
    // paint refuse; the next service must retry after the borrow is released.
    assert!(wm::with_window_surface(bar, |_| {
        assert_eq!(session::route_key(b'1'), None);
    }).is_some());
    assert!(!session::terminal_window().is_valid());
    assert_eq!(bar_pixels(bar), baseline, "a refused paint did not touch the borrowed surface");
    // The user can reopen the retry menu before service gets its next turn.
    assert_eq!(session::route_key(b'\t'), None);
    let retry_menu = session::menu_window();
    assert!(retry_menu.is_valid());
    assert_ne!(retry_menu, menu);
    session::service();
    assert!(wm::window_rect(menu).is_none());
    assert_eq!(session::menu_window(), retry_menu);
    assert_eq!(wm::popup_active(retry_menu), Some(true), "raising the notice must not dismiss the retry menu");
    assert_eq!(wm::window_count(), initial_count);
    assert_terminal_refusal_pixels(bar, "Terminal refused: window manager unavailable; Tab, 1 retries");

    assert_eq!(session::route_key(b'1'), None);
    let terminal = session::terminal_window();
    assert!(terminal.is_valid());
    assert_eq!(wm::focused(), Some(terminal));
    assert_eq!(wm::window_count(), initial_count);
    assert!(!session::menu_window().is_valid());
    assert_eq!(bar_pixels(bar), baseline, "successful retry restores the normal bar");
    session::service();
    assert_eq!(bar_pixels(bar), baseline);
    assert_eq!(session::terminal_window(), terminal, "service does not publish a duplicate terminal");
    drop(cleanup);
    drop(lock);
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

#[derive(Clone, Copy)]
struct RuntimeWireSample {
    status: u8,
    data: u8,
}

struct RuntimeWirePort {
    samples: std::cell::RefCell<std::collections::VecDeque<RuntimeWireSample>>,
    reads: std::cell::Cell<u32>,
    aux_published: std::cell::RefCell<Vec<u8>>,
    aux_errors: std::cell::Cell<u32>,
}

impl RuntimeWirePort {
    fn new(samples: &[RuntimeWireSample]) -> Self {
        Self {
            samples: std::cell::RefCell::new(samples.iter().copied().collect()),
            reads: std::cell::Cell::new(0),
            aux_published: std::cell::RefCell::new(Vec::new()),
            aux_errors: std::cell::Cell::new(0),
        }
    }

    fn read_status(&self) -> u8 {
        self.samples
            .borrow()
            .front()
            .map_or(0x00, |sample| sample.status)
    }

    fn read_data(&self) -> u8 {
        self.reads.set(self.reads.get() + 1);
        self.samples
            .borrow_mut()
            .pop_front()
            .expect("read_data with empty wire queue")
            .data
    }

    fn drain(
        &self,
        mouse_ready: bool,
        held: &mut u32,
        class: &mut aios_ps2kbd::Classifier,
        dec: &mut aios_ps2kbd::Decoder,
        queue: &mut aios_ps2kbd::InputQueue,
    ) {
        while !self.samples.borrow().is_empty() {
            let before = self.samples.borrow().len();
            aios_ps2kbd::scan_controller(
                16,
                mouse_ready,
                held,
                class,
                dec,
                queue,
                || self.read_status(),
                || self.read_data(),
                || {},
                |aux| self.aux_published.borrow_mut().push(aux),
                || self.aux_errors.set(self.aux_errors.get() + 1),
                || 1,
                |_| {},
            );
            // When `mouse_ready` holds an aux byte for one poll, a second poll
            // reclaims it through `TakeAux` so the stream always makes progress.
            if self.samples.borrow().len() == before {
                aios_ps2kbd::scan_controller(
                    16,
                    mouse_ready,
                    held,
                    class,
                    dec,
                    queue,
                    || self.read_status(),
                    || self.read_data(),
                    || {},
                    |aux| self.aux_published.borrow_mut().push(aux),
                    || self.aux_errors.set(self.aux_errors.get() + 1),
                    || 1,
                    |_| {},
                );
            }
            assert!(
                self.samples.borrow().len() < before,
                "scan_controller must drain every queued sample"
            );
        }
    }
}

const fn kbd_ok(data: u8) -> RuntimeWireSample {
    RuntimeWireSample {
        status: aios_ps2kbd::STATUS_OBF,
        data,
    }
}

const fn kbd_err(err_bits: u8, data: u8) -> RuntimeWireSample {
    RuntimeWireSample {
        status: aios_ps2kbd::STATUS_OBF | err_bits,
        data,
    }
}

const fn aux_ok(data: u8) -> RuntimeWireSample {
    RuntimeWireSample {
        status: aios_ps2kbd::STATUS_OBF | aios_ps2kbd::STATUS_AUX,
        data,
    }
}

fn collect_shell_bytes(queue: &mut aios_ps2kbd::InputQueue) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(ev) = queue.pop() {
        if let aios_ps2kbd::InputEvent::Key(kev) = ev {
            if let Some(byte) = aios_ps2kbd::shell_byte(kev) {
                out.push(byte);
            }
        }
    }
    out
}

#[test]
fn i8042_parity_and_timeout_status_errors_drop_corrupt_bytes_and_resync_prefixes() {
    // Guest-shared self-check invariant must remain green unchanged.
    assert_eq!(aios_ps2kbd::self_check(), Ok(()));

    let mut held = 0u32;
    let mut class = aios_ps2kbd::Classifier::new();
    let mut dec = aios_ps2kbd::Decoder::new();
    let mut queue = aios_ps2kbd::InputQueue::new();

    // 1. Parity (`0x80`), timeout (`0x40`), and combined (`0xC0`) status errors
    //    carrying dangerous make codes (`Enter`, `LShift`, `LCtrl`, `LAlt`,
    //    `CapsLock`, `'a'`) must still drain `0x60` (`reads == 6`), emit zero
    //    phantom events, and leave all modifiers clear.
    let corrupt_burst = RuntimeWirePort::new(&[
        kbd_err(aios_ps2kbd::STATUS_PARITY, 0x1C),  // corrupt Enter
        kbd_err(aios_ps2kbd::STATUS_TIMEOUT, 0x2A), // corrupt LShift make
        kbd_err(aios_ps2kbd::STATUS_PARITY, 0x1D),  // corrupt LCtrl make
        kbd_err(aios_ps2kbd::STATUS_TIMEOUT, 0x38), // corrupt LAlt make
        kbd_err(aios_ps2kbd::STATUS_ERROR_MASK, 0x3A), // corrupt CapsLock make
        kbd_err(aios_ps2kbd::STATUS_PARITY, 0x1E),  // corrupt 'a' make
    ]);
    corrupt_burst.drain(true, &mut held, &mut class, &mut dec, &mut queue);
    assert_eq!(corrupt_burst.reads.get(), 6, "0x60 latch was drained for every errored byte");
    assert_eq!(class.status_errors(), 6);
    assert!(queue.is_empty(), "corrupt bytes must never queue phantom key events");
    assert_eq!(dec.mods(), Modifiers::default());
    assert!(!dec.pending_prefix());

    // 2. An `0xE0` or partial `0xE1` Pause prefix whose payload byte suffers a
    //    parity or timeout error must resync (`!pending_prefix()`) so the next
    //    valid `'a'` (`0x1E, 0x9E`) decodes as lowercase `'a'` rather than being
    //    swallowed as `E0 1E` (`Key::Unknown`), whereas an interleaved valid
    //    mouse byte (`STATUS_AUX`) must NOT clobber an active `0xE0` prefix.
    let interrupted_prefix = RuntimeWirePort::new(&[
        kbd_ok(0xE0),
        kbd_err(aios_ps2kbd::STATUS_PARITY, 0x1D), // lost extended payload; must not stick RCtrl
        kbd_ok(0x1E),                              // fresh 'a' press
        kbd_ok(0x9E),                              // 'a' release
        kbd_ok(0xE1),
        kbd_ok(0x1D),
        kbd_err(aios_ps2kbd::STATUS_TIMEOUT, 0x45), // lost Pause byte
        kbd_ok(0x30),                               // fresh 'b' press
        kbd_ok(0xB0),                               // 'b' release
        kbd_ok(0xE0),
        aux_ok(0x08), // interleaved aux byte must leave keyboard E0 prefix intact
        kbd_ok(0x48), // Up arrow press
        kbd_ok(0xE0),
        kbd_ok(0xC8), // Up arrow release
    ]);
    interrupted_prefix.drain(true, &mut held, &mut class, &mut dec, &mut queue);
    assert_eq!(class.status_errors(), 8);
    assert_eq!(interrupted_prefix.aux_published.borrow().as_slice(), &[0x08]);
    assert_eq!(dec.mods(), Modifiers::default());
    assert!(!dec.pending_prefix());

    let mut events = Vec::new();
    while let Some(aios_ps2kbd::InputEvent::Key(ev)) = queue.pop() {
        events.push((ev.key, ev.action, aios_ps2kbd::shell_byte(ev)));
    }
    assert_eq!(
        events,
        vec![
            (Key::A, Action::Press, Some(b'a')),
            (Key::A, Action::Release, None),
            (Key::B, Action::Press, Some(b'b')),
            (Key::B, Action::Release, None),
            (Key::Up, Action::Press, None),
            (Key::Up, Action::Release, None),
        ]
    );
}

#[test]
fn runtime_stray_protocol_bytes_and_hot_reset_0xaa_never_emit_phantom_keys_or_stick_modifiers() {
    let mut held = 0u32;
    let mut class = aios_ps2kbd::Classifier::new();
    let mut dec = aios_ps2kbd::Decoder::new();
    let mut queue = aios_ps2kbd::InputQueue::new();

    // Unsolicited runtime replies:
    // - `0xAA` BAT self-test complete after a keyboard hot-reset (while LShift is idle),
    // - `0xFA` unsolicited ACK, `0xFE` Resend, `0xFC`/`0xFD` BAT failure, `0xEE` Echo
    //   (both idle and interrupting `0xE0` / `0xE1` prefixes),
    // - `0x00` and `0xFF` overrun bytes (including mid-`0xE1` Pause),
    // followed by `LShift` + `'k'` (`0x2A, 0x25, 0xA5, 0xAA`) and `'m'` (`0x32, 0xB2`).
    let port = RuntimeWirePort::new(&[
        kbd_ok(0xAA), // hot-reset BAT pass while LShift is not down
        kbd_ok(0xFA), // unsolicited ACK
        kbd_ok(0xFE), // unsolicited Resend
        kbd_ok(0xE0),
        kbd_ok(0xFE), // Resend interrupting E0 prefix
        kbd_ok(0xFC), // BAT failure
        kbd_ok(0xFD), // BAT failure
        kbd_ok(0xE1),
        kbd_ok(0x1D),
        kbd_ok(0xFA), // ACK interrupting E1 Pause prefix
        kbd_ok(0xEE), // Echo
        kbd_ok(0xE1),
        kbd_ok(0x1D),
        kbd_ok(0xFF), // Overrun interrupting E1 Pause prefix (counted once, not twice)
        kbd_ok(0x00), // Overrun idle
        kbd_ok(0x2A), // LShift press
        kbd_ok(0x25), // 'K' press
        kbd_ok(0xA5), // 'K' release
        kbd_ok(0xAA), // LShift break (0xAA still releases held LShift!)
        kbd_ok(0x32), // 'm' press
        kbd_ok(0xB2), // 'm' release
    ]);
    port.drain(false, &mut held, &mut class, &mut dec, &mut queue);

    assert_eq!(
        class.protocol_dropped(),
        7,
        "0xFA, 0xFE, 0xFE, 0xFC, 0xFD, 0xFA, 0xEE are filtered before decoding"
    );
    assert_eq!(
        dec.malformed(),
        2,
        "mid-E1 0xFF and idle 0x00 each count once in malformed()"
    );
    assert_eq!(
        dec.spurious_releases(),
        1,
        "only the idle 0xAA BAT byte counts as an unmatched LShift break"
    );
    assert_eq!(dec.mods(), Modifiers::default());
    assert!(!dec.pending_prefix());
    assert_eq!(collect_shell_bytes(&mut queue), b"Km");
}

#[test]
fn unmatched_sibling_break_does_not_release_held_control() {
    let mut dec = aios_ps2kbd::Decoder::new();
    assert!(dec.push(0xE0).is_none());
    assert_eq!(dec.push(0x1D).unwrap().key, Key::RCtrl);
    assert!(dec.push(0x9D).is_none()); // unmatched left-control break
    assert!(dec.is_down(Key::RCtrl));
    assert!(dec.push(0xE0).is_none());
    let release = dec.push(0x9D).unwrap();
    assert_eq!((release.key, release.action), (Key::RCtrl, Action::Release));
    assert!(!dec.is_down(Key::RCtrl));
}

#[test]
fn stray_f0_does_not_consume_the_next_valid_key() {
    let mut dec = aios_ps2kbd::Decoder::new();
    assert!(dec.push(0xF0).is_none());
    let press = dec.push(0x1E).unwrap();
    assert_eq!((press.key, press.action), (Key::A, Action::Press));
    let release = dec.push(0x9E).unwrap();
    assert_eq!((release.key, release.action), (Key::A, Action::Release));
}

#[test]
fn command_reply_waits_take_precedence_over_idle_protocol_filter() {
    use aios_ps2kbd::{Class, Classifier, STATUS_AUX, STATUS_OBF};
    let mut class = Classifier::new();
    class.arm_ack();
    assert_eq!(class.classify(STATUS_OBF | STATUS_AUX, 0xFA), Class::Aux(0xFA));
    assert_eq!(class.classify(STATUS_OBF, 0xFA), Class::Ack);
    class.arm_controller();
    assert_eq!(class.classify(STATUS_OBF, 0xFE), Class::Controller(0xFE));
    class.arm_ack();
    assert_eq!(class.classify(STATUS_OBF, 0xFE), Class::AckMismatch(0xFE));
    assert_eq!(class.classify(STATUS_OBF, 0xFA), Class::Protocol(0xFA));
}

#[test]
fn nonscan_overrun_during_pause_counts_once_and_keeps_held_shift() {
    for byte in [0x00, 0xFF] {
        let mut dec = aios_ps2kbd::Decoder::new();
        assert!(dec.push(0x2A).is_some());
        assert!(dec.push(0xE1).is_none());
        assert!(dec.push(0x1D).is_none());
        let before = dec.malformed();
        assert!(dec.push(byte).is_none());
        assert_eq!(dec.malformed(), before + 1);
        assert!(!dec.pending_prefix());
        assert!(dec.is_down(Key::LShift));
        assert_eq!(dec.push(0xAA).unwrap().action, Action::Release);
    }
}

/// `session` asks the compositor glue to boot and to present. Installing and
/// presenting against the real window manager lets session tests run `boot`.
mod compositor {
    use super::wm;

    std::thread_local! {
        static REFUSE_ALLOCATIONS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        static TRANSFER_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    struct SessionPixels;
    static SESSION_PIXELS: SessionPixels = SessionPixels;

    impl wm::PixelAllocator for SessionPixels {
        fn alloc(&self, words: usize) -> Option<wm::PixelBuf> {
            if REFUSE_ALLOCATIONS.with(|refuse| refuse.get()) {
                return None;
            }
            wm::HEAP_PIXELS.alloc(words)
        }

        unsafe fn free(&self, buf: wm::PixelBuf) {
            // SAFETY: successful allocations above delegate to this allocator.
            unsafe { wm::HEAP_PIXELS.free(buf) };
        }
    }

    pub struct AllocationRefusal;
    pub fn refuse_allocations() -> AllocationRefusal {
        REFUSE_ALLOCATIONS.with(|refuse| assert!(!refuse.replace(true)));
        AllocationRefusal
    }
    impl Drop for AllocationRefusal {
        fn drop(&mut self) {
            REFUSE_ALLOCATIONS.with(|refuse| refuse.set(false));
        }
    }

    pub fn init_from_graphics() -> Result<wm::Startup, &'static str> {
        let desc = crate::graphics::descriptor().ok_or("compositor refused host screen")?;
        wm::init_with_ownership(super::screen(desc.width, desc.height), &SESSION_PIXELS)
            .map_err(|_| "compositor refused host screen")
    }

    pub fn present() -> usize {
        wm::compose_and_present(|report, _, _| {
            TRANSFER_CALLS.with(|calls| calls.set(calls.get() + 1));
            report.pixels
        })
    }

    pub fn transfer_calls() -> usize {
        TRANSFER_CALLS.with(|calls| calls.get())
    }
}

/// The numbers `session` formats into the bar and sysinfo window.
mod info {
    use std::cell::Cell;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct WallClock {
        pub hour: u8,
        pub minute: u8,
        pub second: u8,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct SystemInfo {
        pub uptime_secs: u64,
        pub cpu_online: u32,
        pub cpu_total: u32,
        pub mem_total_kb: u64,
        pub mem_used_kb: u64,
        pub clock: Option<WallClock>,
    }

    const EMPTY: SystemInfo = SystemInfo {
        uptime_secs: 0,
        cpu_online: 0,
        cpu_total: 0,
        mem_total_kb: 0,
        mem_used_kb: 0,
        clock: None,
    };

    thread_local! {
        static CURRENT: Cell<SystemInfo> = const { Cell::new(EMPTY) };
    }

    pub struct SnapshotGuard;

    impl Drop for SnapshotGuard {
        fn drop(&mut self) {
            CURRENT.with(|c| c.set(EMPTY));
        }
    }

    pub fn arm_for_test(snapshot: SystemInfo) -> SnapshotGuard {
        CURRENT.with(|c| c.set(snapshot));
        SnapshotGuard
    }

    pub fn set_for_test(snapshot: SystemInfo) {
        CURRENT.with(|c| c.set(snapshot));
    }

    pub fn read() -> SystemInfo {
        CURRENT.with(Cell::get)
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

#[test]
fn startup_grant_reservation_refuses_before_taking_references() {
    let mut called = false;
    let result = spawn_refs::reserve(3, |refs, count| {
        called = true;
        assert!(refs.is_empty());
        assert_eq!(count, 3);
        Err(())
    });
    assert!(called);
    assert_eq!(
        result.unwrap_err(),
        "startup grant bookkeeping allocation failed"
    );
}

#[test]
fn startup_grant_reservation_fits_every_memory_reference() {
    let mut refs = spawn_refs::reserve(3, |refs, count| {
        refs.try_reserve_exact(count).map_err(|_| ())
    })
    .expect("reservation");
    let capacity = refs.capacity();
    for id in [11, 22, 33] {
        refs.push(id);
    }
    assert_eq!(refs, [11, 22, 33]);
    assert_eq!(refs.capacity(), capacity);
}

// Mount the actual no_std driver core, including its existing ownership
// tests, under the host selection already used for desktop tests.
#[path = "../../drivers/virtio-block/src/lib.rs"]
mod virtio_block;


#[path = "../../kernel/src/input/aux_service.rs"]
mod aux_service;

#[test]
fn unavailable_mouse_discards_aux_bytes_within_budget_and_preserves_keys() {
    use aios_ps2kbd::{InputEvent, InputQueue, MouseDecoder};
    use std::collections::VecDeque;
    let mut bytes: VecDeque<_> = [(0x09, false), (4, false), (0, false),
                                  (0x08, false), (2, false), (0, false)].into();
    let mut decoder = MouseDecoder::new();
    let mut queue = InputQueue::new();
    let key_event = key(Key::Q, Action::Press, false);
    queue.push(InputEvent::Key(key_event));
    let mut packets = Vec::new();
    // Prime a partial packet through the ready path before readiness is lost.
    let mut prefix = [(0x09, false)].into_iter();
    assert_eq!(aux_service::drain(1, true, &mut decoder, || prefix.next(),
                                  |packet| packets.push(packet)), 0);
    assert_eq!(decoder.packets(), 0);
    let dropped = aux_service::drain(3, false, &mut decoder, || bytes.pop_front(),
                                     |packet| packets.push(packet));
    assert_eq!(dropped, 3);
    assert_eq!(bytes.len(), 3);
    assert_eq!(queue.pop(), Some(InputEvent::Key(key_event)));
    assert_eq!(queue.pop(), None);
    assert_eq!(decoder.packets(), 0);
    assert!(packets.is_empty());
    assert_eq!(aux_service::drain(16, false, &mut decoder, || bytes.pop_front(),
                                  |packet| packets.push(packet)), 3);
    assert!(bytes.is_empty());
    assert!(packets.is_empty());
    // Without resync on discard these bytes would complete the old packet.
    let mut stale_tail = [(1, false), (2, false)].into_iter();
    assert_eq!(aux_service::drain(2, true, &mut decoder, || stale_tail.next(),
                                  |packet| packets.push(packet)), 0);
    assert_eq!(decoder.packets(), 0);
    assert!(packets.is_empty());
    assert_eq!(queue.pop(), None);
}

#[test]
fn ready_mouse_decodes_packet_after_resync() {
    use aios_ps2kbd::{MouseDecoder, MousePacket};
    let mut bytes = [(0x08, false), (0, true), (0x09, false), (4, false), (0, false)]
        .into_iter();
    let mut decoder = MouseDecoder::new();
    let mut packets = Vec::new();
    assert_eq!(aux_service::drain(16, true, &mut decoder, || bytes.next(),
                                  |packet| packets.push(packet)), 0);
    assert_eq!(packets, [MousePacket { dx: 4, dy: 0, buttons: 1 }]);
}


#[test]
fn wrong_irq12_destination_is_refused_before_unmask_and_disarms_mouse() {
    let ctrl = FakeI8042::new(FakeMouseReply::Ack, true);
    {
        let mut state = ctrl.state.borrow_mut();
        state.ioapic.bsp_apic_id = 42;
        state.ioapic.hi = 0; // hardware readback did not retain the destination
    }
    let report = ctrl.run_bring_up();
    assert!(report.ready);
    assert!(!report.mouse_ready);
    assert_eq!(report.reason, "ok");
    assert_eq!(report.mouse_reason, "irq12 destination");
    assert!(report.controller_isolated);
    let state = ctrl.state.borrow();
    assert_eq!(state.ioapic.unmask_calls, 0);
    assert_ne!(state.ioapic.lo & aios_ps2kbd::IOAPIC_REDIR_MASKED, 0);
    assert!(!state.mouse_streaming);
    assert_eq!(state.mouse_disable_cmds, 1);
    drop(state);

    ctrl.push_kbd_bytes(&[0x1e]);
    let mut queue = aios_ps2kbd::InputQueue::new();
    ctrl.scan_into(report.mouse_ready, &mut queue);
    let key = only_key(&mut queue);
    assert_eq!(key.key, aios_ps2kbd::Key::A);
    assert_eq!(key.action, aios_ps2kbd::Action::Press);

    let good = FakeI8042::new(FakeMouseReply::Ack, true);
    {
        let mut state = good.state.borrow_mut();
        state.ioapic.bsp_apic_id = 42;
        state.ioapic.hi = 42 << 24;
    }
    let report = good.run_bring_up();
    assert!(report.ready && report.mouse_ready);
    assert_eq!(good.state.borrow().ioapic.unmask_calls, 1);
}

#[test]
fn wrong_irq12_destination_with_failed_aux_cleanup_stays_fail_closed() {
    let ctrl = FakeI8042::new(FakeMouseReply::Ack, true);
    {
        let mut state = ctrl.state.borrow_mut();
        state.ioapic.bsp_apic_id = 42;
        state.ioapic.hi = 0;
        state.f5_reply = FakeF5Reply::Timeout;
    }
    let report = ctrl.run_bring_up();
    assert!(!report.ready);
    assert!(!report.mouse_ready);
    assert!(report.controller_isolated);
    assert_eq!(report.mouse_reason, "irq12 destination");
    assert_eq!(report.reason, "aux disarm f5 timeout");
    assert_eq!(ctrl.state.borrow().ioapic.unmask_calls, 0);
}

#[test]
fn irq12_destination_validation_accepts_bsp_zero_and_nonzero() {
    use aios_ps2kbd::{verify_masked_irq12_destination, MaskedIrq12Outcome, IOAPIC_REDIR_MASKED};
    let masked = MaskedIrq12Outcome::VerifiedMasked { lo: IOAPIC_REDIR_MASKED | 0x43 };
    for id in [0u8, 42, 254] {
        assert_eq!(verify_masked_irq12_destination(masked, id, || u32::from(id) << 24), masked);
        assert!(matches!(verify_masked_irq12_destination(masked, id, || u32::from(id.wrapping_add(1)) << 24),
            MaskedIrq12Outcome::Refused { reason: "irq12 destination", .. }));
    }
    let refused = MaskedIrq12Outcome::Refused { reason: "irq12 route", lo: IOAPIC_REDIR_MASKED };
    assert_eq!(verify_masked_irq12_destination(refused, 0, || panic!("low-word refusal must not read high")), refused);
}

#[test]
fn madt_overrides_drop_harmless_repeats_keep_late_entries_and_isolate_conflicts() {
    use crate::boot_interrupt_tests::boot_policy::{interrupt_override, madt_bytes};
    use crate::boot_interrupt_tests::topology::{
        parse_records_with_reserve, InterruptOverride, OverrideTable, RouteOverride, MAX_OVERRIDES,
        MAX_REFUSED_HIGH,
    };

    let build_madt = |records: &[u8]| {
        let mut bytes = vec![0u8; 44];
        bytes[..4].copy_from_slice(b"APIC");
        bytes[8] = 1;
        bytes[36..40].copy_from_slice(&0xfee0_0000u32.to_le_bytes());
        // First I/O APIC at 0xfec0_0000, GSI base 0.
        bytes.extend_from_slice(&[1, 12, 2, 0, 0, 0, 0xc0, 0xfe, 0, 0, 0, 0]);
        bytes.extend_from_slice(records);
        let len = bytes.len() as u32;
        bytes[4..8].copy_from_slice(&len.to_le_bytes());
        bytes[9] = 0u8.wrapping_sub(bytes.iter().fold(0u8, |s, &b| s.wrapping_add(b)));
        bytes
    };
    let iso = |source: u8, gsi: u32, flags: u16| {
        let mut rec = [2u8, 10, 0, source, 0, 0, 0, 0, 0, 0];
        rec[4..8].copy_from_slice(&gsi.to_le_bytes());
        rec[8..10].copy_from_slice(&flags.to_le_bytes());
        rec
    };

    // 1. >16 identical/harmless repeated overrides followed by late relevant
    // overrides for IRQ1 and IRQ12 must NOT halt boot; duplicates are dropped
    // and both late overrides are retained and applied.
    let mut repeated_plus_late = Vec::new();
    for _ in 0..20 {
        repeated_plus_late.extend_from_slice(&iso(0, 2, 0));
    }
    repeated_plus_late.extend_from_slice(&iso(1, 1, 0x0d));
    repeated_plus_late.extend_from_slice(&iso(12, 12, 0x0f));
    let raw = build_madt(&repeated_plus_late);
    let admitted = madt_bytes(Some(&raw)).expect("harmless repeats must not halt boot");
    let info = parse_records_with_reserve(admitted, 0xfee0_0000, interrupt_override, |_| Ok(()))
        .unwrap()
        .unwrap();
    assert_eq!(info.interrupt_overrides.len(), 3);
    let table = OverrideTable::from_overrides(&info.interrupt_overrides);
    assert_eq!(table.lookup(2), RouteOverride::Flags(0));
    assert_eq!(table.lookup(1), RouteOverride::Flags(0x0d));
    assert_eq!(table.lookup(12), RouteOverride::Flags(0x0f));
    assert_eq!(table.lookup(5), RouteOverride::Default);

    // 2. 16 distinct consistent ISA overrides plus repeated 17th/18th entries
    // stay completely usable (no regression vs B69).
    let mut sixteen_plus_dups = Vec::new();
    for src in 0u8..16 {
        let gsi = if src == 0 { 2 } else { u32::from(src) };
        let flags = if src == 12 { 0x05 } else { 0 };
        sixteen_plus_dups.extend_from_slice(&iso(src, gsi, flags));
    }
    sixteen_plus_dups.extend_from_slice(&iso(0, 2, 0));
    sixteen_plus_dups.extend_from_slice(&iso(12, 12, 0x05));
    let raw_18 = build_madt(&sixteen_plus_dups);
    let admitted_18 = madt_bytes(Some(&raw_18)).expect("16 distinct + duplicates remain usable");
    let info_18 =
        parse_records_with_reserve(admitted_18, 0xfee0_0000, interrupt_override, |_| Ok(()))
            .unwrap()
            .unwrap();
    assert_eq!(info_18.interrupt_overrides.len(), 16);
    let table_18 = OverrideTable::from_overrides(&info_18.interrupt_overrides);
    assert_eq!(table_18.lookup(2), RouteOverride::Flags(0));
    assert_eq!(table_18.lookup(12), RouteOverride::Flags(0x05));
    assert_eq!(table_18.lookup(15), RouteOverride::Flags(0));

    // 3. Even if OverrideTable::from_overrides receives raw un-deduplicated
    // duplicates > MAX_OVERRIDES, it never truncates before a late override.
    let mut raw_slice = Vec::new();
    for _ in 0..(MAX_OVERRIDES + 4) {
        raw_slice.push(InterruptOverride { bus: 0, source: 0, global_vector: 2, flags: 0 });
    }
    raw_slice.push(InterruptOverride { bus: 0, source: 12, global_vector: 12, flags: 0x0f });
    let table_raw = OverrideTable::from_overrides(&raw_slice);
    assert_eq!(table_raw.lookup(2), RouteOverride::Flags(0));
    assert_eq!(table_raw.lookup(12), RouteOverride::Flags(0x0f));

    // 4. Conflicting overrides isolate ONLY the affected GSI(s) rather than
    // halting boot: unrelated routes (IRQ1/IRQ2/IRQ12) remain unaffected.
    let unrouted_conflict = [iso(9, 9, 0x05), iso(9, 9, 0x0f), iso(12, 12, 0x0f)].concat();
    let raw_uc = build_madt(&unrouted_conflict);
    let adm_uc = madt_bytes(Some(&raw_uc)).expect("unrelated conflict must not halt boot");
    let info_uc = parse_records_with_reserve(adm_uc, 0xfee0_0000, interrupt_override, |_| Ok(()))
        .unwrap()
        .unwrap();
    let tbl_uc = OverrideTable::from_overrides(&info_uc.interrupt_overrides);
    assert_eq!(tbl_uc.lookup(9), RouteOverride::Refused);
    assert_eq!(tbl_uc.lookup(12), RouteOverride::Flags(0x0f));
    assert_eq!(tbl_uc.lookup(1), RouteOverride::Default);

    // Same ISA source mapped to two different GSIs refuses both target GSIs only.
    let split_source = [iso(0, 2, 0), iso(0, 3, 0)].concat();
    let raw_ss = build_madt(&split_source);
    let info_ss = parse_records_with_reserve(
        madt_bytes(Some(&raw_ss)).unwrap(),
        0xfee0_0000,
        interrupt_override,
        |_| Ok(()),
    )
    .unwrap()
    .unwrap();
    let tbl_ss = OverrideTable::from_overrides(&info_ss.interrupt_overrides);
    assert_eq!(tbl_ss.lookup(2), RouteOverride::Refused);
    assert_eq!(tbl_ss.lookup(3), RouteOverride::Refused);
    assert_eq!(tbl_ss.lookup(12), RouteOverride::Default);

    // Two sources targeting the same GSI with conflicting flags refuse only that GSI,
    // leaving fixed GSIs 1, 2, and 12 unaffected (including ISA3/ISA4 at GSI 20).
    let same_gsi_conflict = [iso(0, 2, 0x05), iso(2, 2, 0x0f)].concat();
    let raw_sg = build_madt(&same_gsi_conflict);
    let info_sg = parse_records_with_reserve(
        madt_bytes(Some(&raw_sg)).unwrap(),
        0xfee0_0000,
        interrupt_override,
        |_| Ok(()),
    )
    .unwrap()
    .unwrap();
    let tbl_sg = OverrideTable::from_overrides(&info_sg.interrupt_overrides);
    assert_eq!(tbl_sg.lookup(2), RouteOverride::Refused);
    assert_eq!(tbl_sg.lookup(1), RouteOverride::Default);
    assert_eq!(tbl_sg.lookup(12), RouteOverride::Default);

    let unrelated_gsi20 = [iso(3, 20, 0x05), iso(4, 20, 0x0f)].concat();
    let raw_g20 = build_madt(&unrelated_gsi20);
    let info_g20 = parse_records_with_reserve(
        madt_bytes(Some(&raw_g20)).unwrap(),
        0xfee0_0000,
        interrupt_override,
        |_| Ok(()),
    )
    .unwrap()
    .unwrap();
    let tbl_g20 = OverrideTable::from_overrides(&info_g20.interrupt_overrides);
    assert_eq!(tbl_g20.lookup(20), RouteOverride::Refused);
    assert_eq!(tbl_g20.lookup(1), RouteOverride::Default);
    assert_eq!(tbl_g20.lookup(2), RouteOverride::Default);
    assert_eq!(tbl_g20.lookup(12), RouteOverride::Default);

    // 5. Late conflict on GSI 12 past record #16 is detected and isolates GSI 12
    // without halting boot or disturbing GSI 1 or GSI 2.
    let mut late_conflict = Vec::new();
    for _ in 0..18 {
        late_conflict.extend_from_slice(&iso(0, 2, 0));
    }
    late_conflict.extend_from_slice(&iso(12, 12, 0x05));
    late_conflict.extend_from_slice(&iso(12, 12, 0x0f));
    let raw_lc = build_madt(&late_conflict);
    let info_lc = parse_records_with_reserve(
        madt_bytes(Some(&raw_lc)).unwrap(),
        0xfee0_0000,
        interrupt_override,
        |_| Ok(()),
    )
    .unwrap()
    .unwrap();
    let tbl_lc = OverrideTable::from_overrides(&info_lc.interrupt_overrides);
    assert_eq!(tbl_lc.lookup(12), RouteOverride::Refused);
    assert_eq!(tbl_lc.lookup(2), RouteOverride::Flags(0));
    assert_eq!(tbl_lc.lookup(1), RouteOverride::Default);

    // 6. Distinct overrides exceeding MAX_OVERRIDES:
    // (a) Low GSI overflow sets exact bit without touching unrelated GSIs.
    let mut over_low: Vec<InterruptOverride> = (20u32..36)
        .map(|gsi| InterruptOverride { bus: 1, source: 0, global_vector: gsi, flags: 0x05 })
        .collect();
    over_low.push(InterruptOverride { bus: 0, source: 12, global_vector: 12, flags: 0x0f });
    let tbl_ol = OverrideTable::from_overrides(&over_low);
    assert_eq!(tbl_ol.lookup(12), RouteOverride::Refused);
    assert_eq!(tbl_ol.lookup(20), RouteOverride::Flags(0x05));
    assert_eq!(tbl_ol.lookup(35), RouteOverride::Flags(0x05));
    assert_eq!(tbl_ol.lookup(1), RouteOverride::Default);

    // (b) High-GSI overflow up to MAX_REFUSED_HIGH tracks each overflowed GSI
    // individually, leaving unrelated unlisted high GSIs (e.g., 99) as Default.
    let mut over_high_exact: Vec<InterruptOverride> = (32u32..48)
        .map(|gsi| InterruptOverride { bus: 1, source: 0, global_vector: gsi, flags: 0x05 })
        .collect();
    over_high_exact.push(InterruptOverride { bus: 1, source: 0, global_vector: 48, flags: 0x05 });
    over_high_exact.push(InterruptOverride { bus: 1, source: 0, global_vector: 32, flags: 0x0f });
    let tbl_he = OverrideTable::from_overrides(&over_high_exact);
    assert_eq!(tbl_he.lookup(48), RouteOverride::Refused);
    assert_eq!(tbl_he.lookup(32), RouteOverride::Refused);
    assert_eq!(tbl_he.lookup(33), RouteOverride::Flags(0x05));
    assert_eq!(tbl_he.lookup(99), RouteOverride::Default);
    assert_eq!(tbl_he.lookup(1), RouteOverride::Default);
    assert_eq!(tbl_he.lookup(12), RouteOverride::Default);

    // (c) Exceeding MAX_REFUSED_HIGH additional overflowed high GSIs engages the
    // documented fail-closed backstop for unlisted high GSIs >= 32 while keeping
    // stored slots and unaffected low GSIs (< 32) usable.
    let mut over_high_cap = over_high_exact;
    for gsi in 49u32..(48 + MAX_REFUSED_HIGH as u32 + 1) {
        over_high_cap.push(InterruptOverride { bus: 1, source: 0, global_vector: gsi, flags: 0x05 });
    }
    let tbl_hc = OverrideTable::from_overrides(&over_high_cap);
    assert!(tbl_hc.refused_high_overflow);
    assert_eq!(tbl_hc.lookup(48), RouteOverride::Refused);
    assert_eq!(tbl_hc.lookup(99), RouteOverride::Refused);
    assert_eq!(tbl_hc.lookup(33), RouteOverride::Flags(0x05));
    assert_eq!(tbl_hc.lookup(1), RouteOverride::Default);
    assert_eq!(tbl_hc.lookup(12), RouteOverride::Default);

    // 7. Supplementary wiring check: ioapic routes apply_overrides, route_redirection,
    // unmask, and is_override_refused through OverrideTable without `.take(MAX_OVERRIDES)`.
    let ioapic_src = include_str!("../../kernel/src/arch/x86_64/ioapic.rs");
    assert!(ioapic_src.contains("OverrideTable::from_overrides(overrides)"));
    assert!(!ioapic_src.contains(".take(MAX_OVERRIDES)"));
    assert!(ioapic_src.contains("RouteOverride::Refused =>"));
    assert!(ioapic_src.contains("ioapic_write(0x10 + 2 * (global_irq - base), REDIR_MASKED)"));
    assert!(ioapic_src.contains("pub fn is_override_refused(global_irq: u32) -> bool"));
    assert!(ioapic_src.contains("snapshot_overrides().lookup(global_irq) == RouteOverride::Refused"));
}

#[test]
fn madt_large_distinct_override_walk_is_linear_and_catches_late_conflicts() {
    use crate::boot_interrupt_tests::boot_policy::{interrupt_override, madt_bytes};
    use crate::boot_interrupt_tests::topology::{
        parse_records_with_reserve, OverrideTable, RouteOverride, MAX_REFUSED_HIGH,
    };

    // Build a 500 KB checksum-valid MADT with 50,000 distinct Type-2 ISO records
    // for ISA source 0 (GSIs 100..50_100), followed by a late valid IRQ1 override
    // and two late conflicting IRQ12 overrides. Bounded one-pass parsing must stay
    // linear (retaining at most O(1) entries) and still catch every late record.
    let mut records = Vec::with_capacity(50_003 * 10);
    let push_iso = |buf: &mut Vec<u8>, source: u8, gsi: u32, flags: u16| {
        let mut rec = [2u8, 10, 0, source, 0, 0, 0, 0, 0, 0];
        rec[4..8].copy_from_slice(&gsi.to_le_bytes());
        rec[8..10].copy_from_slice(&flags.to_le_bytes());
        buf.extend_from_slice(&rec);
    };
    for gsi in 100u32..50_100 {
        push_iso(&mut records, 0, gsi, 0);
    }
    push_iso(&mut records, 1, 1, 0x0d);
    push_iso(&mut records, 12, 12, 0x05);
    push_iso(&mut records, 12, 12, 0x0f);

    let mut bytes = vec![0u8; 44];
    bytes[..4].copy_from_slice(b"APIC");
    bytes[8] = 1;
    bytes[36..40].copy_from_slice(&0xfee0_0000u32.to_le_bytes());
    bytes.extend_from_slice(&[1, 12, 2, 0, 0, 0, 0xc0, 0xfe, 0, 0, 0, 0]);
    bytes.extend_from_slice(&records);
    let len = bytes.len() as u32;
    bytes[4..8].copy_from_slice(&len.to_le_bytes());
    bytes[9] = 0u8.wrapping_sub(bytes.iter().fold(0u8, |s, &b| s.wrapping_add(b)));

    let admitted = madt_bytes(Some(&bytes)).expect("500 KB MADT admitted");
    let info = parse_records_with_reserve(admitted, 0xfee0_0000, interrupt_override, |_| Ok(()))
        .unwrap()
        .unwrap();
    // 1 initial src0 + MAX_REFUSED_HIGH refused high + 1 overflow trigger + 1 IRQ1 + 2 IRQ12.
    assert_eq!(info.interrupt_overrides.len(), 5 + MAX_REFUSED_HIGH);

    let table = OverrideTable::from_overrides(&info.interrupt_overrides);
    assert_eq!(table.lookup(100), RouteOverride::Refused);
    assert_eq!(table.lookup(101), RouteOverride::Refused);
    assert_eq!(table.lookup(50_099), RouteOverride::Refused);
    assert_eq!(table.lookup(1), RouteOverride::Flags(0x0d));
    assert_eq!(table.lookup(12), RouteOverride::Refused);
    assert_eq!(table.lookup(5), RouteOverride::Default);
}

#[test]
fn conflicting_madt_irq12_override_disarms_mouse_and_preserves_keyboard() {
    use crate::boot_interrupt_tests::boot_policy::{interrupt_override, madt_bytes};
    use crate::boot_interrupt_tests::topology::{
        parse_records_with_reserve, OverrideTable, RouteOverride,
    };

    // Build a checksum-valid MADT with conflicting GSI 12 overrides and drive
    // its policy refusal straight into real i8042 bring-up.
    let mut records = Vec::new();
    for flags in [0x05u16, 0x0fu16] {
        let mut rec = [2u8, 10, 0, 12, 0, 0, 0, 0, 0, 0];
        rec[4..8].copy_from_slice(&12u32.to_le_bytes());
        rec[8..10].copy_from_slice(&flags.to_le_bytes());
        records.extend_from_slice(&rec);
    }
    let mut madt = vec![0u8; 44];
    madt[..4].copy_from_slice(b"APIC");
    madt[8] = 1;
    madt[36..40].copy_from_slice(&0xfee0_0000u32.to_le_bytes());
    madt.extend_from_slice(&[1, 12, 2, 0, 0, 0, 0xc0, 0xfe, 0, 0, 0, 0]);
    madt.extend_from_slice(&records);
    let len = madt.len() as u32;
    madt[4..8].copy_from_slice(&len.to_le_bytes());
    madt[9] = 0u8.wrapping_sub(madt.iter().fold(0u8, |s, &b| s.wrapping_add(b)));

    let info = parse_records_with_reserve(
        madt_bytes(Some(&madt)).unwrap(),
        0xfee0_0000,
        interrupt_override,
        |_| Ok(()),
    )
    .unwrap()
    .unwrap();
    let table = OverrideTable::from_overrides(&info.interrupt_overrides);
    assert_eq!(table.lookup(12), RouteOverride::Refused);

    let ctrl = FakeI8042::new(FakeMouseReply::Ack, true);
    ctrl.state.borrow_mut().ioapic.override_refused =
        table.lookup(12) == RouteOverride::Refused;
    let report = ctrl.run_bring_up();
    assert!(report.ready, "keyboard must stay ready when masked GSI 12 policy refusal and aux disarm succeed");
    assert!(!report.mouse_ready);
    assert_eq!(report.reason, "ok");
    assert_eq!(report.mouse_reason, aios_ps2kbd::IRQ12_OVERRIDE_CONFLICT);
    assert!(report.controller_isolated);
    {
        let s = ctrl.state.borrow();
        assert_eq!(s.ioapic.unmask_calls, 0);
        assert_ne!(s.ioapic.lo & aios_ps2kbd::IOAPIC_REDIR_MASKED, 0);
        assert!(!s.mouse_streaming);
        assert_eq!(s.mouse_disable_cmds, 1);
    }

    // Polled keyboard continues decoding scancodes after mouse disarm.
    ctrl.push_kbd_bytes(&[0x1e]);
    let mut queue = aios_ps2kbd::InputQueue::new();
    ctrl.scan_into(report.mouse_ready, &mut queue);
    let key = only_key(&mut queue);
    assert_eq!(key.key, aios_ps2kbd::Key::A);
    assert_eq!(key.action, aios_ps2kbd::Action::Press);

    // If hardware fails to keep GSI 12 masked despite the policy refusal, bring-up
    // must still fail closed rather than leaving an unmasked line active.
    let unmasked = FakeI8042::new(FakeMouseReply::Ack, true);
    {
        let mut s = unmasked.state.borrow_mut();
        s.ioapic.override_refused = true;
        s.ioapic.route_leaves_unmasked = true;
    }
    let bad = unmasked.run_bring_up();
    assert!(!bad.ready);
    assert!(!bad.mouse_ready);
    assert_eq!(bad.reason, "irq12 mask");
    assert_eq!(unmasked.state.borrow().ioapic.unmask_calls, 0);

    // Supplementary wiring check: kernel i8042::prepare_mouse_irq12 passes
    // ioapic::is_override_refused(MOUSE_GSI) into classify_irq12_override_policy.
    let i8042 = include_str!("../../kernel/src/input/i8042.rs");
    let start = i8042.find("fn prepare_mouse_irq12()").expect("prepare_mouse_irq12");
    let rest = &i8042[start..];
    let prepare = &rest[..rest.find("\n}\n").unwrap_or(rest.len())];
    assert!(prepare.contains("classify_irq12_override_policy("));
    assert!(prepare.contains("is_override_refused(MOUSE_GSI)"));
}

#[test]
fn conflicting_madt_irq12_override_with_failed_aux_cleanup_stays_fail_closed() {
    // Aux F5 disable timeout during policy-refusal cleanup must fail closed.
    let timeout = FakeI8042::new(FakeMouseReply::Ack, true);
    {
        let mut s = timeout.state.borrow_mut();
        s.ioapic.override_refused = true;
        s.f5_reply = FakeF5Reply::Timeout;
    }
    let report = timeout.run_bring_up();
    assert!(!report.ready);
    assert!(!report.mouse_ready);
    assert!(report.controller_isolated);
    assert_eq!(report.mouse_reason, aios_ps2kbd::IRQ12_OVERRIDE_CONFLICT);
    assert_eq!(report.reason, "aux disarm f5 timeout");
    assert_eq!(timeout.state.borrow().ioapic.unmask_calls, 0);

    // Non-isolated controller during cleanup must also fail closed.
    let stuck = FakeI8042::new(FakeMouseReply::Ack, true);
    {
        let mut s = stuck.state.borrow_mut();
        s.ioapic.override_refused = true;
        s.cleanup_fault = CleanupFault::IbfOnEntry;
    }
    let stuck_report = stuck.run_bring_up();
    assert!(!stuck_report.ready);
    assert!(!stuck_report.mouse_ready);
    assert!(!stuck_report.controller_isolated);
    assert_eq!(stuck_report.mouse_reason, aios_ps2kbd::IRQ12_OVERRIDE_CONFLICT);
    assert_eq!(stuck.state.borrow().ioapic.unmask_calls, 0);
}

#[test]
fn madt_topology_rejects_one_byte_trailer() {
    // Defense-in-depth check on standalone `parse_records_with_reserve`; the live
    // boot path already refuses truncated tails earlier in `boot_policy::madt_bytes`.
    use crate::boot_interrupt_tests::boot_policy::interrupt_override;
    use crate::boot_interrupt_tests::topology::parse_records_with_reserve;

    let mut madt = vec![0u8; 44];
    madt[..4].copy_from_slice(b"APIC");
    madt[36..40].copy_from_slice(&0xfee0_0000u32.to_le_bytes());
    madt.extend_from_slice(&[1, 12, 2, 0, 0, 0, 0xc0, 0xfe, 0, 0, 0, 0]);
    let ok_info = parse_records_with_reserve(&madt, 0xfee0_0000, interrupt_override, |_| Ok(()))
        .unwrap()
        .unwrap();
    assert_eq!(ok_info.io_apics.len(), 1);

    madt.push(0x7f); // 1-byte truncated record header trailer
    let trailing = parse_records_with_reserve(&madt, 0xfee0_0000, interrupt_override, |_| Ok(()));
    assert!(matches!(trailing, Ok(None)));
}

#[test]
fn i8042_keyboard_bring_up_failure_branches_report_honest_reason_and_stay_off_aux() {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum KbdFault {
        FloatingStatus,
        IbfOnDisableKbd,
        IbfOnEnableKbd,
        IfaceCode(u8),
        IfaceObfTimeout,
        InitialModeObfTimeout,
        PostWriteModeObfTimeout,
        NoAckOnEnableScan,
        NackOnEnableScan(u8),
    }

    struct FaultKbd {
        fault: KbdFault,
        mode: u8,
        pending: Option<u8>,
        out: Option<u8>,
        read_mode_count: u32,
        writes: u32,
        disable_kbd_cmds: u32,
        enable_mouse_cmds: u32,
        ibf_stuck: bool,
    }

    impl FaultKbd {
        fn new(fault: KbdFault) -> Self {
            Self {
                fault,
                mode: aios_ps2kbd::MODE_KBD_INT | aios_ps2kbd::MODE_MOUSE_INT,
                pending: None,
                out: None,
                read_mode_count: 0,
                writes: 0,
                disable_kbd_cmds: 0,
                enable_mouse_cmds: 0,
                ibf_stuck: fault == KbdFault::IbfOnDisableKbd,
            }
        }

        fn read_status(&self) -> u8 {
            if self.fault == KbdFault::FloatingStatus {
                return 0xFF;
            }
            let mut status = if self.out.is_some() {
                aios_ps2kbd::STATUS_OBF
            } else {
                0
            };
            if self.ibf_stuck {
                status |= aios_ps2kbd::STATUS_IBF;
            }
            status
        }

        fn read_data(&mut self) -> u8 {
            let byte = self.out.take().expect("data read with OBF clear");
            if self.fault == KbdFault::IbfOnEnableKbd && self.read_mode_count == 2 {
                self.ibf_stuck = true;
            }
            byte
        }

        fn write_cmd(&mut self, cmd: u8) {
            self.writes += 1;
            self.pending = None;
            match cmd {
                aios_ps2kbd::CMD_DISABLE_KBD => {
                    self.disable_kbd_cmds += 1;
                    self.mode |= aios_ps2kbd::MODE_DISABLE_KBD;
                }
                aios_ps2kbd::CMD_ENABLE_KBD => {
                    self.mode &= !aios_ps2kbd::MODE_DISABLE_KBD;
                }
                aios_ps2kbd::CMD_DISABLE_MOUSE => {
                    self.mode |= aios_ps2kbd::MODE_DISABLE_MOUSE;
                }
                aios_ps2kbd::CMD_ENABLE_MOUSE => {
                    self.enable_mouse_cmds += 1;
                    self.mode &= !aios_ps2kbd::MODE_DISABLE_MOUSE;
                }
                aios_ps2kbd::CMD_IFACE_TEST => match self.fault {
                    KbdFault::IfaceCode(code) => self.out = Some(code),
                    KbdFault::IfaceObfTimeout => {}
                    _ => self.out = Some(0x00),
                },
                aios_ps2kbd::CMD_READ_MODE => {
                    self.read_mode_count += 1;
                    let drop_reply = (self.fault == KbdFault::InitialModeObfTimeout
                        && self.read_mode_count == 1)
                        || (self.fault == KbdFault::PostWriteModeObfTimeout
                            && self.read_mode_count == 2);
                    if !drop_reply {
                        self.out = Some(self.mode);
                    }
                }
                aios_ps2kbd::CMD_WRITE_MODE | aios_ps2kbd::CMD_WRITE_AUX => {
                    self.pending = Some(cmd);
                }
                other => panic!("unexpected command {other:#04x}"),
            }
        }

        fn write_data(&mut self, byte: u8) {
            self.writes += 1;
            match self.pending.take() {
                Some(aios_ps2kbd::CMD_WRITE_MODE) => self.mode = byte,
                Some(other) => panic!("unexpected aux write {other:#04x} byte {byte:#04x}"),
                None => {
                    assert_eq!(byte, aios_ps2kbd::KBD_ENABLE_SCAN);
                    match self.fault {
                        KbdFault::NoAckOnEnableScan => {}
                        KbdFault::NackOnEnableScan(reply) => self.out = Some(reply),
                        _ => self.out = Some(aios_ps2kbd::PS2_ACK),
                    }
                }
            }
        }
    }

    let run = |fault: KbdFault| {
        let ctrl = std::cell::RefCell::new(FaultKbd::new(fault));
        let report = aios_ps2kbd::bring_up_i8042(
            16,
            || ctrl.borrow().read_status(),
            || ctrl.borrow_mut().read_data(),
            |cmd| ctrl.borrow_mut().write_cmd(cmd),
            |byte| ctrl.borrow_mut().write_data(byte),
            || 0,
            |_| {},
            || panic!("prepare_irq12 must not run after keyboard init failure"),
            || panic!("unmask_irq12 must not run after keyboard init failure"),
        );
        (report, ctrl.into_inner())
    };

    // 1. Missing controller / floating bus (`status == 0xFF`): zero port writes.
    let (rep, st) = run(KbdFault::FloatingStatus);
    assert!(!rep.ready && !rep.mouse_ready);
    assert_eq!(rep.reason, "status 0xff");
    assert_eq!(rep.mouse_reason, "not probed");
    assert_eq!(rep.iface, 0xFF);
    assert_eq!(st.writes, 0);
    assert_eq!(st.enable_mouse_cmds, 0);

    // 2. IBF timeout before first command and after mode readback.
    let (rep, st) = run(KbdFault::IbfOnDisableKbd);
    assert!(!rep.ready && !rep.mouse_ready);
    assert_eq!(rep.reason, "ibf timeout");
    assert_eq!(rep.mouse_reason, "not probed");
    assert_eq!(st.writes, 0);
    assert_eq!(st.enable_mouse_cmds, 0);

    let (rep, st) = run(KbdFault::IbfOnEnableKbd);
    assert!(!rep.ready && !rep.mouse_ready);
    assert_eq!(rep.reason, "ibf timeout");
    assert_eq!(rep.mouse_reason, "not probed");
    assert_eq!(
        rep.mode_out,
        aios_ps2kbd::kbd_only_mode(aios_ps2kbd::MODE_KBD_INT | aios_ps2kbd::MODE_MOUSE_INT)
    );
    assert_eq!(st.enable_mouse_cmds, 0);

    // 3. Keyboard port / interface test (`0xAB`) non-zero result and OBF timeout.
    for code in [0x01u8, 0x02, 0x03, 0x04, 0xFF] {
        let (rep, st) = run(KbdFault::IfaceCode(code));
        assert!(!rep.ready && !rep.mouse_ready);
        assert_eq!(rep.reason, "iface test");
        assert_eq!(rep.iface, code);
        assert_eq!(rep.mouse_reason, "not probed");
        assert_ne!(st.mode & aios_ps2kbd::MODE_DISABLE_KBD, 0);
        assert_ne!(st.mode & aios_ps2kbd::MODE_DISABLE_MOUSE, 0);
        assert_eq!(st.enable_mouse_cmds, 0);
    }

    let (rep, st) = run(KbdFault::IfaceObfTimeout);
    assert!(!rep.ready && !rep.mouse_ready);
    assert_eq!(rep.reason, "obf timeout");
    assert_eq!(rep.iface, 0xFF);
    assert_eq!(rep.mouse_reason, "not probed");
    assert_eq!(st.enable_mouse_cmds, 0);

    // 4. Command-byte readback OBF timeouts (initial and post-write).
    let (rep, st) = run(KbdFault::InitialModeObfTimeout);
    assert!(!rep.ready && !rep.mouse_ready);
    assert_eq!(rep.reason, "obf timeout");
    assert_eq!(rep.iface, 0x00);
    assert_eq!(rep.mode_in, 0x00);
    assert_eq!(rep.mouse_reason, "not probed");
    assert_eq!(st.enable_mouse_cmds, 0);

    let (rep, st) = run(KbdFault::PostWriteModeObfTimeout);
    assert!(!rep.ready && !rep.mouse_ready);
    assert_eq!(rep.reason, "obf timeout");
    assert_eq!(rep.mode_out, 0x00);
    assert_eq!(rep.mouse_reason, "not probed");
    assert_eq!(st.disable_kbd_cmds, 2);
    assert_ne!(st.mode & aios_ps2kbd::MODE_DISABLE_KBD, 0);
    assert_eq!(st.enable_mouse_cmds, 0);

    // 5. Keyboard `0xF4` no ACK (OBF timeout) and NACK (`0xFE` / `0xFC` / `0x00`).
    let (rep, st) = run(KbdFault::NoAckOnEnableScan);
    assert!(!rep.ready && !rep.mouse_ready);
    assert_eq!(rep.reason, "obf timeout");
    assert_eq!(rep.ack, 0x00);
    assert_eq!(rep.mouse_reason, "not probed");
    assert_eq!(st.disable_kbd_cmds, 2);
    assert_ne!(st.mode & aios_ps2kbd::MODE_DISABLE_KBD, 0);
    assert_ne!(st.mode & aios_ps2kbd::MODE_DISABLE_MOUSE, 0);
    assert_eq!(st.enable_mouse_cmds, 0);

    for reply in [0xFEu8, 0xFC, 0x00] {
        let (rep, st) = run(KbdFault::NackOnEnableScan(reply));
        assert!(!rep.ready && !rep.mouse_ready);
        assert_eq!(rep.reason, "enable ack");
        assert_eq!(rep.ack, reply);
        assert_eq!(rep.mouse_reason, "not probed");
        assert_eq!(st.disable_kbd_cmds, 2);
        assert_ne!(st.mode & aios_ps2kbd::MODE_DISABLE_KBD, 0);
        assert_eq!(st.enable_mouse_cmds, 0);
    }

    // 6. Kernel advisory FADT diagnostic & non-fatal serial fallback wiring:
    //    `i8042::bring_up` must NOT gate or skip port probing on FADT; `i8042::init`
    //    emits the bounded raw IRQ12 fault and mouse diagnostics first, then consults
    //    `acpi::fadt_i8042()` immediately before `[KBD] unavailable` + `serial fallback`.
    let i8042 = include_str!("../../kernel/src/input/i8042.rs");
    let bring_up_start = i8042
        .find("fn bring_up(d: &mut Driver) -> Result<(), &'static str> {")
        .expect("bring_up");
    let bring_up_rest = &i8042[bring_up_start..];
    let bring_up_body = &bring_up_rest[..bring_up_rest.find("\n}\n").unwrap_or(bring_up_rest.len())];
    assert!(!bring_up_body.contains("fadt_i8042"));

    let init_start = i8042.find("pub fn init() {").expect("init");
    let init_rest = &i8042[init_start..];
    let init_body = &init_rest[..init_rest.find("\n}\n").unwrap_or(init_rest.len())];
    let err_pos = init_body.find("Err(reason) =>").expect("Err(reason) arm");
    let fault_pos = init_body
        .find("log_irq12_unmask_fault(fault);")
        .expect("bounded raw IRQ12 fault diagnostic");
    let post_unmask_pos = init_body
        .find("post-unmask readback failed ({reason})")
        .expect("post-unmask mouse diagnostic");
    let mouse_diag_pos = init_body
        .find("aux cleanup failed ({reason})")
        .expect("remask/cleanup mouse diagnostics");
    let fadt_pos = init_body
        .find("crate::acpi::fadt_i8042()")
        .expect("advisory FADT query in init");
    let note_pos = init_body
        .find("FadtI8042::Absent => \"; fadt says absent\"")
        .expect("advisory FADT absent suffix");
    let log_pos = init_body
        .find("[KBD] unavailable ({reason}{fadt_note})")
        .expect("unavailable log line");
    assert!(
        err_pos < fault_pos
            && fault_pos < post_unmask_pos
            && post_unmask_pos < mouse_diag_pos
            && mouse_diag_pos < fadt_pos
            && fadt_pos < note_pos
            && note_pos < log_pos
    );
    assert!(init_body.contains("; serial fallback"));
}

#[path = "../../kernel/src/boot_drop.rs"]
mod boot_drop;
#[path = "../../kernel/src/input/mirror.rs"]
mod boot_drop_mirror;

#[test]
fn boot_drop_summary_exact_and_repeatable() {
    let mut buf = [0xff; 64];
    assert_eq!(boot_drop::summary(0, false, &mut buf), None);
    for (count, flag) in [(1, false), (0, true), (123, true), (u64::MAX, true)] {
        let expected = format!("[BOOT] drops: console={count} mirror_trunc={}\n", flag as u8);
        for _ in 0..2 {
            assert_eq!(boot_drop::summary(count, flag, &mut buf), Some(expected.as_str()));
        }
    }
}

#[test]
fn boot_drop_snapshot_preserves_consumer_signal() {
    use boot_drop_mirror as mirror;
    mirror::arm();
    assert!(!mirror::truncation_pending());
    mirror::write_bytes(&[b'x'; 4096]);
    for _ in 0..2 {
        assert!(mirror::truncation_pending());
    }
    assert!(mirror::take_truncated());
    assert!(!mirror::take_truncated());
}

#[test]
fn boot_drop_source_guards() {
    let shell = include_str!("../../kernel/src/shell.rs");
    let armed = shell.split_once("crate::input::arm_shell();").unwrap().1;
    let sample = armed.split_once("loop {").unwrap().0;
    assert_eq!(shell.matches("boot_drop::summary(").count(), 1);
    assert!(sample.contains("crate::logger::console_drops()"));
    assert!(sample.contains("crate::input::mirror::truncation_pending()"));
    assert!(!sample.contains("take_truncated"));
    assert!(sample.contains("arch::serial_write(line)"));
}

#[test]
fn aux_bring_up_timeout_and_parity_status_errors_keep_keyboard_live_and_never_accept_corrupt_ack() {
    // 1. Standard PC i8042 absent-mouse timeout: controller latches `0xFE` with
    //    `STATUS_TIMEOUT | STATUS_AUX | STATUS_OBF` on `0xD4 0xF4`. Bring-up must
    //    reject the wire-errored byte before marking `aux_replied`, skip `0xD4 0xF5`
    //    (even when an `0xF5` would time out), isolate the controller, and keep the
    //    PS/2 keyboard working.
    let absent = FakeI8042::new(FakeMouseReply::ErrorByteThenStream(0xFE), true);
    {
        let mut s = absent.state.borrow_mut();
        s.aux_status_err = aios_ps2kbd::STATUS_TIMEOUT;
        s.f5_reply = FakeF5Reply::Timeout;
    }
    let report = absent.run_bring_up();
    assert!(report.ready, "absent-mouse STATUS_TIMEOUT must keep keyboard live");
    assert_eq!(report.reason, "ok");
    assert!(!report.mouse_ready);
    assert!(report.controller_isolated);
    assert_eq!(report.mouse_reason, "aux timeout");
    assert_eq!(report.irq12_state, aios_ps2kbd::Irq12RouteState::Untouched);
    {
        let s = absent.state.borrow();
        assert_eq!(s.mouse_disable_cmds, 0, "must not send 0xF5 to a timed-out absent port");
        assert_eq!(s.ioapic.unmask_calls, 0);
        assert!(!s.ever_armed_mouse_int);
        assert!(aios_ps2kbd::kbd_only_mode_verified(s.mode));
        assert!(s.out_latch.is_none());
    }
    absent.push_kbd_bytes(&[0x1E]);
    let mut queue = aios_ps2kbd::InputQueue::new();
    absent.scan_into(report.mouse_ready, &mut queue);
    let key = only_key(&mut queue);
    assert_eq!(key.key, Key::A);
    assert_eq!(key.action, Action::Press);

    // 2. Wire-corrupted `0xFA` on `0xD4 0xF4` (STATUS_TIMEOUT or STATUS_PARITY):
    //    must NEVER be accepted as `PS2_ACK`, must skip `0xF5`, isolate aux, and
    //    leave keyboard working.
    for (err_bits, expected_reason) in [
        (aios_ps2kbd::STATUS_TIMEOUT, "aux timeout"),
        (aios_ps2kbd::STATUS_PARITY, "aux parity"),
    ] {
        let corrupt = FakeI8042::new(FakeMouseReply::Ack, true);
        {
            let mut s = corrupt.state.borrow_mut();
            s.aux_status_err = err_bits;
            s.f5_reply = FakeF5Reply::Timeout;
        }
        let r = corrupt.run_bring_up();
        assert!(r.ready, "wire-corrupted 0xF4 ACK must keep keyboard live ({expected_reason})");
        assert!(!r.mouse_ready, "wire-corrupted 0xFA must not arm the mouse");
        assert!(r.controller_isolated);
        assert_eq!(r.mouse_reason, expected_reason);
        assert_eq!(corrupt.state.borrow().mouse_disable_cmds, 0);
        assert_eq!(corrupt.state.borrow().ioapic.unmask_calls, 0);
    }

    // 3. Real mouse that cleanly ACKed `0xF4` then fails masked IRQ12 verification,
    //    and returns a wire-corrupted `0xFA` on `0xD4 0xF5`: must NOT accept the
    //    errored `0xFA`, must still isolate the controller, and must fail closed.
    for (err_bits, expected_reason) in [
        (aios_ps2kbd::STATUS_TIMEOUT, "aux disarm f5 timeout"),
        (aios_ps2kbd::STATUS_PARITY, "aux disarm f5 ack"),
    ] {
        let disarm = FakeI8042::new(FakeMouseReply::Ack, false);
        disarm.state.borrow_mut().f5_status_err = err_bits;
        let r = disarm.run_bring_up();
        assert!(!r.ready, "wire-corrupted 0xF5 ACK must fail closed ({expected_reason})");
        assert!(!r.mouse_ready);
        assert!(r.controller_isolated);
        assert_eq!(r.mouse_reason, "irq12 route");
        assert_eq!(r.reason, expected_reason);
        assert_eq!(disarm.state.borrow().mouse_disable_cmds, 1);
        assert_eq!(disarm.state.borrow().ioapic.unmask_calls, 0);
    }
}

#[test]
fn aux_wire_parity_and_timeout_errors_drop_corrupt_bytes_resync_packets_and_preserve_keys() {
    use aios_ps2kbd::{MouseDecoder, MousePacket, STATUS_AUX, STATUS_OBF, STATUS_PARITY, STATUS_TIMEOUT};
    use std::collections::VecDeque;

    // 1. IRQ12 path (`take_aux_irq`) through a ring modeling `AUX_BUF`/`AUX_RESYNC`
    //    and production `aux_service::drain`:
    //    - partial packet [0x08, 0x05] interrupted by parity-errored 0x7F -> dropped
    //      + resync marked so [0x08, 0x05] never combines with 0x7F or next packet's 0x29;
    //    - idle timeout-errored 0x09 (bit 3 + Left Button) -> dropped so zero phantom click;
    //    - unsynced byte 0x01 (bit 3 clear) and overflow packets (0x48/0x88) -> dropped;
    //    - clean packet [0x29, 0x03, 0xFE] decodes cleanly (dx=3, dy=+2, buttons=1).
    let irq_samples = std::cell::RefCell::new(VecDeque::from([
        (STATUS_OBF | STATUS_AUX, 0x08u8),
        (STATUS_OBF | STATUS_AUX, 0x05),
        (STATUS_OBF | STATUS_AUX | STATUS_PARITY, 0x7F),
        (STATUS_OBF | STATUS_AUX | STATUS_TIMEOUT, 0x09),
        (STATUS_OBF | STATUS_AUX, 0x01), // bit 3 clear -> resync_dropped
        (STATUS_OBF | STATUS_AUX, 0x48), // X overflow -> overflow_dropped
        (STATUS_OBF | STATUS_AUX, 0x10),
        (STATUS_OBF | STATUS_AUX, 0x20),
        (STATUS_OBF | STATUS_AUX, 0x88), // Y overflow -> overflow_dropped
        (STATUS_OBF | STATUS_AUX, 0x10),
        (STATUS_OBF | STATUS_AUX, 0x20),
        (STATUS_OBF | STATUS_AUX, 0x29), // bit3 | Y-sign | Left -> dx=+3, ps2_dy=-2 (dy=+2)
        (STATUS_OBF | STATUS_AUX, 0x03),
        (STATUS_OBF | STATUS_AUX, 0xFE),
    ]));
    let ring = std::cell::RefCell::new(VecDeque::<(u8, bool)>::new());
    let pending_resync = std::cell::Cell::new(false);
    let corrupt_drops = std::cell::Cell::new(0u32);
    let reads = std::cell::Cell::new(0u32);
    while !irq_samples.borrow().is_empty() {
        let took = aios_ps2kbd::take_aux_irq(
            || irq_samples.borrow().front().map_or(0, |s| s.0),
            || {
                reads.set(reads.get() + 1);
                irq_samples.borrow_mut().pop_front().expect("sample").1
            },
            |byte| {
                ring.borrow_mut()
                    .push_back((byte, pending_resync.replace(false)));
            },
            || {
                pending_resync.set(true);
                corrupt_drops.set(corrupt_drops.get() + 1);
            },
        );
        assert!(took, "wire-errored aux IRQ is still a drained aux IRQ, not spurious");
    }
    assert_eq!(reads.get(), 14, "0x60 latch must be drained for every aux byte including errored ones");
    assert_eq!(corrupt_drops.get(), 2);
    let mut decoder = MouseDecoder::new();
    let mut packets = Vec::new();
    assert_eq!(
        aux_service::drain(
            32,
            true,
            &mut decoder,
            || ring.borrow_mut().pop_front(),
            |p| packets.push(p),
        ),
        0
    );
    assert_eq!(packets, [MousePacket { dx: 3, dy: 2, buttons: 1 }]);
    assert_eq!(decoder.resync_dropped(), 1);
    assert_eq!(decoder.overflow_dropped(), 2);

    // 2. Shell reclaim path (`scan_controller` `Sample::TakeAux`): stuck wire-errored
    //    aux byte behind `mouse_ready == true` is dropped via `on_aux_error` without
    //    publishing a corrupt byte, and the keyboard byte behind it still decodes.
    let mut held = 0u32;
    let mut class = aios_ps2kbd::Classifier::new();
    let mut dec = aios_ps2kbd::Decoder::new();
    let mut queue = aios_ps2kbd::InputQueue::new();
    let reclaim_port = RuntimeWirePort::new(&[
        RuntimeWireSample {
            status: STATUS_OBF | STATUS_AUX | STATUS_PARITY,
            data: 0x09,
        },
        kbd_ok(0x1E),
        kbd_ok(0x9E),
    ]);
    reclaim_port.drain(true, &mut held, &mut class, &mut dec, &mut queue);
    assert_eq!(reclaim_port.reads.get(), 3);
    assert!(reclaim_port.aux_published.borrow().is_empty());
    assert_eq!(reclaim_port.aux_errors.get(), 1);
    assert_eq!(collect_shell_bytes(&mut queue), b"a");

    // 3. Kernel wiring guard: `i8042.rs` wires `aux_drop_corrupt` into both
    //    `service()` and `on_mouse_irq()`, setting `AUX_RESYNC[write]` and `AUX_DROPPED`.
    let i8042 = include_str!("../../kernel/src/input/i8042.rs");
    let drop_fn = i8042
        .split_once("fn aux_drop_corrupt() {")
        .expect("aux_drop_corrupt exists")
        .1
        .split_once("\n}")
        .expect("aux_drop_corrupt closed")
        .0;
    assert!(drop_fn.contains("AUX_RESYNC[write].store(true"));
    assert!(drop_fn.contains("AUX_DROPPED.fetch_add(1"));
    let service = i8042
        .split_once("fn service(d: &mut Driver, budget: u32) {")
        .expect("service exists")
        .1
        .split_once("\n}")
        .expect("service closed")
        .0;
    assert!(service.contains("aux_drop_corrupt"));
    let irq = i8042
        .split_once("pub fn on_mouse_irq() {")
        .expect("on_mouse_irq exists")
        .1
        .split_once("\n}")
        .expect("on_mouse_irq closed")
        .0;
    assert!(irq.contains("aux_drop_corrupt"));
}

mod pmm_pixels {
    use super::wm::{PixelAllocator, PixelBuf};
    include!("../../kernel/src/desktop/pmm_pixels.rs");
}

#[test]
fn pmm_pixels_alloc_converts_words_to_pages_refuses_overflow_and_oom() {
    use crate::desktop_host::mm::pmm;
    use wm::PixelAllocator;

    let _lock = host_lock();
    {
        let _pmm = pmm::reset(None);
        let logs = crate::desktop_host::captured_logs::capture();

        // Exact words -> bytes -> 4 KiB page rounding and matching free.
        for (words, expected_pages) in [
            (1usize, 1u64),
            (1024, 1),
            (1025, 2),
            (wm::MAX_SCREEN_W * wm::MAX_SCREEN_H, 1000),
        ] {
            let buf = pmm_pixels::PMM_PIXELS
                .alloc(words)
                .expect("unbounded PMM serves valid surface size");
            assert_eq!(buf.words(), words);
            assert_eq!(pmm::alloc_requests().last().copied(), Some(expected_pages));
            assert_eq!(pmm::live_pages(), expected_pages);
            // SAFETY: `buf` was just returned by `PMM_PIXELS.alloc` and is unused.
            unsafe {
                pmm_pixels::PMM_PIXELS.free(buf);
            }
            assert_eq!(pmm::live_pages(), 0);
        }

        // Zero-word request rounds to 0 pages and is refused by PMM.
        assert!(pmm_pixels::PMM_PIXELS.alloc(0).is_none());
        assert_eq!(pmm::alloc_requests().last().copied(), Some(0));

        // Byte-count multiplication overflow refuses before touching PMM.
        let calls_before_overflow = pmm::alloc_requests().len();
        assert!(pmm_pixels::PMM_PIXELS.alloc(usize::MAX / 4 + 1).is_none());
        assert!(pmm_pixels::PMM_PIXELS.alloc(usize::MAX).is_none());
        assert_eq!(
            pmm::alloc_requests().len(),
            calls_before_overflow,
            "checked_mul overflow must refuse before calling alloc_frame_range"
        );
        assert!(logs.take().is_empty());
    }

    // Back-buffer OOM (1 page short of 1280x800's 1000 pages) refuses cleanly.
    {
        let _pmm = pmm::reset(Some(999));
        let _cleanup = SessionCleanup;
        session::reset_for_test();
        let logs = crate::desktop_host::captured_logs::capture();
        assert_eq!(
            wm::init_with_ownership(
                screen(wm::MAX_SCREEN_W, wm::MAX_SCREEN_H),
                &pmm_pixels::PMM_PIXELS,
            ),
            Err(WmError::OutOfMemory)
        );
        assert!(!wm::compositor_installed());
        assert_eq!(pmm::alloc_requests(), vec![1000]);
        assert_eq!(pmm::live_pages(), 0);
        assert!(logs.take().is_empty());
    }

    // Back buffer (1000 pages) + small window (64x64 frame -> 62x42 client = 3 pages)
    // succeed, while a second 200x150 window (198x128 client = 25 pages) refuses
    // with OutOfMemory and dispose_owned returns all allocated frames.
    {
        let _pmm = pmm::reset(Some(1003));
        let _cleanup = SessionCleanup;
        session::reset_for_test();
        let logs = crate::desktop_host::captured_logs::capture();
        assert_eq!(
            wm::init_with_ownership(
                screen(wm::MAX_SCREEN_W, wm::MAX_SCREEN_H),
                &pmm_pixels::PMM_PIXELS,
            ),
            Ok(wm::Startup::New)
        );
        assert_eq!(pmm::live_pages(), 1000);
        let small = wm::create_window("small", Rect::new(0, 0, 64, 64))
            .expect("3-page client fits within 1003-page PMM budget");
        assert!(small.is_valid());
        assert_eq!(pmm::live_pages(), 1003);
        assert_eq!(
            wm::create_window("too-large", Rect::new(10, 10, 200, 150)),
            Err(WmError::OutOfMemory)
        );
        assert_eq!(wm::window_count(), 1);
        assert_eq!(pmm::alloc_requests(), vec![1000, 3, 25]);
        assert_eq!(wm::dispose_owned(), Ok(()));
        assert!(!wm::compositor_installed());
        assert_eq!(pmm::live_pages(), 0);
        assert!(logs.take().is_empty());
    }
}

#[test]
fn pmm_pixels_free_refusal_logs_once_per_surface_outside_pmm_lock_and_completes_rollback() {
    use crate::desktop_host::mm::pmm;

    let _lock = host_lock();
    // Phase 1: window destroy + compositor dispose rollback when PMM refuses
    // returning two of three surfaces (one client + back buffer).
    {
        let _pmm = pmm::reset(None);
        let _cleanup = SessionCleanup;
        session::reset_for_test();
        let logs = crate::desktop_host::captured_logs::capture();

        assert_eq!(
            wm::init_with_ownership(screen(320, 200), &pmm_pixels::PMM_PIXELS),
            Ok(wm::Startup::New)
        );
        let w1 = wm::create_window("w1", Rect::new(0, 0, 100, 80)).expect("w1");
        wm::create_window("w2", Rect::new(10, 10, 120, 90)).expect("w2");
        let runs = pmm::live_runs();
        assert_eq!(runs.len(), 3);
        let (back_addr, back_pages) = runs[0];
        let (w1_addr, w1_pages) = runs[1];
        let (w2_addr, w2_pages) = runs[2];
        assert_eq!((back_pages, w1_pages, w2_pages), (63, 6, 8));

        pmm::refuse_free_for(w1_addr);
        pmm::refuse_free_for(back_addr);

        assert!(wm::destroy_window(w1));
        assert!(!wm::destroy_window(w1), "second destroy must not retry free");
        assert_eq!(pmm::free_calls(), vec![(w1_addr, w1_pages, false)]);
        let w1_expected = format!(
            "[DESKTOP] compositor: {} pages at {:#x} were not returned to the frame allocator",
            w1_pages, w1_addr
        );
        assert_eq!(logs.take(), vec![w1_expected]);

        assert_eq!(wm::dispose_owned(), Ok(()));
        assert!(!wm::compositor_installed());
        assert_eq!(
            wm::dispose_owned(),
            Err(WmError::NotInitialised),
            "second dispose must not retry free"
        );
        assert_eq!(
            pmm::free_calls(),
            vec![
                (w1_addr, w1_pages, false),
                (w2_addr, w2_pages, true),
                (back_addr, back_pages, false),
            ]
        );
        let back_expected = format!(
            "[DESKTOP] compositor: {} pages at {:#x} were not returned to the frame allocator",
            back_pages, back_addr
        );
        assert_eq!(logs.take(), vec![back_expected]);
        assert_eq!(
            pmm::live_pages(),
            back_pages + w1_pages,
            "only the two refused surfaces remain unreturned; w2 was reclaimed"
        );
    }

    // Phase 2: create_window_initialized error cleanup frees the unpublished
    // surface once, logs the refusal once, and dispose_owned frees only back.
    {
        let _pmm = pmm::reset(None);
        let _cleanup = SessionCleanup;
        session::reset_for_test();
        let logs = crate::desktop_host::captured_logs::capture();

        assert_eq!(
            wm::init_with_ownership(screen(320, 200), &pmm_pixels::PMM_PIXELS),
            Ok(wm::Startup::New)
        );
        let (back_addr, back_pages) = pmm::live_runs()[0];
        assert_eq!(back_pages, 63);

        pmm::set_refuse_all_frees(true);
        let err = wm::create_window_initialized::<()>(
            "fail",
            Rect::new(0, 0, 100, 80),
            |_| Err(WmError::InvalidRect),
        );
        assert_eq!(err, Err(WmError::InvalidRect));
        assert_eq!(wm::window_count(), 0);
        let calls = pmm::free_calls();
        assert_eq!(calls.len(), 1);
        let (fail_addr, fail_pages, fail_ok) = calls[0];
        assert_eq!((fail_pages, fail_ok), (6, false));
        let fail_expected = format!(
            "[DESKTOP] compositor: {} pages at {:#x} were not returned to the frame allocator",
            fail_pages, fail_addr
        );
        assert_eq!(logs.take(), vec![fail_expected]);

        pmm::set_refuse_all_frees(false);
        assert_eq!(wm::dispose_owned(), Ok(()));
        assert_eq!(
            pmm::free_calls(),
            vec![(fail_addr, 6, false), (back_addr, 63, true)]
        );
        assert!(logs.take().is_empty());
        assert_eq!(pmm::live_pages(), 6);
    }
}

#[test]
fn input_queue_mouse_motion_burst_preserves_queued_keyboard_bytes() {
    use aios_ps2kbd::{
        shell_byte, Classifier, Decoder, InputEvent, InputQueue, MouseDecoder,
        INPUT_QUEUE_CAPACITY,
    };
    use std::collections::VecDeque;

    let mut held = 0u32;
    let mut class = Classifier::new();
    let mut dec = Decoder::new();
    let mut mouse = MouseDecoder::new();
    let mut queue = InputQueue::new();

    // Advance the ring head so wrap-around eviction paths are exercised.
    for _ in 0..17 {
        queue.push(InputEvent::PointerMove { dx: 1, dy: 0 });
        assert_eq!(queue.pop(), Some(InputEvent::PointerMove { dx: 1, dy: 0 }));
    }

    // Queue "help\n" (make + break = 10 keyboard events) via scan_controller.
    let kbd_port = RuntimeWirePort::new(&[
        kbd_ok(0x23), kbd_ok(0xA3), // h
        kbd_ok(0x12), kbd_ok(0x92), // e
        kbd_ok(0x26), kbd_ok(0xA6), // l
        kbd_ok(0x19), kbd_ok(0x99), // p
        kbd_ok(0x1C), kbd_ok(0x9C), // Enter
    ]);
    kbd_port.drain(true, &mut held, &mut class, &mut dec, &mut queue);
    assert_eq!(queue.len(), 10);

    // Flood the shared InputQueue with 80 valid 3-byte PS/2 mouse motion packets
    // through the real `aux_service::drain`, exceeding INPUT_QUEUE_CAPACITY (64)
    // while the fallback console polls one shell byte per read_line iteration.
    let mut aux_bytes: VecDeque<(u8, bool)> = VecDeque::new();
    for _ in 0..80 {
        aux_bytes.push_back((0x08, false));
        aux_bytes.push_back((2, false));
        aux_bytes.push_back((0, false));
    }
    let mut typed = Vec::new();
    for _ in 0..5 {
        let discarded = aux_service::drain(
            48,
            true,
            &mut mouse,
            || aux_bytes.pop_front(),
            |packet| {
                if packet.dx != 0 || packet.dy != 0 {
                    queue.push(InputEvent::PointerMove {
                        dx: packet.dx,
                        dy: packet.dy,
                    });
                }
            },
        );
        assert_eq!(discarded, 0);
        while let Some(ev) = queue.pop() {
            if let InputEvent::Key(kev) = ev {
                if let Some(byte) = shell_byte(kev) {
                    typed.push(byte);
                    break;
                }
            }
        }
    }

    assert!(aux_bytes.is_empty());
    assert_eq!(
        queue.dropped(),
        19,
        "motion burst must saturate the 64-slot InputQueue"
    );
    assert_eq!(
        typed, b"help\n",
        "mouse PointerMove overflow must never evict queued keyboard bytes"
    );
    assert!(queue.len() <= INPUT_QUEUE_CAPACITY);

    let mut extra_keys = Vec::new();
    while let Some(ev) = queue.pop() {
        if let InputEvent::Key(kev) = ev {
            if let Some(byte) = shell_byte(kev) {
                extra_keys.push(byte);
            }
        }
    }
    assert!(extra_keys.is_empty());
}

#[test]
fn desktop_terminal_key_queue_overflow_logs_once_per_drop_and_resets_on_reopen() {
    let lock = host_lock();
    let cleanup = SessionCleanup;
    boot_test_session();

    let term = session::terminal_window();
    assert_eq!(wm::focused(), Some(term));
    let logs = crate::desktop_host::captured_logs::capture();

    // Normal typing within queue capacity logs nothing.
    assert_eq!(wm::handle_key(&key(Key::A, Action::Press, false)), Some(term));
    assert_eq!(session::poll_key(), Some(b'a'));
    assert_eq!(session::poll_key(), None);
    assert!(logs.take().is_empty());

    // Overflow the 32-slot terminal EventQueue by 3 (1 release + 34 presses).
    assert_eq!(
        wm::handle_key(&key(Key::LShift, Action::Release, false)),
        Some(term)
    );
    for _ in 0..(aios_ps2kbd::QUEUE_CAPACITY + 2) {
        assert_eq!(wm::handle_key(&key(Key::X, Action::Press, false)), Some(term));
    }
    assert_eq!(wm::dropped_keys(term), 3);

    // First poll reports the drop once; second poll with no new drop is quiet.
    assert_eq!(session::poll_key(), Some(b'x'));
    assert_eq!(
        logs.take(),
        vec!["[DESKTOP] terminal key queue overflow dropped=3".to_string()]
    );
    assert_eq!(session::poll_key(), Some(b'x'));
    assert!(logs.take().is_empty());

    // A busy-compositor refusal (returning 0 from wm::dropped_keys) must neither
    // emit a bogus log nor reset the watermark for subsequent polls.
    let bar = session::bar_window();
    assert!(wm::with_window_surface(bar, |_| {
        assert_eq!(session::poll_key(), None);
    })
    .is_some());
    assert!(logs.take().is_empty());
    assert_eq!(session::poll_key(), Some(b'x'));
    assert!(logs.take().is_empty());

    // Queue now holds 28 presses (len 28); 6 more presses advance dropped 3 -> 5.
    for _ in 0..6 {
        assert_eq!(wm::handle_key(&key(Key::Y, Action::Press, false)), Some(term));
    }
    assert_eq!(wm::dropped_keys(term), 5);
    assert_eq!(session::poll_key(), Some(b'x'));
    assert_eq!(
        logs.take(),
        vec!["[DESKTOP] terminal key queue overflow dropped=5".to_string()]
    );

    // Closing and reopening the terminal resets the drop watermark so a fresh
    // window reports its own first overflow.
    assert_eq!(session::route_key(b'\t'), None);
    assert_eq!(session::route_key(b'1'), None);
    assert!(!session::terminal_window().is_valid());
    assert_eq!(session::route_key(b'\t'), None);
    assert_eq!(session::route_key(b'1'), None);
    let reopened = session::terminal_window();
    assert!(reopened.is_valid() && reopened != term);
    assert_eq!(wm::focused(), Some(reopened));
    let toggle_logs = logs.take();
    assert!(
        toggle_logs.iter().any(|line| line.contains("terminal closed"))
            && toggle_logs.iter().any(|line| line.contains("terminal opened"))
    );

    for _ in 0..=aios_ps2kbd::QUEUE_CAPACITY {
        assert_eq!(
            wm::handle_key(&key(Key::Z, Action::Press, false)),
            Some(reopened)
        );
    }
    assert_eq!(wm::dropped_keys(reopened), 1);
    assert_eq!(session::poll_key(), Some(b'z'));
    assert_eq!(
        logs.take(),
        vec!["[DESKTOP] terminal key queue overflow dropped=1".to_string()]
    );

    drop(logs);
    drop(cleanup);
    drop(lock);
}

fn term_pixels(term: WinId) -> Vec<u32> {
    wm::with_window_surface(term, |surface| surface.words().to_vec()).expect("term surface")
}

fn term_back_buffer_pixels(term: WinId) -> Vec<u32> {
    let client = wm::window_client_rect(term).expect("term client");
    let (x0, y0) = (client.x as usize, client.y as usize);
    let (w, h) = (client.w as usize, client.h as usize);
    let mut out = Vec::with_capacity(w * h);
    for y in 0..h {
        for x in 0..w {
            out.push(wm::back_buffer_pixel(x0 + x, y0 + y).expect("term client on screen"));
        }
    }
    out
}

fn render_expected_term(term: WinId, grid: &layout::TermGrid) -> Vec<u32> {
    let client = wm::window_client_rect(term).expect("term client");
    let (w, h) = (client.w as usize, client.h as usize);
    let look = look::Look::DEFAULT;
    let mut buf = vec![0u32; w * h];
    let mut surface = aios_text_render::Surface::new(&mut buf, w, h, w, FMT)
        .expect("expected term surface");
    grid.render(&mut surface, &look);
    buf
}

#[test]
fn terminal_output_recovers_after_busy_compositor_and_transient_surface_refusal() {
    use crate::desktop_host::input::mirror;

    let lock = host_lock();
    let cleanup = SessionCleanup;
    let mirror_reset = mirror::arm_for_test();
    boot_test_session();

    // Park the pointer outside the terminal client area so back-buffer checks
    // compare exact terminal pixels without the cursor sprite overlapping.
    wm::set_pointer(1200, 700);
    compositor::present();

    let term = session::terminal_window();
    let bar = session::bar_window();
    assert!(assistant_window::win().is_some());

    let mut expected_grid = layout::TermGrid::new();
    expected_grid.reset();
    let baseline = render_expected_term(term, &expected_grid);
    assert_eq!(term_pixels(term), baseline);
    assert_eq!(term_back_buffer_pixels(term), baseline);

    // Subcase A: real held compositor borrow during `session::service()` refuses
    // both `with_window_surface(term)` and `damage_window*` after the mirror is
    // drained. The next idle `service()` must repaint and present all drained
    // output and the truncation marker without any unrelated event.
    mirror::push_bytes_for_test(b"line one\nline two\n");
    mirror::set_truncated_for_test();
    expected_grid.write_output_run(b"line one\nline two\n", true);
    assert!(wm::with_window_surface(bar, |_| {
        session::service();
    }).is_some());
    assert_eq!(term_pixels(term), baseline, "refused borrow must leave surface untouched");
    assert_eq!(mirror::pop(), None, "mirror was already drained into the session grid");
    assert!(!mirror::take_truncated());

    session::service();
    let expected_a = render_expected_term(term, &expected_grid);
    assert_eq!(term_pixels(term), expected_a, "idle service must repaint missed mirror output");
    assert_eq!(
        term_back_buffer_pixels(term),
        expected_a,
        "recovered terminal output must reach the composed frame"
    );
    let transfers_after_a = compositor::transfer_calls();
    session::service();
    assert_eq!(
        compositor::transfer_calls(),
        transfers_after_a,
        "term_dirty must clear after recovery"
    );

    // Subcase B: transient single-call surface refusal on `damage_term` (call #2
    // in `service()` after `assistant_window::render`). Must NOT damage stale
    // pixels, and a subsequent single-char edit on a lower row must trigger a
    // full grid repaint so the missed row above is not left permanently blank.
    let before_b = term_pixels(term);
    let transfers_before_b = compositor::transfer_calls();
    let refusals_before_b = wm::reentrancy_refusals();
    mirror::push_bytes_for_test(b"missed row\n");
    expected_grid.write_output_run(b"missed row\n", false);
    let refusal = wm::refuse_surface_borrow_for_test(2);
    session::service();
    drop(refusal);
    assert_eq!(wm::reentrancy_refusals(), refusals_before_b.wrapping_add(1));
    assert_eq!(term_pixels(term), before_b);
    assert_eq!(
        compositor::transfer_calls(),
        transfers_before_b,
        "refused surface borrow must not damage stale client pixels"
    );

    session::insert(b'z');
    expected_grid.insert(b'z');
    let expected_b = render_expected_term(term, &expected_grid);
    assert_eq!(
        term_pixels(term),
        expected_b,
        "subsequent edit while term_dirty must repaint earlier missed rows too"
    );
    assert_eq!(term_back_buffer_pixels(term), expected_b);

    let transfers_after_b = compositor::transfer_calls();
    session::service();
    assert_eq!(compositor::transfer_calls(), transfers_after_b);

    drop(mirror_reset);
    drop(cleanup);
    drop(lock);
}

#[test]
fn terminal_damage_refusal_after_surface_paint_retries_on_next_service() {
    use crate::desktop_host::input::mirror;

    let lock = host_lock();
    let cleanup = SessionCleanup;
    let mirror_reset = mirror::arm_for_test();
    boot_test_session();

    wm::set_pointer(1200, 700);
    compositor::present();

    let term = session::terminal_window();
    let mut expected_grid = layout::TermGrid::new();
    expected_grid.reset();
    session::prompt();
    expected_grid.prompt();

    let back_before = term_back_buffer_pixels(term);
    mirror::push_bytes_for_test(b"painted but undamaged\n");
    expected_grid.write_output_run(b"painted but undamaged\n", false);

    let refusals_before = wm::reentrancy_refusals();
    let refusal = wm::refuse_window_damage_borrow_for_test();
    session::service();
    drop(refusal);
    assert_eq!(wm::reentrancy_refusals(), refusals_before.wrapping_add(1));

    let expected = render_expected_term(term, &expected_grid);
    assert_eq!(term_pixels(term), expected, "surface borrow succeeded before damage refusal");
    assert_eq!(
        term_back_buffer_pixels(term),
        back_before,
        "refused damage_window_rect leaves the composed frame stale until retried"
    );

    session::service();
    assert_eq!(
        term_back_buffer_pixels(term),
        expected,
        "next idle service must retry damage and present the new terminal pixels"
    );
    let transfers_after = compositor::transfer_calls();
    session::service();
    assert_eq!(compositor::transfer_calls(), transfers_after);

    drop(mirror_reset);
    drop(cleanup);
    drop(lock);
}

#[test]
fn terminal_reopen_recovers_after_refused_paint() {
    use crate::desktop_host::input::mirror;

    let lock = host_lock();
    let cleanup = SessionCleanup;
    let mirror_reset = mirror::arm_for_test();
    boot_test_session();

    wm::set_pointer(1200, 700);
    compositor::present();

    let mut expected_grid = layout::TermGrid::new();
    expected_grid.reset();
    session::prompt();
    expected_grid.prompt();
    session::insert(b'o');
    expected_grid.insert(b'o');
    session::insert(b'k');
    expected_grid.insert(b'k');
    mirror::push_bytes_for_test(b"\nscrollback kept\n");
    expected_grid.write_output_run(b"\nscrollback kept\n", false);
    session::service();

    // Close the terminal via the launcher, then reopen while `paint_term`'s
    // `with_window_surface` refuses.
    assert_eq!(session::route_key(b'\t'), None);
    assert_eq!(session::route_key(b'1'), None);
    assert!(!session::terminal_window().is_valid());

    assert_eq!(session::route_key(b'\t'), None);
    let refusals_before = wm::reentrancy_refusals();
    let refusal = wm::refuse_surface_borrow_for_test(1);
    assert_eq!(session::route_key(b'1'), None);
    drop(refusal);
    assert_eq!(wm::reentrancy_refusals(), refusals_before.wrapping_add(1));

    let reopened = session::terminal_window();
    assert!(reopened.is_valid());
    let expected = render_expected_term(reopened, &expected_grid);
    assert_ne!(
        term_pixels(reopened),
        expected,
        "refused reopen paint left the new window surface blank"
    );

    session::service();
    assert_eq!(
        term_pixels(reopened),
        expected,
        "idle service must repaint the reopened terminal's full scrollback"
    );
    assert_eq!(term_back_buffer_pixels(reopened), expected);

    let transfers_after = compositor::transfer_calls();
    session::service();
    assert_eq!(compositor::transfer_calls(), transfers_after);

    drop(mirror_reset);
    drop(cleanup);
    drop(lock);
}

#[test]
fn terminal_cursor_only_moves_repaint_and_present_without_unrelated_event() {
    use crate::desktop_host::input::mirror;

    let lock = host_lock();
    let cleanup = SessionCleanup;
    let mirror_reset = mirror::arm_for_test();
    boot_test_session();

    wm::set_pointer(1200, 700);
    compositor::present();

    let term = session::terminal_window();
    let client = wm::window_client_rect(term).expect("term client");
    let cell = layout::compute(1280, 800).expect("layout").cell;
    let cursor_px = look::Look::DEFAULT.prompt_fg.to_pixel(FMT);
    let cursor_underline_at = |buf: &[u32], col: usize, row: usize| -> u32 {
        let x = termwin::PAD + col * cell;
        let y = termwin::PAD + row * cell + cell - 1;
        buf[y * client.w as usize + x]
    };

    let mut expected_grid = layout::TermGrid::new();
    expected_grid.reset();
    session::prompt();
    expected_grid.prompt();
    session::insert(b'h');
    expected_grid.insert(b'h');
    session::insert(b'i');
    expected_grid.insert(b'i');
    assert_eq!(expected_grid.cursor(), (8, 1));
    assert_eq!(cursor_underline_at(&term_pixels(term), 8, 1), cursor_px);

    // 1. Non-scrolling Enter (`session::newline`): `LineEdit::break_line` returns
    //    `Damage::none()`, but the visible underline must move from (8, 1) to (0, 2).
    session::newline();
    expected_grid.newline();
    assert_eq!(expected_grid.cursor(), (0, 2));
    let expected = render_expected_term(term, &expected_grid);
    let surface = term_pixels(term);
    let back = term_back_buffer_pixels(term);
    assert_eq!(surface, expected);
    assert_eq!(back, expected);
    assert_ne!(cursor_underline_at(&back, 8, 1), cursor_px, "old underline must be erased");
    assert_eq!(cursor_underline_at(&back, 0, 2), cursor_px, "new underline must be visible");

    // 2. Non-scrolling blank-line mirror output (`b"\n"`): moves cursor (0, 2) -> (0, 3).
    mirror::push_bytes_for_test(b"\n");
    expected_grid.write_output(b'\n');
    session::service();
    assert_eq!(expected_grid.cursor(), (0, 3));
    let expected = render_expected_term(term, &expected_grid);
    assert_eq!(term_pixels(term), expected);
    assert_eq!(term_back_buffer_pixels(term), expected);

    // 3. Serial Tab (`session::insert(b'\t')`) and Tab Backspace (`session::backspace()`).
    session::prompt();
    expected_grid.prompt();
    assert_eq!(expected_grid.cursor(), (6, 3));
    session::insert(b'\t');
    expected_grid.insert(b'\t');
    assert_eq!(expected_grid.cursor(), (8, 3));
    let expected = render_expected_term(term, &expected_grid);
    assert_eq!(term_pixels(term), expected);
    assert_eq!(term_back_buffer_pixels(term), expected);

    session::backspace();
    expected_grid.backspace();
    assert_eq!(expected_grid.cursor(), (6, 3));
    let expected = render_expected_term(term, &expected_grid);
    assert_eq!(term_pixels(term), expected);
    assert_eq!(term_back_buffer_pixels(term), expected);

    // 4. Deferred-wrap column (`cx == TERM_COLS`) followed by non-scrolling Enter:
    //    moves cursor from off-grid (60, 3) to on-grid (0, 4).
    for _ in 0..(layout::TERM_COLS - 6) {
        session::insert(b'a');
        expected_grid.insert(b'a');
    }
    assert_eq!(expected_grid.cursor(), (layout::TERM_COLS, 3));
    session::newline();
    expected_grid.newline();
    assert_eq!(expected_grid.cursor(), (0, 4));
    let expected = render_expected_term(term, &expected_grid);
    assert_eq!(term_pixels(term), expected);
    assert_eq!(term_back_buffer_pixels(term), expected);

    drop(mirror_reset);
    drop(cleanup);
    drop(lock);
}

#[test]
fn termwin_repaint_damage_handles_deferred_wrap_cursor_without_none() {
    let look = look::Look::DEFAULT;
    let cell = termwin::CELL_LARGE;
    let (w, h) = layout::TermGrid::client_px(cell);
    let mut buf = vec![0u32; w * h];
    let mut surface = aios_text_render::Surface::new(&mut buf, w, h, w, FMT).expect("surface");

    let render_ref = |grid: &layout::TermGrid| -> Vec<u32> {
        let mut out = vec![0u32; w * h];
        let mut s = aios_text_render::Surface::new(&mut out, w, h, w, FMT).expect("ref surface");
        grid.render(&mut s, &look);
        out
    };

    let mut win = layout::TermGrid::new();
    win.reset();
    win.prompt();
    assert_eq!(win.cursor(), (6, 1));
    // Advance cursor to the last column (59, 1) of row 1; 53 inserts keep marks < MARK_CAP.
    for _ in 0..(layout::TERM_COLS - 7) {
        win.insert(b'a');
    }
    assert_eq!(win.cursor(), (layout::TERM_COLS - 1, 1));
    win.render(&mut surface, &look);

    // 1. Writing the final column advances cursor to deferred-wrap (COLS, 1).
    //    `repaint_damage` must NOT union off-grid `(COLS, 1)` into `dmg` (which
    //    makes `Damage::pixel_rect` return `None`).
    let last_cursor = win.cursor();
    let dmg = win.insert(b'z');
    assert_eq!(win.cursor(), (layout::TERM_COLS, 1));
    let rect = win.repaint_damage(&mut surface, &look, dmg, last_cursor);
    assert_eq!(
        rect,
        Some((
            termwin::PAD + (layout::TERM_COLS - 1) * cell,
            termwin::PAD + cell,
            cell,
            cell,
        )),
        "writing the last column must return its exact cell rect, not None"
    );
    assert_eq!(surface.words(), render_ref(&win).as_slice());

    // 2. Backspace from deferred-wrap `last_cursor = (COLS, 1)` back to (59, 1)
    //    must not poison `dmg` with off-grid `last_cursor`.
    let last_cursor = win.cursor();
    let dmg = win.backspace();
    assert_eq!(win.cursor(), (layout::TERM_COLS - 1, 1));
    let rect = win.repaint_damage(&mut surface, &look, dmg, last_cursor);
    assert_eq!(
        rect,
        Some((
            termwin::PAD + (layout::TERM_COLS - 1) * cell,
            termwin::PAD + cell,
            cell,
            cell,
        )),
        "backspace from deferred-wrap column must return the erased cell rect"
    );
    assert_eq!(surface.words(), render_ref(&win).as_slice());

    // 3. Re-enter deferred wrap (COLS, 1), then type one more char wrapping to
    //    (0, 2) with cursor at (1, 2): must return the 2-cell rect on row 2.
    let last_cursor = win.cursor();
    let dmg = win.insert(b'z');
    assert!(win
        .repaint_damage(&mut surface, &look, dmg, last_cursor)
        .is_some());
    assert_eq!(win.cursor(), (layout::TERM_COLS, 1));

    let last_cursor = win.cursor();
    let dmg = win.insert(b'w');
    assert_eq!(win.cursor(), (1, 2));
    let rect = win.repaint_damage(&mut surface, &look, dmg, last_cursor);
    assert_eq!(
        rect,
        Some((termwin::PAD, termwin::PAD + 2 * cell, 2 * cell, cell)),
        "wrapping from deferred-wrap column must return the wrapped row cells, not None"
    );
    assert_eq!(surface.words(), render_ref(&win).as_slice());

    // 4. Cursor-only non-scrolling Enter from deferred-wrap (COLS, 2) to (0, 3)
    //    (the exact call `session::damage_term` makes): must return the single
    //    cursor cell rect on row 3 instead of forcing a full-window fallback.
    for _ in 0..(layout::TERM_COLS - 1) {
        win.insert(b'b');
    }
    assert_eq!(win.cursor(), (layout::TERM_COLS, 2));
    win.render(&mut surface, &look);
    let last_cursor = win.cursor();
    assert!(win.newline().is_empty());
    assert_eq!(win.cursor(), (0, 3));
    let rect = win.repaint_damage(
        &mut surface,
        &look,
        aios_ps2kbd::Damage::cell(0, 3),
        last_cursor,
    );
    assert_eq!(
        rect,
        Some((termwin::PAD, termwin::PAD + 3 * cell, cell, cell)),
        "cursor-only Enter from deferred-wrap column must return the new cursor cell rect"
    );
    assert_eq!(surface.words(), render_ref(&win).as_slice());

    // 5. Empty damage still returns None without touching the surface.
    assert_eq!(
        win.repaint_damage(&mut surface, &look, aios_ps2kbd::Damage::none(), (0, 0)),
        None
    );
}

fn client_back_buffer_pixels(win: WinId) -> Vec<u32> {
    let client = wm::window_client_rect(win).expect("window client");
    let (x0, y0) = (client.x as usize, client.y as usize);
    let (w, h) = (client.w as usize, client.h as usize);
    let mut out = Vec::with_capacity(w * h);
    for y in 0..h {
        for x in 0..w {
            out.push(wm::back_buffer_pixel(x0 + x, y0 + y).expect("window client on screen"));
        }
    }
    out
}

#[test]
fn launcher_menu_paints_atomically_before_publication_even_if_surface_borrow_is_armed() {
    let lock = host_lock();
    let cleanup = SessionCleanup;
    boot_test_session();

    wm::set_pointer(1200, 700);
    compositor::present();
    assert!(session::terminal_window().is_valid());
    assert!(assistant_window::win().is_some());

    let refusals_before = wm::reentrancy_refusals();
    let refusal = wm::refuse_surface_borrow_for_test(1);
    assert_eq!(session::route_key(b'\t'), None);
    drop(refusal);

    let menu = session::menu_window();
    assert!(menu.is_valid(), "atomic panel creation opens the menu");
    assert_eq!(
        wm::reentrancy_refusals(),
        refusals_before,
        "open_menu must paint inside create_window_with_initialized without a separate surface borrow"
    );

    let client = wm::window_client_rect(menu).expect("menu client");
    let (w, h) = (client.w as usize, client.h as usize);
    let mut expected = vec![0u32; w * h];
    let mut surface = aios_text_render::Surface::new(&mut expected, w, h, w, FMT)
        .expect("expected menu surface");
    launcher::paint(&mut surface, &[true, true, false, false], &look::Look::DEFAULT);
    drop(surface);

    let actual = wm::with_window_surface(menu, |s| s.words().to_vec()).expect("menu surface");
    assert_eq!(actual, expected, "published menu must carry painted entries");
    assert_eq!(
        client_back_buffer_pixels(menu),
        expected,
        "painted menu must reach the composed frame without a separate damage call"
    );

    drop(cleanup);
    drop(lock);
}

#[test]
fn dismissed_launcher_menu_whose_destroy_refuses_passes_keys_rejects_zombie_reopen_and_cleans_up() {
    let lock = host_lock();
    let cleanup = SessionCleanup;
    boot_test_session();

    let term = session::terminal_window();
    assert_eq!(session::route_key(b'\t'), None);
    let menu = session::menu_window();
    assert!(menu.is_valid());

    // Dismiss the menu by clicking the exposed terminal window.
    left_click_at(600, 200);
    assert_eq!(wm::focused(), Some(term));
    assert_eq!(wm::popup_active(menu), Some(false));

    // Refuse the immediate destroy inside `reconcile_menu`; the launcher model
    // must still close so digit '1' reaches the terminal instead of closing it,
    // while `s.menu` keeps the live id for retry.
    let refusals_before = wm::reentrancy_refusals();
    let refusal = wm::refuse_destroy_borrow_for_test();
    assert_eq!(
        session::route_key(b'1'),
        Some(b'1'),
        "a dismissed menu whose destroy refuses must not swallow keys or toggle windows"
    );
    drop(refusal);
    assert_eq!(wm::reentrancy_refusals(), refusals_before.wrapping_add(1));
    assert_eq!(session::terminal_window(), term);
    assert_eq!(wm::focused(), Some(term));
    assert_eq!(session::menu_window(), menu);
    assert!(wm::window_rect(menu).is_some());

    // Pressing Tab while the zombie menu's destroy still refuses must not mark
    // the occluded zombie menu active again.
    let refusal = wm::refuse_destroy_borrow_for_test();
    assert_eq!(session::route_key(b'\t'), None);
    drop(refusal);
    assert_eq!(wm::reentrancy_refusals(), refusals_before.wrapping_add(2));
    assert_eq!(session::menu_window(), menu);

    // Once destroy succeeds, the next key cleans up the zombie menu and passes through.
    assert_eq!(session::route_key(b'x'), Some(b'x'));
    assert!(!session::menu_window().is_valid());
    assert!(wm::window_rect(menu).is_none());

    // A subsequent Tab opens a fresh active menu.
    assert_eq!(session::route_key(b'\t'), None);
    let fresh = session::menu_window();
    assert!(fresh.is_valid() && fresh != menu);
    assert_eq!(wm::popup_active(fresh), Some(true));
    assert_eq!(session::route_key(b'x'), None);

    drop(cleanup);
    drop(lock);
}

#[test]
fn bar_refusal_notice_retries_when_window_damage_is_refused() {
    let lock = host_lock();
    let cleanup = SessionCleanup;
    boot_test_session();

    wm::set_pointer(1200, 700);
    compositor::present();
    let bar = session::bar_window();
    let baseline = bar_pixels(bar);

    // Close the terminal and bring the bar to the top so `wm::raise(bar)` in
    // `repaint_bar_notice` is a no-op and `wm::damage_window(bar)` is the sole
    // damage call for the bar.
    assert_eq!(session::route_key(b'\t'), None);
    assert_eq!(session::route_key(b'1'), None);
    assert!(!session::terminal_window().is_valid());
    assert!(wm::raise(bar));
    compositor::present();
    assert_eq!(client_back_buffer_pixels(bar), baseline);

    assert_eq!(session::route_key(b'\t'), None);
    assert!(session::menu_window().is_valid());

    let refusals_before = wm::reentrancy_refusals();
    let oom = compositor::refuse_allocations();
    let dmg_refusal = wm::refuse_window_damage_borrow_for_test();
    assert_eq!(session::route_key(b'1'), None);
    drop(dmg_refusal);
    drop(oom);
    assert_eq!(wm::reentrancy_refusals(), refusals_before.wrapping_add(1));
    assert!(!session::terminal_window().is_valid());
    assert_terminal_refusal_pixels(bar, "Terminal refused: out of memory; Tab, 1 retries");

    let notice = bar_pixels(bar);
    assert_eq!(
        client_back_buffer_pixels(bar),
        baseline,
        "refused damage_window(bar) leaves composed bar stale until retried"
    );

    session::service();
    assert_eq!(
        client_back_buffer_pixels(bar),
        notice,
        "next idle service must retry damage_window(bar) and present the refusal notice"
    );
    let transfers_after = compositor::transfer_calls();
    session::service();
    assert_eq!(
        compositor::transfer_calls(),
        transfers_after,
        "bar_notice_dirty must clear after recovery"
    );

    // Reopening the terminal restores the normal bar in both surface and frame.
    assert_eq!(session::route_key(b'\t'), None);
    assert_eq!(session::route_key(b'1'), None);
    assert!(session::terminal_window().is_valid());
    assert_eq!(bar_pixels(bar), baseline);
    assert_eq!(client_back_buffer_pixels(bar), baseline);

    drop(cleanup);
    drop(lock);
}

fn assistant_pixels(win: WinId) -> Vec<u32> {
    wm::with_window_surface(win, |surface| surface.words().to_vec()).expect("assistant surface")
}

fn assert_assistant_sep_row(win: WinId, reason: Option<&str>) {
    let cell = layout::compute(1280, 800).expect("1280x800 layout").cell;
    let client = wm::window_client_rect(win).expect("assistant client");
    let cols = client.w as usize / cell;
    let rows = client.h as usize / cell;
    let sep_row = rows - 2;
    let stride = cols * cell;
    let mut expected_pixels = vec![0u32; stride * cell];
    let mut expected =
        aios_text_render::Surface::new(&mut expected_pixels, stride, cell, stride, FMT)
            .expect("expected sep row");
    for col in 0..cols {
        let ch = reason.and_then(|r| r.chars().nth(col));
        aios_text_render::draw_cell(
            &mut expected,
            col * cell,
            0,
            cell,
            cell,
            &aios_text_render::Cell {
                ch: ch.unwrap_or('-'),
                fg: if ch.is_some() { 9 } else { 8 },
                bg: 0,
                bold: false,
            },
        );
    }
    wm::with_window_surface(win, |surface| {
        for y in 0..cell {
            assert_eq!(
                &surface.row(sep_row * cell + y).expect("assistant surface row")[..stride],
                expected.row(y).expect("expected row"),
                "assistant separator row mismatch for reason={reason:?}"
            );
        }
    })
    .expect("assistant surface");
}

#[test]
fn assistant_damage_refusal_after_render_retries_full_window_damage_on_next_service() {
    let lock = host_lock();
    let cleanup = SessionCleanup;
    boot_test_session();

    let assistant = assistant_window::win().expect("assistant window");
    assert!(wm::focus(assistant));
    // Park the pointer outside the assistant client area (x=994..1268).
    wm::set_pointer(0, 0);
    compositor::present();

    let baseline = assistant_pixels(assistant);
    assert_eq!(client_back_buffer_pixels(assistant), baseline);

    // Type a character into the assistant, then arm a 1-shot borrow refusal on
    // `wm::damage_window_rect`. `Assistant::render` paints the client surface
    // and commits `self.grid`, so the next idle `service()` gets `RenderDamage::NONE`
    // and must still retry `wm::damage_window(assistant)` via `damage_dirty`.
    assert_eq!(
        wm::handle_key(&key(Key::A, Action::Press, false)),
        Some(assistant)
    );
    let refusals_before = wm::reentrancy_refusals();
    let dmg_refusal = wm::refuse_window_damage_borrow_for_test();
    session::service();
    drop(dmg_refusal);
    assert_eq!(wm::reentrancy_refusals(), refusals_before.wrapping_add(1));

    let after_surface = assistant_pixels(assistant);
    assert_ne!(
        after_surface, baseline,
        "Assistant::render painted the echoed key into the client surface"
    );
    assert_eq!(
        client_back_buffer_pixels(assistant),
        baseline,
        "refused damage_window_rect leaves composed assistant stale until retried"
    );

    session::service();
    assert_eq!(
        client_back_buffer_pixels(assistant),
        after_surface,
        "next idle service must retry damage_window(assistant) and present the echoed key"
    );

    let transfers_after = compositor::transfer_calls();
    session::service();
    assert_eq!(
        compositor::transfer_calls(),
        transfers_after,
        "assistant damage_dirty must clear after recovery"
    );

    drop(cleanup);
    drop(lock);
}

#[test]
fn assistant_key_queue_overflow_reports_drop_once_and_resets_on_reopen() {
    let lock = host_lock();
    let cleanup = SessionCleanup;
    boot_test_session();

    let assistant = assistant_window::win().expect("assistant window");
    assert!(wm::focus(assistant));
    wm::set_pointer(0, 0);
    compositor::present();
    let logs = crate::desktop_host::captured_logs::capture();

    // Normal typing within queue capacity logs nothing and leaves sep_row clean.
    assert_eq!(
        wm::handle_key(&key(Key::A, Action::Press, false)),
        Some(assistant)
    );
    session::service();
    assert!(logs.take().is_empty());
    assert_assistant_sep_row(assistant, None);

    // Overflow the 32-slot assistant EventQueue by 3 (1 release + 34 presses).
    assert_eq!(
        wm::handle_key(&key(Key::LShift, Action::Release, false)),
        Some(assistant)
    );
    for _ in 0..(aios_ps2kbd::QUEUE_CAPACITY + 2) {
        assert_eq!(
            wm::handle_key(&key(Key::X, Action::Press, false)),
            Some(assistant)
        );
    }
    assert_eq!(wm::dropped_keys(assistant), 3);

    // First service drains surviving keys, logs overflow once, and paints KEYS_DROPPED.
    session::service();
    assert_eq!(
        logs.take(),
        vec!["[DESKTOP] assistant key queue overflow dropped=3".to_string()]
    );
    assert_assistant_sep_row(assistant, Some(assistant::KEYS_DROPPED));

    // Second service with no new drop is quiet while banner stays visible until edited.
    session::service();
    assert!(logs.take().is_empty());
    assert_assistant_sep_row(assistant, Some(assistant::KEYS_DROPPED));

    // Busy-compositor refusal (wm::dropped_keys returning 0) neither logs nor resets watermark.
    let bar = session::bar_window();
    assert!(wm::with_window_surface(bar, |_| {
        session::service();
    })
    .is_some());
    assert!(logs.take().is_empty());
    session::service();
    assert!(logs.take().is_empty());

    // Editing the input clears the refusal banner without re-logging the old drop.
    assert_eq!(
        wm::handle_key(&key(Key::Backspace, Action::Press, false)),
        Some(assistant)
    );
    session::service();
    assert!(logs.take().is_empty());
    assert_assistant_sep_row(assistant, None);

    // Another overflow burst advances dropped 3 -> 5, logs once, and re-shows KEYS_DROPPED.
    for _ in 0..(aios_ps2kbd::QUEUE_CAPACITY + 2) {
        assert_eq!(
            wm::handle_key(&key(Key::Y, Action::Press, false)),
            Some(assistant)
        );
    }
    assert_eq!(wm::dropped_keys(assistant), 5);
    session::service();
    assert_eq!(
        logs.take(),
        vec!["[DESKTOP] assistant key queue overflow dropped=5".to_string()]
    );
    assert_assistant_sep_row(assistant, Some(assistant::KEYS_DROPPED));

    // Closing and reopening the assistant resets the drop watermark for the new window.
    assert_eq!(session::route_key(b'\t'), None);
    assert_eq!(session::route_key(b'2'), None);
    assert!(assistant_window::win().is_none());
    assert_eq!(session::route_key(b'\t'), None);
    assert_eq!(session::route_key(b'2'), None);
    let reopened = assistant_window::win().expect("reopened assistant");
    assert_ne!(reopened, assistant);
    assert_eq!(wm::focused(), Some(reopened));
    let toggle_logs = logs.take();
    assert!(
        toggle_logs.iter().any(|line| line.contains("assistant closed"))
            && toggle_logs.iter().any(|line| line.contains("assistant opened"))
    );

    for _ in 0..=aios_ps2kbd::QUEUE_CAPACITY {
        assert_eq!(
            wm::handle_key(&key(Key::Z, Action::Press, false)),
            Some(reopened)
        );
    }
    assert_eq!(wm::dropped_keys(reopened), 1);
    session::service();
    assert_eq!(
        logs.take(),
        vec!["[DESKTOP] assistant key queue overflow dropped=1".to_string()]
    );
    assert_assistant_sep_row(reopened, Some(assistant::KEYS_DROPPED));

    drop(logs);
    drop(cleanup);
    drop(lock);
}

#[test]
fn topbar_keeps_live_memory_visible_by_sharing_spare_space_between_items() {
    // Exact pixel expectations for a 28px bar. A fifth digit takes 16px at
    // 2x. The four gaps can each give back 4px, down to one glyph apiece.
    let theme = look::Look::DEFAULT;
    let h = 28;
    for (w, scale, gap, used, total, show_mem) in [
        (200, 1, 18, 10_000, 16_384, false),
        (514, 1, 17, 100_000, 131_072, true),
        (800, 1, 18, 10_000, 16_384, true),
        (963, 1, 18, 10_000, 16_384, true),
        (964, 2, 36, 9_999, 16_384, true),
        (964, 2, 32, 10_000, 16_384, true),
        (965, 2, 32, 10_000, 16_384, true),
        (979, 2, 35, 10_000, 16_384, true),
        (980, 2, 36, 10_000, 16_384, true),
        (964, 2, 16, 1_000_000, 2_000_000, true),
        (964, 2, 36, 1_000_000, 10_000_000, false),
        (1024, 2, 35, 999_999, 1_048_576, true),
        (1280, 2, 36, 10_000, 16_384, true),
    ] {
        let data = topbar::BarData {
            cpu_online: 16,
            cpu_total: 16,
            mem_used_kb: used * 1024,
            mem_total_kb: total * 1024,
            ..topbar::BarData::UNAVAILABLE
        };
        let mem = format!("MEM {used}/{total} MiB");
        let stride = w + 3;
        let glyph = 8 * scale;
        let y = (h - glyph) / 2;
        let name = 12 + 14 * scale;
        let hint = name + 4 * glyph + gap;
        let clock = w - 12 - 8 * glyph;
        let cpu = clock - gap - 9 * glyph;
        for fmt in [PixelFormat::GOP_BGR, PixelFormat::GOP_RGB] {
            const CAT_MARK_ART: [&str; 8] = [
                ".#....#.",
                "###..###",
                "########",
                "##.##.##",
                "########",
                "###..###",
                ".######.",
                "..####..",
            ];
            let mut expected = vec![0x1234_5678; stride * h + 5];
            let mut actual = expected.clone();
            {
                let mut s = aios_text_render::Surface::new(&mut expected, w, h, stride, fmt).unwrap();
                let bg = theme.bar_bg.to_pixel(fmt);
                let accent = theme.bar_accent.to_pixel(fmt);
                s.fill_rect(0, 0, w, h, bg);
                for (ry, row_art) in CAT_MARK_ART.iter().enumerate() {
                    for (rx, ch) in row_art.bytes().enumerate() {
                        if ch == b'#' {
                            s.fill_rect(12 + rx * scale, y + ry * scale, scale, scale, accent);
                        }
                    }
                }
                look::draw_text(&mut s, name, y, "MEOW", theme.bar_fg, scale);
                look::draw_text(&mut s, clock, y, "--:--:--", theme.bar_fg, scale);
                if w != 200 {
                    look::draw_text(&mut s, hint, y, "Tab: menu", theme.bar_dim, scale);
                    look::draw_text(&mut s, cpu, y, "CPU 16/16", theme.bar_dim, scale);
                }
                if show_mem {
                    let x = cpu - gap - mem.len() * glyph;
                    assert!(x >= hint + 9 * glyph + gap);
                    look::draw_text(&mut s, x, y, &mem, theme.bar_dim, scale);
                }
            }
            let mut s = aios_text_render::Surface::new(&mut actual, w, h, stride, fmt).unwrap();
            topbar::paint(&mut s, &data, &theme);
            let mismatch = actual.iter().zip(&expected).position(|(a, b)| a != b);
            assert_eq!(mismatch, None, "width {w}, {mem}, format {fmt:?}");
            // Verify the brand mark is the shaped cat silhouette, not a filled square.
            assert_eq!(actual[y * stride + 12], theme.bar_bg.to_pixel(fmt));
            assert_eq!(actual[y * stride + 12 + scale], theme.bar_accent.to_pixel(fmt));
            assert_eq!(actual[(y + 4 * scale) * stride + 12], theme.bar_accent.to_pixel(fmt));
        }
    }
}

fn info_pixels(info_win: WinId) -> Vec<u32> {
    wm::with_window_surface(info_win, |surface| surface.words().to_vec()).expect("info surface")
}

fn bar_data_of(snapshot: info::SystemInfo) -> topbar::BarData {
    topbar::BarData {
        clock: snapshot.clock.map(|c| (c.hour, c.minute, c.second)),
        uptime_secs: snapshot.uptime_secs,
        cpu_online: snapshot.cpu_online,
        cpu_total: snapshot.cpu_total,
        mem_used_kb: snapshot.mem_used_kb,
        mem_total_kb: snapshot.mem_total_kb,
    }
}

fn render_expected_bar(bar: WinId, data: &topbar::BarData) -> Vec<u32> {
    let client = wm::window_client_rect(bar).expect("bar client");
    let (w, h) = (client.w as usize, client.h as usize);
    let mut expected = vec![0u32; w * h];
    let mut surface = aios_text_render::Surface::new(&mut expected, w, h, w, FMT)
        .expect("expected bar surface");
    topbar::paint(&mut surface, data, &look::Look::DEFAULT);
    drop(surface);
    expected
}

fn render_expected_info(info_win: WinId, data: &topbar::BarData) -> Vec<u32> {
    let client = wm::window_client_rect(info_win).expect("info client");
    let (w, h) = (client.w as usize, client.h as usize);
    let mut expected = vec![0u32; w * h];
    let mut surface = aios_text_render::Surface::new(&mut expected, w, h, w, FMT)
        .expect("expected info surface");
    sysinfo::paint(&mut surface, data, &look::Look::DEFAULT);
    drop(surface);
    expected
}

#[test]
fn sysinfo_and_bar_refresh_retries_refused_paint_and_damage() {
    let lock = host_lock();
    let cleanup = SessionCleanup;
    let clock_guard = crate::arch::x86_64::apic::arm_clock_for_test(1_000, 10_000);
    let snap0 = info::SystemInfo {
        uptime_secs: 10,
        cpu_online: 2,
        cpu_total: 4,
        mem_total_kb: 2048 * 1024,
        mem_used_kb: 256 * 1024,
        clock: Some(info::WallClock {
            hour: 1,
            minute: 2,
            second: 3,
        }),
    };
    let info_guard = info::arm_for_test(snap0);
    boot_test_session();

    // Park the pointer inside the assistant frame, clear of both bar and info.
    wm::set_pointer(1200, 700);
    compositor::present();
    let bar = session::bar_window();
    let info_win = session::info_window();

    let bar0 = render_expected_bar(bar, &bar_data_of(snap0));
    let info0 = render_expected_info(info_win, &bar_data_of(snap0));
    assert_eq!(bar_pixels(bar), bar0);
    assert_eq!(client_back_buffer_pixels(bar), bar0);
    assert_eq!(info_pixels(info_win), info0);
    assert_eq!(client_back_buffer_pixels(info_win), info0);

    // An idle tick before the 1 s interval must not transfer anything.
    let idle_transfers = compositor::transfer_calls();
    session::service();
    assert_eq!(compositor::transfer_calls(), idle_transfers);

    // 1) Refused paint_bar (2nd surface borrow after assistant_window::render):
    //    info updates immediately; bar retries on the next service pass without
    //    waiting for another timer tick or data change.
    let snap1 = info::SystemInfo {
        uptime_secs: 11,
        mem_used_kb: 512 * 1024,
        clock: Some(info::WallClock {
            hour: 1,
            minute: 2,
            second: 4,
        }),
        ..snap0
    };
    let bar1 = render_expected_bar(bar, &bar_data_of(snap1));
    let info1 = render_expected_info(info_win, &bar_data_of(snap1));
    assert_ne!(bar1, bar0);
    assert_ne!(info1, info0);

    info::set_for_test(snap1);
    crate::arch::x86_64::apic::advance_tsc_for_test(1_000);
    let refusals_before = wm::reentrancy_refusals();
    let refusal = wm::refuse_surface_borrow_for_test(2);
    session::service();
    drop(refusal);
    assert_eq!(wm::reentrancy_refusals(), refusals_before.wrapping_add(1));
    assert_eq!(bar_pixels(bar), bar0, "refused paint_bar leaves bar surface stale");
    assert_eq!(client_back_buffer_pixels(bar), bar0);
    assert_eq!(info_pixels(info_win), info1, "info still refreshes when only bar paint refuses");
    assert_eq!(client_back_buffer_pixels(info_win), info1);

    session::service();
    assert_eq!(bar_pixels(bar), bar1, "next service retries refused bar paint");
    assert_eq!(client_back_buffer_pixels(bar), bar1);
    let transfers_after = compositor::transfer_calls();
    session::service();
    assert_eq!(
        compositor::transfer_calls(),
        transfers_after,
        "bar_refresh_dirty must clear after recovery"
    );

    // 2) Refused wm::damage_window(bar): paint_bar writes bar2 to the surface
    //    while composed pixels stay bar1; next service retries bar damage.
    let snap2 = info::SystemInfo {
        uptime_secs: 12,
        mem_used_kb: 768 * 1024,
        clock: Some(info::WallClock {
            hour: 1,
            minute: 2,
            second: 5,
        }),
        ..snap0
    };
    let bar2 = render_expected_bar(bar, &bar_data_of(snap2));
    let info2 = render_expected_info(info_win, &bar_data_of(snap2));
    assert_ne!(bar2, bar1);
    assert_ne!(info2, info1);

    info::set_for_test(snap2);
    crate::arch::x86_64::apic::advance_tsc_for_test(1_000);
    let refusals_before = wm::reentrancy_refusals();
    let refusal = wm::refuse_window_damage_borrow_for_test();
    session::service();
    drop(refusal);
    assert_eq!(wm::reentrancy_refusals(), refusals_before.wrapping_add(1));
    assert_eq!(bar_pixels(bar), bar2, "paint_bar updated the bar surface");
    assert_eq!(
        client_back_buffer_pixels(bar),
        bar1,
        "refused damage_window(bar) leaves composed bar stale until retried"
    );
    assert_eq!(client_back_buffer_pixels(info_win), info2);

    session::service();
    assert_eq!(
        client_back_buffer_pixels(bar),
        bar2,
        "next service retries refused bar damage without another data change"
    );
    let transfers_after = compositor::transfer_calls();
    session::service();
    assert_eq!(compositor::transfer_calls(), transfers_after);

    // 3) Refused paint_info (3rd surface borrow: assistant, bar, info), then
    // 4) Refused wm::damage_window(info) on the retry pass (bar_refresh_dirty
    //    is already false, so damage_window(info) is the sole damage call).
    let snap3 = info::SystemInfo {
        uptime_secs: 13,
        mem_used_kb: 1024 * 1024,
        clock: Some(info::WallClock {
            hour: 1,
            minute: 2,
            second: 6,
        }),
        ..snap0
    };
    let bar3 = render_expected_bar(bar, &bar_data_of(snap3));
    let info3 = render_expected_info(info_win, &bar_data_of(snap3));
    assert_ne!(bar3, bar2);
    assert_ne!(info3, info2);

    info::set_for_test(snap3);
    crate::arch::x86_64::apic::advance_tsc_for_test(1_000);
    let refusals_before = wm::reentrancy_refusals();
    let refusal = wm::refuse_surface_borrow_for_test(3);
    session::service();
    drop(refusal);
    assert_eq!(wm::reentrancy_refusals(), refusals_before.wrapping_add(1));
    assert_eq!(client_back_buffer_pixels(bar), bar3);
    assert_eq!(info_pixels(info_win), info2, "refused paint_info leaves info surface stale");
    assert_eq!(client_back_buffer_pixels(info_win), info2);

    let refusals_before = wm::reentrancy_refusals();
    let refusal = wm::refuse_window_damage_borrow_for_test();
    session::service();
    drop(refusal);
    assert_eq!(wm::reentrancy_refusals(), refusals_before.wrapping_add(1));
    assert_eq!(info_pixels(info_win), info3, "retry paint_info wrote new sysinfo pixels");
    assert_eq!(
        client_back_buffer_pixels(info_win),
        info2,
        "refused damage_window(info) leaves composed sysinfo stale until retried"
    );

    session::service();
    assert_eq!(
        client_back_buffer_pixels(info_win),
        info3,
        "next service retries refused info damage without another data change"
    );
    let transfers_after = compositor::transfer_calls();
    session::service();
    assert_eq!(
        compositor::transfer_calls(),
        transfers_after,
        "info_refresh_dirty must clear after recovery"
    );

    drop(info_guard);
    drop(clock_guard);
    drop(cleanup);
    drop(lock);
}

#[test]
fn launcher_open_menu_refusal_resets_launcher_and_recovers() {
    let lock = host_lock();
    let cleanup = SessionCleanup;
    boot_test_session();

    let bar = session::bar_window();
    let baseline = bar_pixels(bar);
    let term = session::terminal_window();
    let assistant = assistant_window::win();
    assert!(assistant.is_some());
    let base_count = wm::window_count();
    let focus_before = wm::focused();
    let logs = crate::desktop_host::captured_logs::capture();

    // 1. Out-of-memory surface allocation refusal in open_menu resets s.launcher,
    //    paints a visible bar notice, and keeps the desktop running.
    let refusal = compositor::refuse_allocations();
    assert_eq!(session::route_key(b'\t'), None);
    drop(refusal);

    assert!(!session::menu_window().is_valid());
    assert_eq!(wm::window_count(), base_count, "refused menu must not publish a window");
    assert_eq!(wm::focused(), focus_before, "refused menu must not steal focus");
    assert!(session::is_running());
    assert_terminal_refusal_pixels(bar, "Launcher refused: out of memory; Tab retries");
    assert_eq!(client_back_buffer_pixels(bar), bar_pixels(bar));
    assert!(
        logs.take()
            .iter()
            .any(|line| line.contains("[DESKTOP] launcher: the window manager refused the menu")),
        "OOM menu refusal must log its diagnostic"
    );
    assert_eq!(session::route_key(b'x'), Some(b'x'), "no stale launcher state swallows keys");
    assert_eq!(session::route_key(b'1'), Some(b'1'), "digit must not toggle terminal without a menu");
    assert_eq!(session::route_key(b'2'), Some(b'2'), "digit must not toggle assistant without a menu");
    assert_eq!(session::terminal_window(), term);
    assert_eq!(assistant_window::win(), assistant);

    // Next attempt opens a live, active menu and clears the launcher notice.
    assert_eq!(session::route_key(b'\t'), None);
    let menu = session::menu_window();
    assert!(menu.is_valid());
    assert_eq!(wm::popup_active(menu), Some(true));
    assert_eq!(bar_pixels(bar), baseline, "opening the menu clears its refusal notice");
    assert_eq!(client_back_buffer_pixels(bar), baseline);
    assert_eq!(session::route_key(b'x'), None);
    assert_eq!(session::route_key(b'\t'), None);
    assert!(!session::menu_window().is_valid());

    // 2. Busy WM borrow (menu_rect() -> wm::screen() == None) logs once, defers
    //    its bar notice until service(), and resets s.launcher.
    let _ = logs.take();
    assert!(wm::with_window_surface(bar, |_| {
        assert_eq!(session::route_key(b'\t'), None);
    })
    .is_some());
    assert!(!session::menu_window().is_valid());
    assert_eq!(wm::window_count(), base_count);
    assert!(session::is_running());
    assert!(
        logs.take()
            .iter()
            .any(|line| line.contains("[DESKTOP] launcher: window manager unavailable; menu refused")),
        "busy-borrow menu refusal must log a serial diagnostic"
    );
    assert_eq!(bar_pixels(bar), baseline, "refused bar paint did not touch borrowed surface");
    session::service();
    assert_terminal_refusal_pixels(
        bar,
        "Launcher refused: window manager unavailable; Tab retries",
    );
    assert_eq!(client_back_buffer_pixels(bar), bar_pixels(bar));
    assert_eq!(session::route_key(b'x'), Some(b'x'));
    assert_eq!(session::route_key(b'1'), Some(b'1'));
    assert_eq!(session::terminal_window(), term);

    assert_eq!(session::route_key(b'\t'), None);
    let menu_after_busy = session::menu_window();
    assert!(menu_after_busy.is_valid());
    assert_eq!(wm::popup_active(menu_after_busy), Some(true));
    assert_eq!(bar_pixels(bar), baseline);
    assert_eq!(session::route_key(b'\t'), None);
    assert!(!session::menu_window().is_valid());

    // 3. Full window table (MAX_WINDOWS) shows a bar notice and clears it once a slot frees.
    let mut fillers = Vec::new();
    while wm::window_count() < wm::MAX_WINDOWS {
        fillers.push(
            wm::create_window("filler", Rect::new(40, 40, 120, 80))
                .expect("filler fits below MAX_WINDOWS"),
        );
    }
    let focus_when_full = wm::focused();
    let _ = logs.take();
    assert_eq!(session::route_key(b'\t'), None);
    assert!(!session::menu_window().is_valid());
    assert_eq!(wm::window_count(), wm::MAX_WINDOWS);
    assert_eq!(wm::focused(), focus_when_full);
    assert!(session::is_running());
    assert_terminal_refusal_pixels(bar, "Launcher refused: window limit; Tab retries");
    assert_eq!(client_back_buffer_pixels(bar), bar_pixels(bar));
    assert!(
        logs.take()
            .iter()
            .any(|line| line.contains("[DESKTOP] launcher: the window manager refused the menu")),
        "MAX_WINDOWS menu refusal must log its diagnostic"
    );
    assert_eq!(session::route_key(b'x'), Some(b'x'));
    assert_eq!(session::route_key(b'1'), Some(b'1'));
    assert_eq!(session::terminal_window(), term);

    assert!(wm::destroy_window(fillers.pop().expect("at least one filler")));
    assert_eq!(session::route_key(b'\t'), None);
    let menu_after_free = session::menu_window();
    assert!(menu_after_free.is_valid());
    assert_eq!(wm::popup_active(menu_after_free), Some(true));
    assert_eq!(bar_pixels(bar), baseline);
    assert_eq!(session::route_key(b'\t'), None);
    assert!(!session::menu_window().is_valid());
    for id in fillers {
        assert!(wm::destroy_window(id));
    }

    drop(logs);
    drop(cleanup);
    drop(lock);
}

#[test]
fn assistant_reopen_refusal_preserves_session_and_recovers() {
    let lock = host_lock();
    let cleanup = SessionCleanup;
    boot_test_session();

    let bar = session::bar_window();
    let term = session::terminal_window();
    assert!(assistant_window::win().is_some());
    assert_eq!(llm_bridge_glue::starts(), 1);
    assert_eq!(llm_bridge_glue::stops(), 0);

    // Close the assistant via the launcher first.
    let baseline = bar_pixels(bar);
    assert_eq!(session::route_key(b'\t'), None);
    assert_eq!(session::route_key(b'2'), None);
    assert!(assistant_window::win().is_none());
    assert!(!session::menu_window().is_valid());
    assert_eq!(bar_pixels(bar), baseline, "ordinary assistant close does not change the bar");
    assert_eq!(llm_bridge_glue::stops(), 1);
    let closed_count = wm::window_count();
    let focus_before = wm::focused();
    let logs = crate::desktop_host::captured_logs::capture();

    // 1. OOM allocation refusal during assistant_window::open paints a visible bar
    //    notice, leaves no partial window, and does not start the transport.
    assert_eq!(session::route_key(b'\t'), None);
    assert!(session::menu_window().is_valid());
    let _ = logs.take();
    let refusal = compositor::refuse_allocations();
    assert_eq!(session::route_key(b'2'), None);
    drop(refusal);

    assert!(assistant_window::win().is_none());
    assert!(!session::menu_window().is_valid());
    assert_eq!(wm::window_count(), closed_count, "refused reopen must not leak a window");
    assert_eq!(wm::focused(), focus_before, "refused reopen must not steal focus");
    assert_eq!(llm_bridge_glue::starts(), 1, "refused reopen must not start transport");
    assert!(session::is_running());
    assert_terminal_refusal_pixels(bar, "Assistant refused: could not open; Tab, 2 retries");
    assert_eq!(client_back_buffer_pixels(bar), bar_pixels(bar));
    let oom_logs = logs.take();
    assert!(
        oom_logs
            .iter()
            .any(|line| line.contains("[DESKTOP] assistant skipped: window or panel preparation refused")),
        "OOM assistant reopen refusal must log its diagnostic"
    );
    assert!(!oom_logs.iter().any(|line| line.contains("assistant opened")));
    assert_eq!(session::route_key(b'x'), Some(b'x'), "no stale launcher state after refusal");
    assert_eq!(session::route_key(b'1'), Some(b'1'));
    assert_eq!(session::terminal_window(), term);
    session::service();
    assert!(assistant_window::win().is_none());
    assert!(session::is_running());
    assert_terminal_refusal_pixels(bar, "Assistant refused: could not open; Tab, 2 retries");

    // 2. Busy WM borrow during toggle_assistant: wm::screen() returns None, so it logs
    //    window manager unavailable (not "no room") and defers its bar notice to service().
    assert_eq!(session::route_key(b'\t'), None);
    assert!(session::menu_window().is_valid());
    let _ = logs.take();
    assert!(wm::with_window_surface(bar, |_| {
        assert_eq!(session::route_key(b'2'), None);
    })
    .is_some());
    assert!(assistant_window::win().is_none());
    assert_eq!(llm_bridge_glue::starts(), 1);
    assert!(session::is_running());
    session::service();
    assert!(!session::menu_window().is_valid());
    assert_eq!(wm::window_count(), closed_count);
    assert_terminal_refusal_pixels(
        bar,
        "Assistant refused: window manager unavailable; Tab, 2 retries",
    );
    assert_eq!(client_back_buffer_pixels(bar), bar_pixels(bar));
    assert_eq!(session::route_key(b'x'), Some(b'x'));
    let busy_logs = logs.take();
    assert!(
        busy_logs
            .iter()
            .any(|line| line.contains("[DESKTOP] launcher: window manager unavailable; assistant refused")),
        "busy WM borrow must report window manager unavailable"
    );
    assert!(
        !busy_logs.iter().any(|line| line.contains("no room for the assistant")),
        "busy WM borrow must not log misleading 'no room for the assistant'"
    );
    assert!(
        !busy_logs.iter().any(|line| line.contains("assistant opened")),
        "busy borrow must not open the assistant"
    );

    // 3. Next attempt after refusals clear reopens the assistant, restarts transport,
    //    and restores the normal top bar.
    assert_eq!(session::route_key(b'\t'), None);
    assert_eq!(session::route_key(b'2'), None);
    let reopened = assistant_window::win().expect("assistant must reopen after refusal clears");
    assert!(!session::menu_window().is_valid());
    assert_eq!(wm::focused(), Some(reopened));
    assert_eq!(wm::window_count(), closed_count + 1);
    assert_eq!(llm_bridge_glue::starts(), 2);
    assert_eq!(bar_pixels(bar), baseline, "successful assistant reopen clears the bar notice");
    assert_eq!(client_back_buffer_pixels(bar), baseline);
    assert_eq!(session::route_key(b'x'), Some(b'x'));
    assert!(
        logs.take()
            .iter()
            .any(|line| line.contains("[DESKTOP] launcher: assistant opened")),
        "successful reopen must log assistant opened"
    );

    drop(logs);
    drop(cleanup);
    drop(lock);
}

#[test]
fn boot_without_descriptor_stays_quiet_and_refreshes_framebuffer_ownership_on_retry() {
    let _lock = host_lock();
    let _cleanup = SessionCleanup;
    session::reset_for_test();
    llm_bridge_glue::reset();

    // A prior boot stage owns a real window. Losing the descriptor must
    // neither adopt that compositor nor hand its pixels to the fallback.
    assert_eq!(compositor::init_from_graphics().unwrap(), wm::Startup::New);
    let prior = wm::create_window("prior owner", Rect::new(10, 10, 100, 60)).unwrap();
    let absent = crate::graphics::refuse_descriptor_for_test();
    let logs = crate::desktop_host::captured_logs::capture();
    assert!(!session::boot());
    assert!(!session::is_running());
    assert!(!session::fb_takeover_allowed());
    assert!(!session::display_available());
    assert!(wm::compositor_installed());
    assert_eq!(wm::window_count(), 1);
    assert_eq!(wm::window_title(prior).as_deref(), Some("prior owner"));
    assert_eq!(llm_bridge_glue::starts(), 0);
    assert!(logs.take().is_empty(), "no descriptor is silent by design");

    // Only the original owner releases its compositor. Do not reset the
    // session here: the next attempt must replace the stale refusal itself.
    assert_eq!(wm::dispose_owned(), Ok(()));
    assert!(!session::fb_takeover_allowed());
    assert!(!session::display_available());
    assert!(!session::boot());
    assert!(!session::is_running());
    assert!(!wm::compositor_installed());
    assert_eq!(wm::window_count(), 0);
    assert!(session::fb_takeover_allowed());
    assert!(session::display_available());
    assert_eq!(llm_bridge_glue::starts(), 0);
    assert!(logs.take().is_empty(), "a headless retry must also be silent");

    drop(absent);
    assert!(session::boot());
    assert!(session::is_running());
    assert!(wm::compositor_installed());
    assert!(!session::display_available());
    assert_eq!(llm_bridge_glue::starts(), 1);
    let retried = logs.take();
    assert_eq!(
        retried
            .iter()
            .filter(|line| line.as_str() == session::READY_MARKER)
            .count(),
        1
    );
}

#[test]
fn boot_heap_shortfall_and_underflow_refuse_before_first_frame_then_exact_fit_commits() {
    use crate::mm::heap;

    // Independent budget: desktop bookkeeping, assistant transcript, shell slack.
    const NEED: usize = (64 + 64 + 256) * 1024;
    const USED: usize = 17;
    const PEAK: usize = 31;
    const REFUSAL: &str = "[DESKTOP] heap cannot hold the desktop; serial console only";
    let _lock = host_lock();
    let cleanup = SessionCleanup;
    session::reset_for_test();
    llm_bridge_glue::reset();
    let logs = crate::desktop_host::captured_logs::capture();
    let before = compositor::transfer_calls();
    let boot = |size| heap::with_snapshot_for_test((size, USED, PEAK), session::boot);
    let snapshot = |free: usize| {
        format!(
            "[DESKTOP] boot screen=1280x800 cell=16 heap free={free} need={NEED} peak_used={PEAK}"
        )
    };
    let readings = || (heap::size_bytes(), heap::used_bytes(), heap::peak_used_bytes());

    // Start without another owner. The second reading must saturate, never wrap.
    assert!(!wm::compositor_installed());
    for (size, free) in [(NEED + USED - 1, NEED - 1), (USED - 1, 0)] {
        assert!(!boot(size));
        assert_eq!(readings(), (usize::MAX, 0, 0));
        assert_eq!(logs.take(), [snapshot(free), REFUSAL.to_owned()]);
        assert!(!session::is_running());
        assert!(!wm::compositor_installed());
        assert_eq!(wm::window_count(), 0);
        assert!(assistant_window::win().is_none());
        assert!(session::fb_takeover_allowed());
        assert!(session::display_available());
        assert_eq!(compositor::transfer_calls(), before);
        assert_eq!((llm_bridge_glue::starts(), llm_bridge_glue::stops()), (0, 0));
    }

    // No session reset between refusals and the exact-fit retry.
    assert!(boot(NEED + USED));
    assert_eq!(readings(), (usize::MAX, 0, 0));
    assert!(session::is_running());
    assert!(wm::compositor_installed());
    assert_eq!(wm::window_count(), 4);
    assert!(assistant_window::win().is_some());
    assert!(!session::display_available());
    assert_eq!(compositor::transfer_calls(), before + 1);
    assert_eq!((llm_bridge_glue::starts(), llm_bridge_glue::stops()), (1, 0));
    let retried = logs.take();
    assert_eq!(retried.first(), Some(&snapshot(NEED)));
    assert!(!retried.iter().any(|line| line == REFUSAL));
    assert_eq!(retried.iter().filter(|line| line.as_str() == session::READY_MARKER).count(), 1);

    drop(cleanup);
    assert!(!session::is_running());
    assert!(!wm::compositor_installed());
    assert!(assistant_window::win().is_none());
    assert!(session::display_available());
}

#[test]
fn boot_with_no_layout_logs_the_screen_skips_ready_and_retries_clean() {
    let lock = host_lock();
    let cleanup = SessionCleanup;
    // 1x1 fails `layout::compute` (narrower than `2 * GAP`) before any compositor.
    let screen = crate::graphics::set_screen_for_test(1, 1);
    session::reset_for_test();
    llm_bridge_glue::reset();
    let logs = crate::desktop_host::captured_logs::capture();

    assert!(!session::boot(), "a 1x1 screen has no layout and must not boot");
    assert!(!session::is_running());
    assert!(!wm::compositor_installed(), "layout refusal returns before the compositor");
    assert_eq!(wm::window_count(), 0);
    assert_eq!(llm_bridge_glue::starts(), 0, "a layout refusal must not start transport");
    assert!(
        session::fb_takeover_allowed(),
        "nothing was taken, so the fallback stays usable"
    );
    let refused = logs.take();
    let no_layout = "[DESKTOP] no layout for a 1x1 screen; serial console only";
    assert_eq!(refused.iter().filter(|line| line.as_str() == no_layout).count(), 1);
    assert!(!refused.iter().any(|line| line == session::READY_MARKER));

    drop(screen);
    assert!(session::boot(), "a later 1280x800 attempt boots after the layout refusal");
    assert!(session::is_running());
    let retried = logs.take();
    assert_eq!(
        retried
            .iter()
            .filter(|line| line.as_str() == session::READY_MARKER)
            .count(),
        1
    );
    assert!(!retried.iter().any(|line| line.as_str() == no_layout));

    drop(logs);
    drop(cleanup);
    drop(lock);
}

#[test]
fn boot_leaves_an_existing_compositor_with_its_owner_and_skips_ready() {
    let lock = host_lock();
    let cleanup = SessionCleanup;
    session::reset_for_test();
    llm_bridge_glue::reset();
    // Same screen as the host descriptor, so the second init is `Startup::Existing`.
    let ownership = compositor::init_from_graphics().expect("the host screen installs");
    assert_eq!(ownership, wm::Startup::New);
    assert!(wm::compositor_installed());
    assert_eq!(wm::window_count(), 0);
    let logs = crate::desktop_host::captured_logs::capture();

    assert!(!session::boot(), "boot must not adopt a compositor it did not install");
    assert!(!session::is_running());
    assert!(wm::compositor_installed(), "the preexisting compositor stays installed");
    assert_eq!(wm::window_count(), 0);
    assert_eq!(llm_bridge_glue::starts(), 0);
    assert!(
        !session::fb_takeover_allowed(),
        "an existing owner keeps the fallback serial"
    );
    let refused = logs.take();
    let existing = "[DESKTOP] a compositor already exists; leaving it to its owner";
    assert_eq!(refused.iter().filter(|line| line.as_str() == existing).count(), 1);
    assert!(!refused.iter().any(|line| line == session::READY_MARKER));

    assert!(!session::boot(), "a second attempt still leaves the compositor to its owner");
    let again = logs.take();
    assert_eq!(again.iter().filter(|line| line.as_str() == existing).count(), 1);
    assert!(!again.iter().any(|line| line == session::READY_MARKER));
    assert!(wm::compositor_installed());
    assert!(!session::is_running());

    drop(logs);
    drop(cleanup);
    drop(lock);
}

#[test]
fn boot_and_dispose_refuse_a_live_surface_borrow_then_retry_after_owner_release() {
    let _lock = host_lock();
    let _cleanup = SessionCleanup;
    session::reset_for_test();
    llm_bridge_glue::reset();

    assert_eq!(compositor::init_from_graphics().unwrap(), wm::Startup::New);
    let prior = wm::create_window("borrowed owner", Rect::new(10, 10, 100, 60)).unwrap();
    let logs = crate::desktop_host::captured_logs::capture();
    let before = wm::reentrancy_refusals();
    assert!(session::fb_takeover_allowed());

    // Hold a real compositor borrow across both operations. Keep assertions
    // outside the callback so a failed expectation cannot strand the borrow.
    let observed = wm::with_window_surface(prior, |_| {
        let available = session::display_available();
        let booted = session::boot();
        let release = wm::dispose_owned();
        (available, booted, release, wm::compositor_installed())
    });
    assert_eq!(observed, Some((false, false, Err(wm::WmError::Busy), true)));
    assert_eq!(wm::reentrancy_refusals(), before.wrapping_add(2));
    assert!(!session::is_running());
    assert!(!session::fb_takeover_allowed());
    assert!(!session::display_available());
    assert_eq!(wm::window_count(), 1);
    assert_eq!(wm::window_title(prior).as_deref(), Some("borrowed owner"));
    assert_eq!(llm_bridge_glue::starts(), 0);
    let refused = logs.take();
    let reason = "[DESKTOP] compositor refused host screen; serial console only";
    assert_eq!(refused.iter().filter(|line| line.as_str() == reason).count(), 1);
    assert!(!refused.iter().any(|line| line == session::READY_MARKER));

    // The original owner can now release. No session reset between attempts.
    assert_eq!(wm::dispose_owned(), Ok(()));
    assert!(!wm::compositor_installed());
    assert!(!session::display_available());
    assert!(session::boot());
    assert!(session::is_running());
    assert!(wm::compositor_installed());
    assert!(!session::display_available());
    assert_eq!(llm_bridge_glue::starts(), 1);
    let retried = logs.take();
    assert_eq!(
        retried
            .iter()
            .filter(|line| line.as_str() == session::READY_MARKER)
            .count(),
        1
    );
    assert!(!retried.iter().any(|line| line.as_str() == reason));
}

#[test]
fn boot_logs_a_refused_compositor_install_skips_ready_and_retries_clean() {
    let lock = host_lock();
    let cleanup = SessionCleanup;
    session::reset_for_test();
    llm_bridge_glue::reset();
    // The host stand-in maps every `WmError` to one reason. `rollback` is not
    // called: the attempt guard does not exist until init returns `New`.
    let refusal = compositor::refuse_allocations();
    let logs = crate::desktop_host::captured_logs::capture();

    assert!(!session::boot(), "a refused back buffer must not boot");
    drop(refusal);
    assert!(!session::is_running());
    assert!(!wm::compositor_installed(), "a refused install must not leave a compositor");
    assert_eq!(wm::window_count(), 0);
    assert_eq!(llm_bridge_glue::starts(), 0);
    assert!(
        !session::fb_takeover_allowed(),
        "a refused install leaves ownership on the serial console"
    );
    let refused = logs.take();
    let reason = "[DESKTOP] compositor refused host screen; serial console only";
    assert_eq!(refused.iter().filter(|line| line.as_str() == reason).count(), 1);
    assert!(!refused.iter().any(|line| line == session::READY_MARKER));

    assert!(session::boot(), "the session boots once allocation is allowed");
    assert!(session::is_running());
    let retried = logs.take();
    assert_eq!(
        retried
            .iter()
            .filter(|line| line.as_str() == session::READY_MARKER)
            .count(),
        1
    );
    assert!(!retried.iter().any(|line| line.as_str() == reason));

    drop(logs);
    drop(cleanup);
    drop(lock);
}

#[test]
fn assistant_dispose_window_refusal_keeps_state_and_retries() {
    let lock = host_lock();
    let cleanup = SessionCleanup;
    boot_test_session();

    let win = assistant_window::win().expect("assistant window opens on a 1280x800 desktop");
    let rect = wm::window_rect(win).expect("assistant window has a live frame rect");
    let count_before = wm::window_count();
    let starts_before = llm_bridge_glue::starts();
    let stops_before = llm_bridge_glue::stops();
    assert_eq!(starts_before, 1);
    assert_eq!(stops_before, 0);

    // 1. Arm the existing one-shot destroy borrow refusal (`wm.rs:2235,2414`):
    //    `assistant_window::dispose_window` must hit `assistant_window.rs:380`,
    //    return `Err("assistant window survived the rollback")`, preserve
    //    `STATE` and the live compositor window, and leave the transport alone.
    let refusals_before = wm::reentrancy_refusals();
    let refusal = wm::refuse_destroy_borrow_for_test();
    assert_eq!(
        assistant_window::dispose_window(),
        Err("assistant window survived the rollback"),
    );
    drop(refusal);
    assert_eq!(wm::reentrancy_refusals(), refusals_before.wrapping_add(1));
    assert_eq!(
        assistant_window::win(),
        Some(win),
        "refused dispose_window must keep STATE and the live window id",
    );
    assert_eq!(
        wm::window_rect(win),
        Some(rect),
        "refused destroy must leave the window live in the compositor",
    );
    assert_eq!(wm::window_count(), count_before);
    assert_eq!(
        assistant_window::open_deferred(rect),
        Some(win),
        "kept STATE must adopt the surviving window rather than open a duplicate",
    );
    assert!(!assistant_window::created_by_last_open());
    assert_eq!(wm::window_count(), count_before);
    assert_eq!(
        llm_bridge_glue::stops(),
        stops_before,
        "dispose_window must not stop an existing transport",
    );
    assert_eq!(llm_bridge_glue::starts(), starts_before);

    // 2. After disarming the refusal, retrying `dispose_window` destroys the
    //    window, clears `STATE`, and still leaves the transport untouched.
    assert_eq!(assistant_window::dispose_window(), Ok(()));
    assert_eq!(
        assistant_window::win(),
        None,
        "successful dispose_window must clear STATE",
    );
    assert!(
        wm::window_rect(win).is_none(),
        "successful dispose_window must remove the window from the compositor",
    );
    assert_eq!(wm::window_count(), count_before - 1);
    assert_eq!(
        llm_bridge_glue::stops(),
        stops_before,
        "dispose_window must never stop the transport on rollback",
    );
    assert_eq!(llm_bridge_glue::starts(), starts_before);

    // 3. A subsequent dispose with cleared `STATE` is an idempotent no-op.
    assert_eq!(assistant_window::dispose_window(), Ok(()));
    assert_eq!(wm::window_count(), count_before - 1);
    assert_eq!(llm_bridge_glue::stops(), stops_before);

    drop(cleanup);
    drop(lock);
}

#[test]
fn assistant_no_room_on_small_screen_keeps_desktop_running_and_launcher_clean() {
    let lock = host_lock();

    // 1. 1000x800: terminal fits at 16px cells (970px wide), leaving w <= 0 for
    //    assistant_rect(&layout) -> None (session.rs:1085-1088).
    {
        let screen = crate::graphics::set_screen_for_test(1000, 800);
        let cleanup = SessionCleanup;
        session::reset_for_test();
        llm_bridge_glue::reset();
        assert!(session::boot(), "desktop session must boot at 1000x800");
        assert!(session::is_running());
        assert!(session::terminal_window().is_valid());
        assert!(assistant_window::win().is_none());
        assert_eq!(llm_bridge_glue::starts(), 0);
        let base_count = wm::window_count();
        assert_eq!(base_count, 3);
        let focus_before = wm::focused();
        let logs = crate::desktop_host::captured_logs::capture();

        assert_eq!(session::route_key(b'\t'), None);
        assert!(session::menu_window().is_valid());
        assert_eq!(session::route_key(b'2'), None);

        assert!(assistant_window::win().is_none());
        assert!(!session::menu_window().is_valid());
        assert_eq!(wm::window_count(), base_count);
        assert_eq!(wm::focused(), focus_before);
        assert_eq!(llm_bridge_glue::starts(), 0);
        assert!(session::is_running());
        let bar = session::bar_window();
        assert_terminal_refusal_pixels(bar, "Assistant refused: no room on this screen");
        assert_eq!(client_back_buffer_pixels(bar), bar_pixels(bar));
        assert!(
            logs.take()
                .iter()
                .any(|line| line.contains("[DESKTOP] launcher: no room for the assistant")),
            "small-screen assistant request must log no room for the assistant"
        );
        assert_eq!(session::route_key(b'x'), Some(b'x'));
        assert_eq!(session::route_key(b'1'), Some(b'1'));
        assert!(session::terminal_window().is_valid());
        session::service();
        assert!(session::is_running());

        // Launcher still opens and closes cleanly on the next Tab.
        assert_eq!(session::route_key(b'\t'), None);
        assert!(session::menu_window().is_valid());
        assert_eq!(session::route_key(b'\t'), None);
        assert!(!session::menu_window().is_valid());

        drop(logs);
        drop(cleanup);
        drop(screen);
    }

    // 2. 1024x768: assistant_rect returns an 18px-wide strip, which assistant_window::open
    //    refuses as under MIN_COLS x MIN_ROWS without publishing a window or starting transport.
    {
        let screen = crate::graphics::set_screen_for_test(1024, 768);
        let cleanup = SessionCleanup;
        session::reset_for_test();
        llm_bridge_glue::reset();
        assert!(session::boot(), "desktop session must boot at 1024x768");
        assert!(assistant_window::win().is_none());
        assert_eq!(wm::window_count(), 3);
        assert_eq!(llm_bridge_glue::starts(), 0);
        let logs = crate::desktop_host::captured_logs::capture();

        assert_eq!(session::route_key(b'\t'), None);
        assert!(session::menu_window().is_valid());
        assert_eq!(session::route_key(b'2'), None);

        assert!(assistant_window::win().is_none());
        assert!(!session::menu_window().is_valid());
        assert_eq!(wm::window_count(), 3);
        assert_eq!(llm_bridge_glue::starts(), 0);
        assert!(session::is_running());
        let bar = session::bar_window();
        assert_terminal_refusal_pixels(bar, "Assistant refused: could not open; Tab, 2 retries");
        assert_eq!(client_back_buffer_pixels(bar), bar_pixels(bar));
        let narrow_logs = logs.take();
        assert!(
            narrow_logs.iter().any(|line| {
                line.contains("[DESKTOP] assistant skipped:") && line.contains("is under 12x6 cells")
            }),
            "narrow-strip assistant request must log the cell-minimum skip"
        );
        assert!(!narrow_logs.iter().any(|line| line.contains("assistant opened")));
        assert_eq!(session::route_key(b'x'), Some(b'x'));

        drop(logs);
        drop(cleanup);
        drop(screen);
    }

    drop(lock);
}

#[test]
fn terminal_reopen_without_layout_reports_notice_and_recovers() {
    let lock = host_lock();
    let cleanup = SessionCleanup;
    boot_test_session();

    let bar = session::bar_window();
    let baseline = bar_pixels(bar);
    let initial_count = wm::window_count();

    // Close the terminal cleanly, then open the launcher menu.
    assert_eq!(session::route_key(b'\t'), None);
    assert_eq!(session::route_key(b'1'), None);
    assert!(!session::terminal_window().is_valid());
    let closed_count = wm::window_count();
    assert_eq!(closed_count + 1, initial_count);
    let focus_before = wm::focused();

    assert_eq!(session::route_key(b'\t'), None);
    assert!(session::menu_window().is_valid());
    let logs = crate::desktop_host::captured_logs::capture();

    // Shrink the reported screen descriptor below layout::compute's minimum so
    // `current_layout()` returns `None` on the terminal open arm (row 76).
    let small_screen = crate::graphics::set_screen_for_test(320, 240);
    assert_eq!(session::route_key(b'1'), None);
    drop(small_screen);

    assert!(!session::terminal_window().is_valid());
    assert!(!session::menu_window().is_valid());
    assert_eq!(wm::window_count(), closed_count);
    assert_eq!(wm::focused(), focus_before);
    assert!(session::is_running());
    assert_terminal_refusal_pixels(bar, "Terminal refused: screen geometry; Tab, 1 retries");
    assert_eq!(client_back_buffer_pixels(bar), bar_pixels(bar));
    assert!(
        logs.take()
            .iter()
            .any(|line| line.contains("[DESKTOP] launcher: no layout for the terminal")),
        "missing terminal layout must log a diagnostic instead of failing silently"
    );

    // Idle service keeps the refusal notice; keys are not swallowed by launcher.
    let notice = bar_pixels(bar);
    session::service();
    assert_eq!(bar_pixels(bar), notice);
    assert_eq!(session::route_key(b'x'), Some(b'x'));

    // Once the normal 1280x800 screen is back, retrying reopens the terminal
    // and clears the bar notice back to the normal top bar.
    assert_eq!(session::route_key(b'\t'), None);
    assert_eq!(session::route_key(b'1'), None);
    let reopened = session::terminal_window();
    assert!(reopened.is_valid());
    assert_eq!(wm::window_count(), initial_count);
    assert_eq!(wm::focused(), Some(reopened));
    assert_eq!(bar_pixels(bar), baseline);
    assert_eq!(client_back_buffer_pixels(bar), baseline);
    assert!(
        logs.take()
            .iter()
            .any(|line| line.contains("[DESKTOP] launcher: terminal opened")),
        "successful retry after layout refusal must log terminal opened"
    );

    drop(logs);
    drop(cleanup);
    drop(lock);
}

#[test]
fn terminal_create_refusal_logs_paints_bar_notice_and_clears_on_retry() {
    let lock = host_lock();
    let cleanup = SessionCleanup;
    boot_test_session();

    let bar = session::bar_window();
    let baseline = bar_pixels(bar);
    let initial_count = wm::window_count();

    assert_eq!(session::route_key(b'\t'), None);
    assert_eq!(session::route_key(b'1'), None);
    assert!(!session::terminal_window().is_valid());
    let closed_count = wm::window_count();
    let focus_before = wm::focused();

    assert_eq!(session::route_key(b'\t'), None);
    assert!(session::menu_window().is_valid());
    let logs = crate::desktop_host::captured_logs::capture();

    // Refuse surface allocation so wm::create_window returns Err(OutOfMemory) (row 77).
    let refusal = compositor::refuse_allocations();
    assert_eq!(session::route_key(b'1'), None);
    drop(refusal);

    assert!(!session::terminal_window().is_valid());
    assert!(!session::menu_window().is_valid());
    assert_eq!(wm::window_count(), closed_count);
    assert_eq!(wm::focused(), focus_before);
    assert!(session::is_running());
    assert_terminal_refusal_pixels(bar, "Terminal refused: out of memory; Tab, 1 retries");
    assert_eq!(client_back_buffer_pixels(bar), bar_pixels(bar));
    assert!(
        logs.take()
            .iter()
            .any(|line| line.contains("[DESKTOP] launcher: the window manager refused the terminal")),
        "terminal create refusal must log its diagnostic"
    );

    // Retry succeeds cleanly and clears the OOM refusal notice from the bar.
    assert_eq!(session::route_key(b'\t'), None);
    assert_eq!(session::route_key(b'1'), None);
    let reopened = session::terminal_window();
    assert!(reopened.is_valid());
    assert_eq!(wm::window_count(), initial_count);
    assert_eq!(wm::focused(), Some(reopened));
    assert_eq!(bar_pixels(bar), baseline);
    assert_eq!(client_back_buffer_pixels(bar), baseline);
    assert!(
        logs.take()
            .iter()
            .any(|line| line.contains("[DESKTOP] launcher: terminal opened")),
        "successful retry after OOM refusal must log terminal opened"
    );

    drop(logs);
    drop(cleanup);
    drop(lock);
}

#[test]
fn assistant_close_refusal_keeps_window_and_transport_and_retries() {
    let lock = host_lock();
    let cleanup = SessionCleanup;
    boot_test_session();

    let aid = assistant_window::win().expect("assistant window opens at 1280x800");
    assert_eq!(llm_bridge_glue::starts(), 1);
    assert_eq!(llm_bridge_glue::stops(), 0);
    let initial_count = wm::window_count();

    assert_eq!(session::route_key(b'\t'), None);
    assert!(session::menu_window().is_valid());
    let logs = crate::desktop_host::captured_logs::capture();

    // Hold the compositor borrow so assistant_window::close() sees
    // wm::destroy_window(aid) == false (row 78).
    assert!(wm::with_back_buffer(|_, _| {
        assert_eq!(session::route_key(b'2'), None);
    })
    .is_some());

    assert_eq!(
        assistant_window::win(),
        Some(aid),
        "refused assistant close must keep the assistant window id"
    );
    assert!(
        wm::window_rect(aid).is_some(),
        "refused assistant close must leave the window alive in the compositor"
    );
    assert_eq!(
        llm_bridge_glue::stops(),
        0,
        "refused assistant close must not tear down the transport"
    );
    assert!(session::is_running());
    let refusal_logs = logs.take();
    assert!(
        refusal_logs.iter().any(|line| {
            line.contains("[DESKTOP] launcher: assistant close refused; the window stays")
        }),
        "refused assistant close must log that the window stays"
    );
    assert!(
        !refusal_logs
            .iter()
            .any(|line| line.contains("[DESKTOP] launcher: assistant closed")),
        "refused assistant close must not claim the assistant closed"
    );

    // Service cleans up the dismissed menu window without touching the assistant.
    session::service();
    assert!(!session::menu_window().is_valid());
    assert_eq!(assistant_window::win(), Some(aid));
    assert_eq!(wm::window_count(), initial_count);
    assert_eq!(llm_bridge_glue::stops(), 0);

    // Unborrowed retry closes the assistant cleanly and stops its transport.
    assert_eq!(session::route_key(b'\t'), None);
    assert_eq!(session::route_key(b'2'), None);
    assert!(assistant_window::win().is_none());
    assert!(wm::window_rect(aid).is_none());
    assert_eq!(wm::window_count() + 1, initial_count);
    assert_eq!(llm_bridge_glue::stops(), 1);
    assert!(
        logs.take()
            .iter()
            .any(|line| line.contains("[DESKTOP] launcher: assistant closed")),
        "successful retry must log assistant closed"
    );

    drop(logs);
    drop(cleanup);
    drop(lock);
}

#[test]
fn launcher_uninstalled_entries_log_and_keep_menu_open() {
    let lock = host_lock();
    let cleanup = SessionCleanup;
    boot_test_session();

    let bar = session::bar_window();
    let baseline = bar_pixels(bar);
    let term = session::terminal_window();
    let assistant = assistant_window::win();
    let base_count = wm::window_count();
    let focus_before = wm::focused();

    assert_eq!(session::route_key(b'\t'), None);
    let menu = session::menu_window();
    assert!(menu.is_valid());
    let logs = crate::desktop_host::captured_logs::capture();

    // Selecting '3' (Files) and '4' (Monitor) hits Action::Missing (row 81):
    // both keys are consumed, the menu stays open, windows/bar stay unchanged,
    // and each entry logs its not-installed diagnostic.
    assert_eq!(session::route_key(b'3'), None);
    assert_eq!(session::menu_window(), menu, "missing entry must keep menu open");
    assert!(wm::window_rect(menu).is_some());
    assert_eq!(wm::window_count(), base_count + 1);
    assert_eq!(session::terminal_window(), term);
    assert_eq!(assistant_window::win(), assistant);
    assert_eq!(wm::focused(), focus_before);
    assert_eq!(bar_pixels(bar), baseline);
    assert!(
        logs.take()
            .iter()
            .any(|line| line.contains("[DESKTOP] launcher: Files is not installed yet")),
        "selecting Files must log not installed yet"
    );

    assert_eq!(session::route_key(b'4'), None);
    assert_eq!(session::menu_window(), menu, "Monitor must also keep menu open");
    assert!(wm::window_rect(menu).is_some());
    assert_eq!(wm::window_count(), base_count + 1);
    assert_eq!(bar_pixels(bar), baseline);
    assert!(
        logs.take()
            .iter()
            .any(|line| line.contains("[DESKTOP] launcher: Monitor is not installed yet")),
        "selecting Monitor must log not installed yet"
    );

    // Menu still owns ordinary keys until Tab closes it, after which keys pass.
    assert_eq!(session::route_key(b'x'), None);
    assert_eq!(session::route_key(b'\t'), None);
    assert!(!session::menu_window().is_valid());
    assert_eq!(wm::window_count(), base_count);
    assert_eq!(session::route_key(b'x'), Some(b'x'));

    drop(logs);
    drop(cleanup);
    drop(lock);
}

#[test]
fn press_owner_survives_focus_changes_but_text_does_not_cross() {
    let mut c = comp(320, 200);
    let a = c.create_window("a", Rect::new(0, 0, 130, 90)).unwrap();
    let b = c.create_window("b", Rect::new(130, 0, 130, 90)).unwrap();
    assert!(c.focus(a));
    let down = key(Key::A, Action::Press, false);
    let up = key(Key::A, Action::Release, false);
    assert_eq!(c.handle_key(&down), Some(a));
    assert_eq!(c.handle_key(&key(Key::Tab, Action::Press, true)), Some(b));
    assert_eq!(c.handle_key(&key(Key::A, Action::Repeat, false)), None);
    assert_eq!(c.handle_key(&key(Key::Tab, Action::Release, false)), None);
    assert_eq!(c.handle_key(&up), Some(a));
    assert_eq!(c.focused(), Some(b));
    assert_eq!(c.poll_key(a), Some(down));
    assert_eq!(c.poll_key(a), Some(up));
    assert_eq!((c.pending_keys(a), c.pending_keys(b)), (0, 0));
}

#[test]
fn absent_or_destroyed_owner_cannot_donate_a_break_to_the_next_window() {
    let mut c = comp(320, 200);
    let down = key(Key::X, Action::Press, false);
    let up = key(Key::X, Action::Release, false);
    assert_eq!(c.handle_key(&down), None);
    let a = c.create_window("old", Rect::new(0, 0, 120, 90)).unwrap();
    assert_eq!(c.handle_key(&up), None);
    assert_eq!(c.handle_key(&down), Some(a));
    assert!(c.destroy_window(a));
    let b = c.create_window("new", Rect::new(0, 0, 120, 90)).unwrap();
    assert_ne!(a, b);
    assert_eq!(c.handle_key(&up), None);
    assert_eq!(c.poll_key(b), None);
    assert_eq!(c.handle_key(&down), Some(b));
    assert_eq!(c.handle_key(&up), Some(b));
    assert_eq!(c.poll_key_byte(b), Some(b'x'));
    assert_eq!(c.poll_key_byte(b), None);
}

#[test]
fn decoder_combines_modifiers_and_both_enters_without_duplicate_shell_delivery() {
    use aios_ps2kbd::{Decoder, InputConsumer, InputEvent, InputQueue, shell_byte};
    let mut d = Decoder::new();
    let mut q = InputQueue::new();
    // Left Shift, A, release A, release Shift, Enter, keypad Enter, B.
    for b in [0x2a,0x1e,0x9e,0xaa,0x1c,0x9c,0xe0,0x1c,0xe0,0x9c,0x30,0xb0] {
        if let Some(ev) = d.push(b) {
            q.push(InputEvent::Key(ev));
        }
    }
    let mut c = comp(320, 200);
    let w = c.create_window("focus", Rect::new(0, 0, 140, 90)).unwrap();
    for sequence in 1..=4 {
        let tagged = q.pop_for(InputConsumer::Desktop).unwrap();
        assert_eq!(tagged.sequence, sequence);
        let InputEvent::Key(ev) = tagged.event else { panic!("expected key"); };
        assert_eq!(ev.mods.shift, sequence < 4);
        assert_eq!(c.handle_key(&ev), Some(w));
    }
    assert_eq!(c.poll_key_byte(w), Some(b'A'));
    assert_eq!(c.poll_key_byte(w), None);
    assert!(c.destroy_window(w));
    assert!(c.focused().is_none());
    let mut bytes = Vec::new();
    for sequence in 5..=10 {
        let tagged = q.pop_for(InputConsumer::Shell).unwrap();
        assert_eq!(tagged.sequence, sequence);
        let InputEvent::Key(ev) = tagged.event else { panic!("expected key"); };
        if let Some(byte) = shell_byte(ev) { bytes.push(byte); }
    }
    assert_eq!(&bytes[..], b"\n\nb");
    assert!(q.pop_for(InputConsumer::Desktop).is_none());
    let a = q.audit();
    assert_eq!((a.issued, a.desktop, a.shell, a.lost, a.direct), (10, 4, 6, 0, 0));
}

#[test]
fn controller_reset_suppresses_typematic_and_preserves_focus() {
    let mut c = comp(320, 200);
    c.create_window("a", Rect::new(0, 0, 120, 90)).unwrap();
    let b = c.create_window("b", Rect::new(50, 50, 120, 90)).unwrap();
    assert_eq!(c.handle_key(&key(Key::A, Action::Press, false)), Some(b));
    assert_eq!(c.poll_key_byte(b), Some(b'a'));
    c.cancel_input();
    assert_eq!(c.handle_key(&key(Key::A, Action::Repeat, false)), None);
    assert_eq!(c.handle_key(&key(Key::Tab, Action::Repeat, true)), None);
    assert_eq!(c.handle_key(&key(Key::A, Action::Release, false)), None);
    assert_eq!(c.focused(), Some(b));
    assert_eq!(c.poll_key(b), None);
    assert_eq!(c.handle_key(&key(Key::A, Action::Press, false)), Some(b));
    assert_eq!(c.poll_key_byte(b), Some(b'a'));
}

#[test]
fn drag_occlusion_reversal_and_release_beyond_both_screen_edges() {
    let mut c = comp(320, 200);
    let rect = Rect::new(50, 50, 140, 90);
    let behind = c.create_window("behind", rect).unwrap();
    let front = c.create_window("front", rect).unwrap();
    c.set_pointer(75, 57);
    let st = c.handle_pointer(0, 0, BUTTON_LEFT);
    assert_eq!((st.drag, st.hover), (Some(front), Some(front)));
    for _ in 0..128 {
        assert_eq!(c.handle_pointer(-27, 11, BUTTON_LEFT).drag, Some(front));
        assert_eq!(c.handle_pointer(27, -11, BUTTON_LEFT).drag, Some(front));
    }
    assert_eq!(c.window_rect(front), Some(rect));
    c.handle_pointer(i32::MAX, i32::MIN, BUTTON_LEFT);
    let after = c.window_rect(front);
    assert_ne!(after, Some(rect));
    let final_up = c.handle_pointer(i32::MIN, i32::MAX, 0);
    assert_eq!((final_up.x, final_up.y, final_up.drag), (0, 199, None));
    c.handle_pointer(18, -20, 0);
    assert_eq!(c.window_rect(front), after);
    assert_eq!(c.window_rect(behind), Some(rect));
    assert_eq!(c.focused(), Some(front));
}

#[test]
fn panel_occludes_drag_and_disconnected_contact_cannot_regrab() {
    use aios_ps2kbd::ButtonLatch;
    let mut c = comp(320, 200);
    let rect = Rect::new(30, 30, 140, 90);
    let frame = c.create_window("frame", rect).unwrap();
    let panel = c.create_window_with("panel", rect, WindowKind::Panel).unwrap();
    c.set_pointer(65, 37);
    let hit = c.handle_pointer(0, 0, BUTTON_LEFT);
    assert_eq!((hit.hover, hit.drag, c.focused()), (Some(panel), None, Some(frame)));
    c.handle_pointer(0, 0, 0);
    assert!(c.destroy_window(panel));
    let drag = c.handle_pointer(0, 0, BUTTON_LEFT);
    assert_eq!(drag.drag, Some(frame));
    let mut latch = ButtonLatch::new();
    latch.cancel(drag.buttons);
    c.cancel_input();
    assert_eq!((c.pointer_state().drag, c.pointer_state().buttons), (None, 0));
    assert_eq!(c.handle_pointer(8, 0, latch.filter(BUTTON_LEFT)).drag, None);
    assert_eq!(c.window_rect(frame), Some(rect));
    c.handle_pointer(0, 0, latch.filter(0));
    assert_eq!(c.handle_pointer(0, 0, latch.filter(BUTTON_LEFT)).drag, Some(frame));
    assert!(c.destroy_window(frame));
    let newer = c.create_window("new", rect).unwrap();
    assert_eq!(c.handle_pointer(8, 0, BUTTON_LEFT).drag, None);
    assert_eq!(c.window_rect(newer), Some(rect));
}

#[test]
fn invalid_partial_and_overflow_packets_do_not_move_a_window() {
    use aios_ps2kbd::MouseDecoder;
    let mut m = MouseDecoder::new();
    let mut c = comp(320, 200);
    let rect = Rect::new(40, 40, 140, 90);
    let w = c.create_window("frame", rect).unwrap();
    c.set_pointer(70, 47);
    for b in [0, 1, 0x49, 0xff, 43, 0x09, 6] {
        assert!(m.push(b).is_none());
    }
    m.resync();
    assert_eq!(m.overflow_dropped(), 1);
    assert!(m.resync_dropped() >= 2);
    assert_eq!(c.window_rect(w), Some(rect));
    for b in [0x09, 0, 0, 0x19, 246, 0, 0x08, 0, 0] {
        if let Some(packet) = m.push(b) {
            c.handle_pointer(packet.dx, packet.dy, packet.buttons);
        }
    }
    assert_eq!(m.packets(), 3);
    assert_eq!(c.window_rect(w), Some(Rect::new(30, 40, 140, 90)));
    assert_eq!(c.pointer_state().drag, None);
}

#[test]
fn driver_handoff_has_one_owner_and_an_exclusive_fallback() {
    let driver = include_str!("../../kernel/src/input/i8042.rs");
    let input = include_str!("../../kernel/src/input/mod.rs");
    assert_eq!(driver.matches("d.queue.pop_for(").count(), 2);
    assert_eq!(driver.matches("InputConsumer::Desktop").count(), 1);
    assert_eq!(driver.matches("InputConsumer::Shell").count(), 1);
    assert!(!driver.contains("d.queue.pop()"));
    assert!(driver.contains("before.state_lost != after.state_lost"));
    assert!(driver.contains("d.button_latch.filter(packet.buttons)"));
    let route = input.split_once("pub fn poll_shell_byte()").unwrap().1;
    let (focused, rest) = route.split_once("return byte;").unwrap();
    assert!(focused.contains("wm::focused().is_some()"));
    assert_eq!(focused.matches("i8042::drain_input_events(").count(), 1);
    assert!(!focused.contains("or_else(i8042::poll_shell_byte)"));
    assert!(rest.contains("or_else(i8042::poll_shell_byte)"));
    assert!(focused.find("wm::is_focus_chord").unwrap() < focused.find("session::route_key").unwrap());
}

#[test]
fn dawn_landscape_multi_resolution_clip_consistency_and_channel_orders() {
    let look = look::Look::DEFAULT;
    assert_eq!(look.wm_wallpaper(), Wallpaper::DawnLandscape);

    // 1. Multi-resolution full vs damaged-clip bit-for-bit consistency.
    for (w, h) in [
        (64usize, 48usize),
        (233, 147),
        (320, 200),
        (640, 480),
        (800, 600),
        (1024, 768),
        (1280, 800),
    ] {
        for fmt in [PixelFormat::GOP_BGR, PixelFormat::GOP_RGB, PixelFormat::Bgra8888] {
            let scr = ScreenInfo::new(w, h, fmt);
            let mut full_c = Compositor::new(scr).expect("full compositor");
            full_c.set_wallpaper(look.wm_wallpaper());
            let full_rep = full_c.compose();
            assert!(full_rep.full && full_rep.pixels == w * h);
            let expected = full_c.back_buffer().to_vec();

            // Exact top sky zenith and bottom foreground endpoints.
            assert_eq!(
                expected[0],
                look.wallpaper_top.to_pixel(fmt),
                "top row zenith at {w}x{h} {fmt:?}"
            );
            assert_eq!(
                expected[(h - 1) * w + (w - 1)],
                look.wallpaper_bottom.to_pixel(fmt),
                "bottom row foreground at {w}x{h} {fmt:?}"
            );

            // Second compositor exercises real partial clips over DawnLandscape
            // (1x1, thin strips, corners, sun, lake, pines, and cat offsets).
            let mut part_c = Compositor::new(scr).expect("partial compositor");
            let sentinel = Rgb::rgb(255, 0, 255).to_pixel(fmt);
            part_c.set_wallpaper(look.wm_wallpaper());
            part_c.compose();
            assert_eq!(part_c.back_buffer(), expected.as_slice());

            let probes = [
                Rect::new(0, 0, 1, 1),
                Rect::new(w as i32 - 1, h as i32 - 1, 1, 1),
                Rect::new((w * 875 / 1000) as i32, (h * 435 / 1000) as i32, 1, 1),
                Rect::new((w * 588 / 1000) as i32, (h * 880 / 1000) as i32, 1, 1),
                Rect::new((w * 560 / 1000) as i32, (h * 830 / 1000) as i32, 17, 19),
                Rect::new((w * 840 / 1000) as i32, (h * 410 / 1000) as i32, 23, 13),
                Rect::new(0, (h * 720 / 1000) as i32, w as u32, 1),
                Rect::new((w * 150 / 1000) as i32, 0, 1, h as u32),
            ];
            for raw in probes {
                let Some(clip) = raw.clip_to_screen(&scr) else {
                    continue;
                };
                // Cover `clip` with an opaque panel, then remove it so compose
                // repaints ONLY `clip` of DawnLandscape into the back buffer.
                let patch = part_c
                    .create_window_with("patch", clip, WindowKind::Panel)
                    .expect("patch panel");
                part_c.with_window_surface(patch, |s| {
                    s.fill_rect(0, 0, s.width(), s.height(), sentinel);
                });
                let cov = part_c.compose();
                assert!(!cov.full);
                assert_eq!(
                    part_c.back_buffer_pixel(clip.x as usize, clip.y as usize),
                    Some(sentinel)
                );
                assert!(part_c.destroy_window(patch));
                let rep = part_c.compose();
                assert!(!rep.full, "destroying patch must trigger partial compose only");
                assert_eq!(rep.rect_count, 1);
                assert_eq!(
                    part_c.back_buffer(),
                    expected.as_slice(),
                    "partial clip {clip:?} diverged from full compose at {w}x{h} {fmt:?}"
                );
            }
        }
    }

    // 2. Dragging a framed window across DawnLandscape restores exact background pixels.
    let mut drag_c = comp(800, 600);
    drag_c.set_wallpaper(Wallpaper::DawnLandscape);
    drag_c.compose();
    let clean_bg = drag_c.back_buffer().to_vec();
    let win = drag_c
        .create_window("Drag", Rect::new(420, 440, 160, 100))
        .expect("drag window");
    drag_c.compose();
    drag_c.set_pointer(450, 450);
    assert_eq!(drag_c.handle_pointer(0, 0, BUTTON_LEFT).drag, Some(win));
    drag_c.handle_pointer(120, -140, BUTTON_LEFT);
    drag_c.handle_pointer(0, 0, 0);
    let drag_rep = drag_c.compose();
    assert!(!drag_rep.full);
    assert!(drag_c.destroy_window(win));
    let clear_rep = drag_c.compose();
    assert!(!clear_rep.full);
    assert_eq!(drag_c.back_buffer(), clean_bg.as_slice());

    // 3. RGB vs BGR vs BGRA channel-order invariance across all major scene regions.
    let (w, h) = (800usize, 600usize);
    let render_fmt = |fmt: PixelFormat| -> Vec<u32> {
        let mut c = Compositor::new(ScreenInfo::new(w, h, fmt)).expect("screen");
        c.set_wallpaper(Wallpaper::DawnLandscape);
        c.compose();
        c.back_buffer().to_vec()
    };
    let bgr = render_fmt(PixelFormat::GOP_BGR);
    let rgb = render_fmt(PixelFormat::GOP_RGB);
    let bgra = render_fmt(PixelFormat::Bgra8888);
    let sample_pts = [
        (10, 0),    // zenith sky
        (700, 261), // sun core
        (700, 310), // sun halo
        (264, 300), // alpine ridge
        (400, 460), // mirror lake
        (700, 445), // sun reflection on lake
        (118, 468), // left pine cluster
        (470, 526), // perched cat silhouette
        (799, 599), // foreground silhouette
    ];
    for (x, y) in sample_pts {
        let (r1, g1, b1, a1) = PixelFormat::GOP_BGR.unpack(bgr[y * w + x]);
        let (r2, g2, b2, a2) = PixelFormat::GOP_RGB.unpack(rgb[y * w + x]);
        let (r3, g3, b3, a3) = PixelFormat::Bgra8888.unpack(bgra[y * w + x]);
        assert_eq!((r1, g1, b1), (r2, g2, b2), "BGR vs RGB mismatch at ({x},{y})");
        assert_eq!((r1, g1, b1), (r3, g3, b3), "BGR vs BGRA mismatch at ({x},{y})");
        assert_eq!(a1, PixelFormat::GOP_BGR.reserved_byte());
        assert_eq!(a2, PixelFormat::GOP_RGB.reserved_byte());
        assert_eq!(a3, PixelFormat::Bgra8888.reserved_byte());
    }
    // Verify the actual packed words differ when R != B (sun core has R=255, B=238).
    assert_ne!(bgr[261 * w + 700], rgb[261 * w + 700]);
}

#[test]
fn window_chrome_focus_details_clip_cleanly_and_distinguish_active_from_inactive() {
    let look = look::Look::DEFAULT;
    let mut c = comp(480, 240);
    c.set_theme(look.wm_theme());
    c.set_wallpaper(look.wm_wallpaper());

    let left = c.create_window("Terminal", Rect::new(12, 20, 210, 120)).unwrap();
    let right = c.create_window("System info", Rect::new(240, 20, 220, 120)).unwrap();
    assert!(c.focus(left));
    c.compose();

    // Right-side focus capsule on focused `left` vs quiet resting pip on unfocused `right`.
    let lbar = title_bar_rect(Rect::new(12, 20, 210, 120));
    let rbar = title_bar_rect(Rect::new(240, 20, 220, 120));
    let lmid_y = (lbar.y + lbar.h as i32 / 2) as usize;
    let rmid_y = (rbar.y + rbar.h as i32 / 2) as usize;
    assert_eq!(
        c.back_buffer_pixel((lbar.right() - 14) as usize, lmid_y),
        Some(look.border_focused.to_pixel(FMT)),
        "focused title bar should draw terracotta focus capsule"
    );
    assert_ne!(
        c.back_buffer_pixel((rbar.right() - 9) as usize, rmid_y),
        Some(look.title_bg.to_pixel(FMT)),
        "unfocused title bar should draw quiet resting slate pip"
    );
    assert_ne!(
        c.back_buffer_pixel((rbar.right() - 9) as usize, rmid_y),
        Some(look.border_focused.to_pixel(FMT)),
        "unfocused title bar must not use focused terracotta accent"
    );
    // Bottom hairline rule under focused title bar starts past left inset.
    assert_eq!(
        c.back_buffer_pixel((lbar.x + 8) as usize, (lbar.bottom() - 1) as usize),
        Some(look.border_focused.to_pixel(FMT))
    );
    assert_eq!(
        c.back_buffer_pixel(lbar.x as usize, (lbar.bottom() - 1) as usize),
        Some(look.title_bg_focused.to_pixel(FMT))
    );

    // Partial damage cutting through the focus capsule matches full compose bit-for-bit.
    let full = c.back_buffer().to_vec();
    let clip = Rect::new(lbar.right() - 15, lbar.y, 10, lbar.h);
    c.damage_rect(clip);
    let rep = c.compose();
    assert!(!rep.full && rep.rect_count == 1);
    assert_eq!(c.back_buffer(), full.as_slice());

    // Moving focus to `right` swaps active/inactive chrome cleanly.
    assert!(c.focus(right));
    c.compose();
    assert_eq!(
        c.back_buffer_pixel((rbar.right() - 14) as usize, rmid_y),
        Some(look.border_focused.to_pixel(FMT))
    );
    assert_ne!(
        c.back_buffer_pixel((lbar.x + 8) as usize, (lbar.bottom() - 1) as usize),
        Some(look.border_focused.to_pixel(FMT))
    );
    assert_ne!(
        c.back_buffer_pixel((lbar.x + 8) as usize, (lbar.bottom() - 1) as usize),
        Some(look.title_bg.to_pixel(FMT))
    );
}

#[test]
fn session_boot_wires_dawn_landscape_meow_bar_and_dock_launcher() {
    let lock = host_lock();
    let cleanup = SessionCleanup;
    boot_test_session();

    let look = look::Look::DEFAULT;
    // Reference full DawnLandscape rendered by production Compositor.
    let mut wp_ref = Compositor::new(screen(1280, 800)).expect("ref screen");
    wp_ref.set_wallpaper(look.wm_wallpaper());
    wp_ref.compose();

    // Unoccluded lower wallpaper band in real session (below info y=552, left of
    // assistant x=994) must match DawnLandscape bit-for-bit, including the cat perch.
    for y in [570usize, 620, 680, 705, 750, 799] {
        for x in [20usize, 150, 600, 753, 761, 900] {
            assert_eq!(
                wm::back_buffer_pixel(x, y),
                wp_ref.back_buffer_pixel(x, y),
                "real session exposed wallpaper mismatch at ({x},{y})"
            );
        }
    }

    // Opening the launcher via Tab renders the dock border and active terracotta rail.
    assert_eq!(session::route_key(b'\t'), None);
    let menu = session::menu_window();
    assert!(menu.is_valid());
    let menu_px = wm::with_window_surface(menu, |s| s.words().to_vec()).expect("menu surface");
    let menu_rect = wm::window_client_rect(menu).expect("menu rect");
    let mw = menu_rect.w as usize;
    assert_eq!(menu_px[0], look::art::DOCK_BORDER.to_pixel(FMT));
    assert_eq!(
        menu_px[(launcher::PAD * 2 + 4) * mw + 6],
        look.bar_accent.to_pixel(FMT),
        "open Terminal row in real session menu should show terracotta active rail"
    );

    // Toggle assistant closed ('2') and verify the dawn sun shines through at (1120, 348).
    assert_eq!(session::route_key(b'2'), None);
    assert!(assistant_window::win().is_none());
    assert_eq!(
        wm::back_buffer_pixel(1120, 348),
        wp_ref.back_buffer_pixel(1120, 348),
        "closing assistant must reveal the dawn sun in the live session back buffer"
    );
    let sun_px = wm::back_buffer_pixel(1120, 348).expect("sun pixel");
    let (r, g, b, _) = FMT.unpack(sun_px);
    assert!(r >= 250 && g >= 240 && b >= 220, "expected luminous sun core, got ({r},{g},{b})");

    drop(cleanup);
    drop(lock);
}
