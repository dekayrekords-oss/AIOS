//! The real console presenter, included at compile time against host surfaces.
#[path = "../../kernel/src/input/fallback_notice.rs"]
mod fallback_notice;
use fallback_notice::Notice;
use aios_ps2kbd::{Damage, LineEdit};
use aios_text_render::{draw_cell, PixelFormat as CrateFormat, Surface, TextTerminal};
use crate::graphics_tests::viewport::{GridMargins, PresentationStats, Viewport};
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;

const COLS: usize = 80;
const ROWS: usize = 24;
thread_local! {
    static AVAILABLE: Cell<bool> = const { Cell::new(true) };
    static QUERIES: Cell<usize> = const { Cell::new(0) };
    static BLOCK_AT: Cell<Option<usize>> = const { Cell::new(None) };
    static TICKS: Cell<u64> = const { Cell::new(0) };
    static MODEL: RefCell<Option<Model>> = const { RefCell::new(None) };
}
fn now_tsc() -> u64 { TICKS.with(|ticks| { let next = ticks.get() + 1; ticks.set(next); next }) }

mod console_session {
    pub fn display_available() -> bool {
        super::QUERIES.with(|queries| {
            let next = queries.get() + 1;
            queries.set(next);
            if super::BLOCK_AT.with(|at| at.get() == Some(next)) {
                super::AVAILABLE.with(|available| available.set(false));
            }
        });
        super::AVAILABLE.with(|available| available.get())
    }
}
#[derive(Clone, Copy)]
enum Transfer { Refused, Short, Rows(usize), Full }
struct Model {
    desc: crate::graphics_tests::framebuffer::FramebufferDescriptor,
    screen: Vec<u8>,
    attempts: usize,
    outcomes: VecDeque<Transfer>,
}
mod console_graphics {
    pub use crate::graphics_tests::{surface, framebuffer::PixelFormat};
    pub use surface::Color;
    pub fn descriptor() -> Option<crate::graphics_tests::framebuffer::FramebufferDescriptor> {
        super::MODEL.with(|model| model.borrow().as_ref().map(|model| model.desc))
    }
    pub fn fallback_reason() -> Option<&'static str> { None }
    pub fn with_surface<R>(f: impl FnOnce(&mut surface::FramebufferSurface<'_>) -> R) -> Option<R> {
        super::MODEL.with(|model| {
            let mut borrowed = model.borrow_mut();
            let model = borrowed.as_mut().unwrap();
            model.attempts += 1;
            let outcome = model.outcomes.pop_front().unwrap_or(super::Transfer::Full);
            if matches!(outcome, super::Transfer::Refused) { return None; }
            let mut desc = model.desc;
            if matches!(outcome, super::Transfer::Short) {
                // Real clipping yields a short transfer; do not forge the result.
                desc.height /= 2;
            }
            if let super::Transfer::Rows(rows) = outcome {
                assert!(rows <= desc.height);
                desc.height = rows;
            }
            let mut hardware = unsafe { surface::FramebufferSurface::new(&desc, model.screen.as_mut_ptr()) };
            Some(f(&mut hardware))
        })
    }
}

include!(concat!(env!("OUT_DIR"), "/fallback_present.rs"));

fn console() -> Cons { console_at(800, 600) }
fn console_at(width: usize, height: usize) -> Cons {
    use crate::graphics_tests::framebuffer::{FramebufferDescriptor, PixelFormat};
    let desc = FramebufferDescriptor::new(width, height, width, PixelFormat::Bgr, 0x8000_0000, width * height * 4);
    MODEL.with(|model| *model.borrow_mut() = Some(Model {
        desc, screen: vec![0x33; desc.size_bytes], attempts: 0, outcomes: VecDeque::new(),
    }));
    AVAILABLE.with(|available| available.set(true));
    QUERIES.with(|queries| queries.set(0));
    BLOCK_AT.with(|at| at.set(None));
    TICKS.with(|ticks| ticks.set(0));
    let vp = Viewport::compute(width, height, width, COLS, ROWS, GridMargins { x: 0, y: 0 }, 2).unwrap();
    let mut term = TextTerminal::new();
    term.set_colors(11, 0);
    term.write_str("AIOS kbd console - i8042 set 1 poll\n");
    Cons {
        term, edit: LineEdit::new(), off: Some(vec![0; vp.required_buffer_words().unwrap()]), vp: Some(vp),
        stats: PresentationStats { full_redraws: 0, partial_blits: 0, pixels_transferred: 0, bytes_transferred: 0 },
        timing_enabled: true,
        latest_timing: PresentationTimings {
            tsc_start: 0, tsc_rasterized: 0, tsc_locked: 0, tsc_copied: 0, tsc_done: 0, pixels: 0, is_full: false,
        },
        on: true, bordered: false,
    }
}
fn text(c: &Cons) -> String {
    (0..ROWS).flat_map(|y| (0..COLS).map(move |x| c.term.cell(x, y).unwrap().ch)).collect()
}
fn attempts() -> usize { MODEL.with(|model| model.borrow().as_ref().unwrap().attempts) }
fn screen() -> Vec<u8> { MODEL.with(|model| model.borrow().as_ref().unwrap().screen.clone()) }

pub(super) fn handoff_waits_for_complete_presentation() {
    let mut c = console();
    let mut notice = Notice::new();
    let full = Damage::full(COLS, ROWS);
    let expected = c.vp.unwrap().pix_w * c.vp.unwrap().pix_h;
    let pointer = c.off.as_ref().unwrap().as_ptr();
    let capacity = c.off.as_ref().unwrap().capacity();
    let before = screen();
    MODEL.with(|model| model.borrow_mut().as_mut().unwrap().outcomes.extend([
        Transfer::Refused, Transfer::Short, Transfer::Full, Transfer::Full,
    ]));
    present_with_notice(&mut c, full, &mut notice);
    assert_eq!(attempts(), 1);
    assert_eq!(screen(), before);
    assert!(notice.pending(), "refused surface must not acknowledge the summary");
    let summary = "[DESKTOP] no desktop session this boot; serial console only";
    let prepared = text(&c);
    assert_eq!(prepared.matches(summary).count(), 1);
    present_with_notice(&mut c, Damage::none(), &mut notice);
    assert_eq!(attempts(), 2);
    assert!(notice.pending());
    assert!(c.latest_timing.pixels > 0 && c.latest_timing.pixels < expected);
    assert_eq!(text(&c), prepared, "retry does not append the summary twice");

    // Lose ownership only once the framebuffer lock is acquired: no hardware writes.
    let before = screen();
    BLOCK_AT.with(|at| at.set(Some(QUERIES.with(|queries| queries.get()) + 3)));
    present_with_notice(&mut c, Damage::none(), &mut notice);
    assert_eq!(attempts(), 3);
    assert_eq!(screen(), before);
    assert!(notice.pending());
    BLOCK_AT.with(|at| at.set(None));
    AVAILABLE.with(|available| available.set(true));
    present_with_notice(&mut c, Damage::none(), &mut notice);
    assert_eq!(attempts(), 4);
    assert!(!notice.pending(), "only a complete transfer acknowledges");
    assert_eq!(c.latest_timing.pixels, expected);
    assert!(c.latest_timing.is_full);
    assert!(c.latest_timing.tsc_start < c.latest_timing.tsc_rasterized);
    assert!(c.latest_timing.tsc_rasterized < c.latest_timing.tsc_locked);
    assert!(c.latest_timing.tsc_locked < c.latest_timing.tsc_copied);
    assert!(c.latest_timing.tsc_copied < c.latest_timing.tsc_done);
    assert_eq!(text(&c), prepared);
    assert_eq!(c.off.as_ref().unwrap().as_ptr(), pointer);
    assert_eq!(c.off.as_ref().unwrap().capacity(), capacity);
    assert_ne!(screen(), before);
    // The backing grid also survives the next normal redraw after acknowledgement.
    present_with_notice(&mut c, full, &mut notice);
    assert_eq!(text(&c), prepared);
    assert_eq!(text(&c).matches(summary).count(), 1);
    assert!(!notice.pending());
    // Fixed storage also bounds a supplied reason; no terminal overrun or growth.
    let mut bounded = console();
    let mut long_notice = Notice::new();
    long_notice.prepare(&mut bounded.term, &mut bounded.edit, Some(&"X".repeat(512)));
    assert_eq!(text(&bounded).matches('X').count(), 149);
    assert_eq!(text(&bounded).matches("[DESKTOP]").count(), 1);
    assert!(long_notice.pending());
}

pub(super) fn early_context_keeps_latch_and_backing_untouched() {
    let mut c = console();
    let mut notice = Notice::new();
    let before = screen();
    let initial = text(&c);
    c.on = false; // The boot battery never invokes the private console's begin().
    present_with_notice(&mut c, Damage::full(COLS, ROWS), &mut notice);
    assert_eq!(attempts(), 0);
    assert_eq!(text(&c), initial);
    assert_eq!(screen(), before);
    assert!(!notice.pending());
    // An installed/running compositor also rejects before preparing any text.
    c.on = true;
    AVAILABLE.with(|available| available.set(false));
    present_with_notice(&mut c, Damage::full(COLS, ROWS), &mut notice);
    assert_eq!(attempts(), 0);
    assert_eq!(text(&c), initial);
    assert_eq!(screen(), before);
    assert!(!notice.pending());
    // These rejected contexts did not consume the one-shot latch.
    AVAILABLE.with(|available| available.set(true));
    MODEL.with(|model| model.borrow_mut().as_mut().unwrap().outcomes.push_back(Transfer::Refused));
    present_with_notice(&mut c, Damage::full(COLS, ROWS), &mut notice);
    assert_eq!(attempts(), 1);
    assert!(notice.pending());
    assert_eq!(text(&c).matches("[DESKTOP]").count(), 1);
}

const UNTOUCHED: u32 = 0x3333_3333;
const CYAN: u32 = 0x0000_FFFF; // GOP BGR: blue and green bytes set.

/// True when every pixel in columns `xs` of rows `ys` holds `value`.
fn all_pixels(xs: std::ops::Range<usize>, ys: std::ops::Range<usize>, value: u32) -> bool {
    assert!(!xs.is_empty() && !ys.is_empty(), "the check must cover real pixels");
    MODEL.with(|model| {
        let borrowed = model.borrow();
        let model = borrowed.as_ref().unwrap();
        ys.into_iter().all(|y| xs.clone().all(|x| {
            let at = (y * model.desc.stride + x) * 4;
            u32::from_le_bytes(model.screen[at..at + 4].try_into().unwrap()) == value
        }))
    })
}
/// True when the text area on screen matches the console's backing buffer.
fn text_area_matches(c: &Cons) -> bool {
    let vp = c.vp.unwrap();
    let off = c.off.as_ref().unwrap();
    (0..vp.pix_h).all(|y| (0..vp.pix_w).all(|x| {
        let (sx, sy) = (vp.offset_x + x, vp.offset_y + y);
        all_pixels(sx..sx + 1, sy..sy + 1, off[y * vp.pix_w + x])
    }))
}
fn next(outcome: Transfer) {
    MODEL.with(|model| model.borrow_mut().as_mut().unwrap().outcomes.push_back(outcome));
}

pub(super) fn border_stays_pending_until_a_complete_frame() {
    let full = Damage::full(COLS, ROWS);

    // Boxed layout, first transfer cut inside the text.
    let mut c = console();
    let mut notice = Notice::new();
    let vp = c.vp.unwrap();
    let grid = vp.pix_w * vp.pix_h;
    let (left, right) = (vp.offset_x - 4, vp.offset_x + vp.pix_w + 4);
    let (top, bottom) = (vp.offset_y - 4, vp.offset_y + vp.pix_h);
    assert!(top < 300 && 300 < bottom, "half height cuts the text area");
    next(Transfer::Short);
    present_with_notice(&mut c, full, &mut notice);
    assert!(c.latest_timing.pixels > 0 && c.latest_timing.pixels < grid);
    assert!(all_pixels(left..right, top..top + 4, CYAN));
    assert!(all_pixels(left..right, bottom..bottom + 4, UNTOUCHED), "short pass cannot reach the bottom border");
    assert!(!c.bordered, "a short pass still owes the border");
    assert!(notice.pending());

    next(Transfer::Full);
    present_with_notice(&mut c, Damage::none(), &mut notice);
    assert!(all_pixels(left..right, bottom..bottom + 4, CYAN), "the retry draws the bottom border");
    assert!(all_pixels(left..left + 4, top..bottom + 4, CYAN));
    assert!(all_pixels(right - 4..right, top..bottom + 4, CYAN));
    assert!(all_pixels(left..right, bottom + 4..bottom + 5, UNTOUCHED));
    assert!(text_area_matches(&c), "the border never covers the text");
    assert!(c.bordered);
    assert!(!notice.pending());

    // Once complete, ordinary damage is a partial transfer again.
    present_with_notice(&mut c, Damage::cell(0, 0), &mut notice);
    assert!(!c.latest_timing.is_full);
    assert_eq!(c.latest_timing.pixels, vp.cell_w * vp.cell_h);
    assert!(all_pixels(left..right, bottom..bottom + 4, CYAN));

    // Boxed layout, all text lands but the last border row does not.
    let mut c = console();
    let mut notice = Notice::new();
    next(Transfer::Rows(bottom + 3));
    present_with_notice(&mut c, full, &mut notice);
    assert_eq!(c.latest_timing.pixels, grid);
    assert!(all_pixels(left..right, bottom + 3..bottom + 4, UNTOUCHED));
    assert!(!c.bordered && notice.pending(), "complete text alone is not a complete frame");
    next(Transfer::Full);
    present_with_notice(&mut c, Damage::none(), &mut notice);
    assert!(all_pixels(left..right, bottom..bottom + 4, CYAN));
    assert!(text_area_matches(&c));
    assert!(c.bordered && !notice.pending());

    // Text spans the screen width: accent lines above and below instead of a box.
    let mut c = console_at(640, 480);
    let mut notice = Notice::new();
    let vp = c.vp.unwrap();
    assert_eq!((vp.offset_x, vp.pix_w), (0, 640));
    let bottom = vp.offset_y + vp.pix_h;
    next(Transfer::Rows(bottom + 1));
    present_with_notice(&mut c, full, &mut notice);
    assert_eq!(c.latest_timing.pixels, vp.pix_w * vp.pix_h);
    assert!(all_pixels(0..640, bottom + 1..bottom + 2, UNTOUCHED));
    assert!(!c.bordered && notice.pending());
    next(Transfer::Full);
    present_with_notice(&mut c, Damage::none(), &mut notice);
    assert!(all_pixels(0..640, vp.offset_y - 2..vp.offset_y, CYAN));
    assert!(all_pixels(0..640, bottom..bottom + 2, CYAN));
    assert!(all_pixels(0..640, bottom + 2..bottom + 3, UNTOUCHED));
    assert!(text_area_matches(&c));
    assert!(c.bordered && !notice.pending());

    // No room for any border: a complete text pass is a complete frame.
    let mut c = console_at(640, 194);
    let mut notice = Notice::new();
    assert!(c.vp.unwrap().offset_y < 2);
    next(Transfer::Full);
    present_with_notice(&mut c, full, &mut notice);
    assert!(text_area_matches(&c));
    assert!(c.bordered && !notice.pending());
}
