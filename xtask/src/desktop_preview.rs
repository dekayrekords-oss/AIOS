//! Host preview and host tests for the desktop's look and session content
//! (DESKTOP-3 / DESKTOP-6).
//!
//! The kernel modules below are pure — no device, no `crate::` item beyond
//! their siblings, no allocator — so they compile into this host crate through
//! `#[path]`, the pattern `graphics_tests.rs` already uses for the framebuffer
//! surface. The tests therefore cover the same pixels the kernel draws, and
//! [`render_desktop`] composes a whole frame without QEMU: `cargo xtask
//! desktop-preview --out frame.png` is the desktop, as a picture, before a
//! guest has booted.
//!
//! The preview is not an approximation. It builds an owned
//! [`wm::Compositor`] — the same window manager the kernel runs — lays the
//! windows out with [`layout::compute`], paints the same content modules into
//! the same client surfaces, and reads the compositor's back buffer. The only
//! thing the session adds is the blit to the device and the shell's bytes.

#![allow(dead_code)]

#[path = "../../kernel/src/desktop/look.rs"]
pub mod look;

#[path = "../../kernel/src/desktop/launcher.rs"]
pub mod launcher;

#[path = "../../kernel/src/desktop/layout.rs"]
pub mod layout;

#[path = "../../kernel/src/desktop/termwin.rs"]
pub mod termwin;

#[path = "../../kernel/src/desktop/topbar.rs"]
pub mod topbar;

#[path = "../../kernel/src/desktop/sysinfo.rs"]
pub mod sysinfo;

#[path = "../../kernel/src/desktop/wm.rs"]
pub mod wm;

use aios_text_render::PixelFormat;
use layout::TermGrid;
use look::Look;
use topbar::BarData;
use wm::{Compositor, Rect, ScreenInfo, WindowKind};

/// Width of the preview screen, in pixels: what OVMF's GOP reports on this
/// machine (`[GRAPHICS] GOP acquired: 1280x800`, measured 2026-12-10).
pub const SCREEN_W: usize = 1280;
/// Height of the preview screen, in pixels.
pub const SCREEN_H: usize = 800;

/// Where the preview puts the pointer, `(x, y)`.
pub const CURSOR_AT: (i32, i32) = (300, 330);

/// The numbers the preview shows when the caller supplies none.
pub const SAMPLE_DATA: BarData = BarData {
    clock: Some((9, 41, 7)),
    uptime_secs: 3723,
    cpu_online: 4,
    cpu_total: 4,
    mem_used_kb: 512 * 1024,
    mem_total_kb: 2048 * 1024,
};

/// A terminal with the kind of content a session shows: a banner, one command
/// and its output, a prompt and a half-typed line.
pub fn sample_terminal() -> TermGrid {
    let mut win = TermGrid::new();
    win.reset();
    win.prompt();
    for byte in b"help" {
        win.insert(*byte);
    }
    win.newline();
    win.write_output_run(b"  help     this text\n  ls       list files\n", false);
    win.prompt();
    for byte in b"ls" {
        win.insert(*byte);
    }
    win
}

/// Compose one desktop frame in `format` and return its pixels, row-major,
/// `SCREEN_W * SCREEN_H` words.
pub fn render_desktop(format: PixelFormat, data: &BarData) -> Vec<u32> {
    let look = Look::DEFAULT;
    let mut comp = Compositor::new(ScreenInfo::new(SCREEN_W, SCREEN_H, format)).expect("screen");
    comp.set_theme(look.wm_theme());
    comp.set_wallpaper(look.wm_wallpaper());

    let layout = layout::compute(SCREEN_W, SCREEN_H).expect("the preview screen fits");
    let rect = |r: (i32, i32, u32, u32)| Rect::new(r.0, r.1, r.2, r.3);
    let bar = comp
        .create_window_with(layout::BAR_TITLE, rect(layout.bar), WindowKind::Panel)
        .expect("bar");
    let term = comp
        .create_window(layout::TERM_TITLE, rect(layout.terminal))
        .expect("terminal");
    let info = comp
        .create_window(layout::INFO_TITLE, rect(layout.info))
        .expect("info");

    let win = sample_terminal();
    comp.with_window_surface(bar, |s| topbar::paint(s, data, &look));
    comp.with_window_surface(term, |s| {
        win.render(s, &look);
    });
    comp.with_window_surface(info, |s| sysinfo::paint(s, data, &look));

    comp.focus(term);
    // The compositor starts hidden. Match the session's pointer setup before
    // placing the preview arrow over the black terminal.
    comp.set_cursor_visible(true);
    comp.set_pointer(CURSOR_AT.0, CURSOR_AT.1);
    comp.damage_all();
    comp.compose();
    comp.back_buffer().to_vec()
}

/// The preview frame as 8-bit RGB bytes, ready for [`crate::png::encode_rgb`].
pub fn render_desktop_rgb(format: PixelFormat, data: &BarData) -> Vec<u8> {
    render_desktop(format, data)
        .iter()
        .flat_map(|&px| {
            let (r, g, b, _) = format.unpack(px);
            [r, g, b]
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::look::Rgb;
    use super::*;
    use aios_ps2kbd::Damage;

    const FMT: PixelFormat = PixelFormat::GOP_BGR;

    /// The console's own 80x24 grid, for the terminal-window tests.
    type TestWin = termwin::TermWin<{ termwin::DEFAULT_COLS }, { termwin::DEFAULT_ROWS }>;

    fn surface_buf(w: usize, h: usize) -> Vec<u32> {
        vec![0u32; w * h]
    }

    fn px(c: Rgb) -> u32 {
        c.to_pixel(FMT)
    }

    // ----------------------------------------------------------------- look

    #[test]
    fn rgb_packs_for_the_surface_format_and_not_a_fixed_one() {
        let red = Rgb::rgb(255, 0, 0);
        assert_eq!(red.to_pixel(PixelFormat::GOP_BGR), 0x00FF_0000);
        assert_eq!(red.to_pixel(PixelFormat::GOP_RGB), 0x0000_00FF);
        assert_eq!(red.to_pixel(PixelFormat::Bgra8888), 0xFFFF_0000);
        for format in [
            PixelFormat::GOP_BGR,
            PixelFormat::GOP_RGB,
            PixelFormat::Bgra8888,
        ] {
            assert_eq!(
                format.unpack(red.to_pixel(format)),
                (255, 0, 0, format.reserved_byte())
            );
        }
    }

    #[test]
    fn the_look_hands_the_window_manager_its_theme_and_wallpaper() {
        let look = Look::DEFAULT;
        let theme = look.wm_theme();
        assert_eq!(theme.title_bg, look.title_bg.to_wm());
        assert_eq!(theme.title_bg_focused, look.title_bg_focused.to_wm());
        assert_eq!(theme.title_fg, look.title_fg.to_wm());
        assert_eq!(theme.border, look.border.to_wm());
        assert_eq!(theme.border_focused, look.border_focused.to_wm());
        assert_eq!(theme.client_bg, look.client_bg.to_wm());
        assert_eq!(theme.cursor_outline, look.cursor_outline.to_wm());
        assert_eq!(theme.cursor_fill, look.cursor_fill.to_wm());
        assert_eq!(look.wm_wallpaper(), wm::Wallpaper::DawnLandscape);
        let custom = Look {
            wallpaper_top: Rgb::rgb(12, 34, 56),
            wallpaper_bottom: Rgb::rgb(78, 90, 12),
            ..look
        };
        assert_eq!(
            custom.wm_wallpaper(),
            wm::Wallpaper::VerticalGradient {
                top: custom.wallpaper_top.to_wm(),
                bottom: custom.wallpaper_bottom.to_wm(),
            }
        );
        // The conversion keeps the channels: a red stays red.
        assert_eq!(Rgb::rgb(255, 0, 0).to_wm(), wm::Rgb::rgb(255, 0, 0));
    }

    #[test]
    fn text_width_counts_characters_and_scale() {
        assert_eq!(look::text_width("", 1), 0);
        assert_eq!(look::text_width("AB", 1), 16);
        assert_eq!(look::text_width("AB", 2), 32);
        // Two bytes, one character: the fallback glyph still takes one cell.
        assert_eq!(look::text_width("é", 1), 8);
    }

    #[test]
    fn draw_text_puts_the_font_pixels_where_the_font_says() {
        // The crate documents 'A': an apex at glyph column 2 of row 0, and a
        // crossbar across the whole glyph on row 4. The art is five columns
        // wide in an eight-pixel cell, so column 5 and beyond stay paper.
        let ink = Rgb::rgb(255, 255, 255);
        let mut buf = surface_buf(16, 8);
        let mut s = aios_text_render::Surface::new(&mut buf, 16, 8, 16, FMT).unwrap();
        look::draw_text(&mut s, 0, 0, "A", ink, 1);
        assert_eq!(s.pixel(2, 0), Some(px(ink)));
        assert_ne!(s.pixel(0, 0), Some(px(ink)));
        assert_eq!(s.pixel(0, 4), Some(px(ink)));
        assert_eq!(s.pixel(4, 4), Some(px(ink)));
        assert_ne!(s.pixel(5, 4), Some(px(ink)));
        // The second character starts one cell to the right.
        look::draw_text(&mut s, 8, 0, "A", ink, 1);
        assert_eq!(s.pixel(10, 0), Some(px(ink)));
    }

    #[test]
    fn draw_text_at_scale_two_doubles_every_font_pixel() {
        let ink = Rgb::rgb(1, 2, 3);
        let mut buf = surface_buf(32, 16);
        let mut s = aios_text_render::Surface::new(&mut buf, 32, 16, 32, FMT).unwrap();
        look::draw_text(&mut s, 0, 0, "A", ink, 2);
        // Apex column 2, row 0 at scale 2 is the 2x2 block at (4..6, 0..2).
        for (x, y) in [(4, 0), (5, 0), (4, 1), (5, 1)] {
            assert_eq!(s.pixel(x, y), Some(px(ink)), "({x},{y})");
        }
        assert_ne!(s.pixel(3, 0), Some(px(ink)));
    }

    #[test]
    fn draw_text_clips_at_the_surface_and_never_touches_padding() {
        let ink = Rgb::rgb(9, 9, 9);
        let mut buf = vec![0u32; 8 * 8 + 4];
        for word in buf[64..].iter_mut() {
            *word = 0xDEAD_BEEF;
        }
        {
            let mut s = aios_text_render::Surface::new(&mut buf, 8, 8, 8, FMT).unwrap();
            // Starts two pixels from the right edge: most of the glyph is off.
            look::draw_text(&mut s, 6, 0, "AAAA", ink, 1);
            look::draw_text(&mut s, 0, 6, "A", ink, 1);
            look::draw_text(&mut s, 100, 100, "A", ink, 1);
            look::draw_text(&mut s, 0, 0, "A", ink, 0);
        }
        assert!(buf[64..].iter().all(|&w| w == 0xDEAD_BEEF));
    }

    #[test]
    fn text_buf_formats_numbers_and_truncates_instead_of_overrunning() {
        let mut zero = look::TextBuf::<24>::new();
        zero.push_dec(0);
        assert_eq!(zero.as_str(), "0");

        let mut widest = look::TextBuf::<24>::new();
        widest.push_dec(u64::MAX);
        assert_eq!(widest.as_str(), "18446744073709551615");

        let mut clock = look::TextBuf::<24>::new();
        clock.push_hms(1, 2, 3);
        assert_eq!(clock.as_str(), "01:02:03");

        // Hours saturate, minutes and seconds wrap: no `00:75:00`.
        let mut broken = look::TextBuf::<24>::new();
        broken.push_hms(250, 75, 61);
        assert_eq!(broken.as_str(), "99:15:01");

        let mut saturated = look::TextBuf::<24>::new();
        saturated.push_2d(200);
        assert_eq!(saturated.as_str(), "99");

        let mut small = look::TextBuf::<4>::new();
        small.push_str("abcdef");
        assert_eq!(small.as_str(), "abcd");
        assert_eq!(small.as_str().len(), 4);
    }

    // --------------------------------------------------------------- layout

    #[test]
    fn layout_gives_the_terminal_16px_cells_on_the_preview_screen() {
        let l = layout::compute(SCREEN_W, SCREEN_H).expect("fits");
        assert_eq!(l.cell, termwin::CELL_LARGE);
        assert_eq!(l.bar, (0, 0, SCREEN_W as u32, look::BAR_H as u32));
        let (tx, ty, tw, th) = l.terminal;
        assert_eq!(
            (tx, ty),
            (look::GAP as i32, (look::BAR_H + look::GAP) as i32)
        );
        let (cw, ch) = TermGrid::client_px(termwin::CELL_LARGE);
        assert_eq!((tw, th), ((cw + 2) as u32, (ch + 22) as u32));
        let (ix, iy, iw, ih) = l.info;
        assert_eq!((ix, iy), (tx, ty + th as i32 + look::GAP as i32));
        assert_eq!(iw, tw);
        assert!(iy + ih as i32 + look::GAP as i32 <= SCREEN_H as i32);
        // Both clients take 2x content: that is what they were sized for.
        assert_eq!(TermGrid::cell_px(cw, ch), Some(termwin::CELL_LARGE));
        assert_eq!(sysinfo::scale_for(iw as usize - 2, ih as usize - 22), 2);
        // The smaller screen the look was first tuned on gets the same
        // arrangement, just with less wallpaper around it.
        let small = layout::compute(1024, 768).expect("fits");
        assert_eq!(small.cell, termwin::CELL_LARGE);
        assert_eq!(small.terminal, l.terminal);
        assert_eq!(small.info, l.info);
    }

    #[test]
    fn layout_drops_to_8px_cells_on_a_narrow_screen_and_refuses_a_tiny_one() {
        let l = layout::compute(800, 600).expect("fits");
        assert_eq!(l.cell, termwin::CELL_SMALL);
        assert!(l.terminal.2 as usize + 2 * look::GAP <= 800);
        assert!(l.info.1 + l.info.3 as i32 + look::GAP as i32 <= 600);
        // The 16-pixel grid does not fit 800 pixels, and 8 pixels is the floor.
        assert_eq!(
            layout::compute(700, 600).map(|l| l.cell),
            Some(termwin::CELL_SMALL)
        );
        assert_eq!(layout::compute(320, 240), None);
        assert_eq!(layout::compute(0, 0), None);
    }

    // -------------------------------------------------------------- termwin

    fn grid_text(win: &TestWin) -> String {
        win.cells()
            .iter()
            .flat_map(|row| row.iter())
            .map(|c| c.ch)
            .collect()
    }

    #[test]
    fn prompt_insert_and_backspace_move_the_cursor_and_the_cells() {
        let mut win = TestWin::new();
        win.reset();
        assert!(grid_text(&win).contains("AIOS desktop terminal"));
        win.prompt();
        assert_eq!(win.cursor(), (6, 1));
        win.insert(b'h');
        win.insert(b'i');
        assert_eq!(win.cursor(), (8, 1));
        assert_eq!(win.cells()[1][6].ch, 'h');
        assert_eq!(win.cells()[1][7].ch, 'i');
        win.backspace();
        assert_eq!(win.cursor(), (7, 1));
        assert_eq!(win.cells()[1][7].ch, ' ');
        // A control byte is the shell's business, not the grid's.
        assert!(win.insert(0x1B).is_empty());
    }

    #[test]
    fn newline_ends_the_line_and_a_new_prompt_starts_below_it() {
        let mut win = TestWin::new();
        win.reset();
        win.prompt();
        win.insert(b'x');
        win.newline();
        win.prompt();
        assert_eq!(win.cursor(), (6, 2));
        assert_eq!(win.cells()[1][6].ch, 'x');
    }

    #[test]
    fn truncated_output_says_so_on_the_grid() {
        let mut win = TestWin::new();
        win.reset();
        win.write_output_run(b"ok\n", true);
        assert!(grid_text(&win).contains("output truncated"));
    }

    #[test]
    fn cell_px_picks_16_then_8_then_refuses() {
        let (w16, h16) = TestWin::client_px(termwin::CELL_LARGE);
        assert_eq!(TestWin::cell_px(w16, h16), Some(16));
        let (w8, h8) = TestWin::client_px(termwin::CELL_SMALL);
        assert_eq!((w8, h8), (648, 200));
        assert_eq!(TestWin::cell_px(w8, h8), Some(8));
        // One pixel short of an 8-pixel grid is refused, not drawn at 7.
        assert_eq!(TestWin::cell_px(w8 - 1, h8), None);
        assert_eq!(TestWin::cell_px(w8, h8 - 1), None);
        assert_eq!(TestWin::cell_px(0, 0), None);
    }

    #[test]
    fn render_draws_the_grid_inside_the_padding_and_the_cursor_under_its_cell() {
        let look = Look::DEFAULT;
        let (w, h) = TestWin::client_px(termwin::CELL_SMALL);
        let mut win = TestWin::new();
        win.reset();
        win.prompt();
        win.insert(b'h');
        let mut buf = surface_buf(w, h);
        let mut s = aios_text_render::Surface::new(&mut buf, w, h, w, FMT).unwrap();
        assert_eq!(
            win.render(&mut s, &look),
            termwin::DEFAULT_COLS * termwin::DEFAULT_ROWS
        );

        let bg = px(look.term_bg);
        // Padding: the outer 4 pixels on every side are background.
        for x in 0..w {
            assert_eq!(s.pixel(x, 0), Some(bg));
            assert_eq!(s.pixel(x, h - 1), Some(bg));
        }
        for y in 0..h {
            assert_eq!(s.pixel(0, y), Some(bg));
            assert_eq!(s.pixel(w - 1, y), Some(bg));
        }
        // Something is drawn in the first grid row.
        let inked = (termwin::PAD..termwin::PAD + 8)
            .filter(|&y| (0..w).any(|x| s.pixel(x, y) != Some(bg)))
            .count();
        assert!(inked > 0, "the first row has no ink");
        // The cursor underline sits under the cell after "aios> h".
        let (cx, cy) = win.cursor();
        assert_eq!((cx, cy), (7, 1));
        let ux = termwin::PAD + cx * 8;
        let uy = termwin::PAD + cy * 8 + 6;
        assert_eq!(s.pixel(ux + 3, uy), Some(px(look.prompt_fg)));
    }

    #[test]
    fn a_client_too_small_for_a_grid_renders_background_only() {
        let look = Look::DEFAULT;
        let mut win = TestWin::new();
        win.prompt();
        let mut buf = surface_buf(100, 50);
        let mut s = aios_text_render::Surface::new(&mut buf, 100, 50, 100, FMT).unwrap();
        assert_eq!(win.render(&mut s, &look), 0);
        assert!(buf.iter().all(|&p| p == px(look.term_bg)));
    }

    #[test]
    fn an_edit_reaches_the_back_buffer_through_the_window_manager() {
        // The path an edit takes in the session: update the grid, repaint what
        // its damage covers into the window's client surface, mark that
        // rectangle damaged, compose. Without the repaint the compositor blits
        // the stale client buffer and the prompt never appears — which is
        // exactly what the first guest run showed.
        let look = Look::DEFAULT;
        let mut comp = Compositor::new(ScreenInfo::new(SCREEN_W, SCREEN_H, FMT)).expect("screen");
        comp.set_theme(look.wm_theme());
        let layout = layout::compute(SCREEN_W, SCREEN_H).expect("fits");
        let (tx, ty, tw, th) = layout.terminal;
        let frame = Rect::new(tx, ty, tw, th);
        let term = comp
            .create_window(layout::TERM_TITLE, frame)
            .expect("terminal");
        let client = wm::client_rect(frame);

        let mut win = TermGrid::new();
        win.reset();
        comp.with_window_surface(term, |s| {
            win.render(s, &look);
        });
        comp.damage_all();
        comp.compose();

        let bg = px(look.term_bg);
        let row_ink = |buf: &[u32], row: usize| -> usize {
            let y0 = client.y as usize + termwin::PAD + row * layout.cell;
            let mut ink = 0;
            for y in y0..y0 + layout.cell {
                for x in client.x as usize..(client.x + client.w as i32) as usize {
                    if buf[y * SCREEN_W + x] != bg {
                        ink += 1;
                    }
                }
            }
            ink
        };
        // Row 1 holds the cursor underline and nothing else yet.
        let before = row_ink(comp.back_buffer(), 1);

        // The session remembers where the cursor was; after `reset` it sits at
        // the start of row 1.
        let last_cursor = win.cursor();
        assert_eq!(last_cursor, (0, 1));
        let dmg = win.prompt();
        let mut rect = None;
        comp.with_window_surface(term, |s| {
            rect = win.repaint_damage(s, &look, dmg, last_cursor);
        });
        let (x, y, w, h) = rect.expect("a rectangle to damage");
        comp.damage_window_rect(term, Rect::new(x as i32, y as i32, w as u32, h as u32));
        let report = comp.compose();

        assert!(
            row_ink(comp.back_buffer(), 1) > before,
            "the prompt never reached the back buffer"
        );
        // Only the damaged band was recomposited: one row, not the window.
        assert_eq!(report.rects().len(), 1);
        assert!(report.rects()[0].h <= layout.cell + 2 * termwin::PAD);
        assert!(!report.full);
    }

    #[test]
    fn repaint_damage_refuses_empty_damage_and_a_client_with_no_grid() {
        let look = Look::DEFAULT;
        let mut win = TestWin::new();
        win.prompt();
        let (w, h) = TestWin::client_px(termwin::CELL_SMALL);
        let mut buf = surface_buf(w, h);
        let mut s = aios_text_render::Surface::new(&mut buf, w, h, w, FMT).unwrap();
        assert!(win
            .repaint_damage(&mut s, &look, Damage::none(), (0, 0))
            .is_none());

        let mut small = surface_buf(10, 10);
        let mut tiny = aios_text_render::Surface::new(&mut small, 10, 10, 10, FMT).unwrap();
        let dmg = win.insert(b'h');
        assert!(
            win.repaint_damage(&mut tiny, &look, dmg, (0, 0)).is_none(),
            "no grid, no rectangle"
        );
    }

    // --------------------------------------------------------------- topbar

    #[test]
    fn bar_text_helpers_print_dashes_for_what_cannot_be_measured() {
        let data = SAMPLE_DATA;
        assert_eq!(topbar::clock_text(&data).as_str(), "09:41:07");
        assert_eq!(topbar::cpu_text(&data).as_str(), "CPU 4/4");
        assert_eq!(topbar::mem_text(&data).as_str(), "MEM 512/2048 MiB");

        let none = BarData::UNAVAILABLE;
        assert_eq!(topbar::clock_text(&none).as_str(), "--:--:--");
        assert_eq!(topbar::cpu_text(&none).as_str(), "CPU --");
        assert_eq!(topbar::mem_text(&none).as_str(), "MEM --");
        assert!(!none.is_available());
        assert_eq!(none.mem_used_percent(), None);
    }

    #[test]
    fn mem_used_percent_clamps_and_divides_exactly() {
        let mut data = SAMPLE_DATA;
        data.mem_used_kb = data.mem_total_kb / 2;
        assert_eq!(data.mem_used_percent(), Some(50));
        data.mem_used_kb = data.mem_total_kb * 3;
        assert_eq!(data.mem_used_percent(), Some(100));
        data.mem_total_kb = 0;
        assert_eq!(data.mem_used_percent(), None);
        assert_eq!(SAMPLE_DATA.uptime_hms(), (1, 2, 3));
    }

    #[test]
    fn bar_shows_the_name_at_the_left_and_the_clock_at_the_right_edge() {
        let look = Look::DEFAULT;
        let (w, h) = (SCREEN_W, look::BAR_H);
        let mut buf = surface_buf(w, h);
        {
            let mut s = aios_text_render::Surface::new(&mut buf, w, h, w, FMT).unwrap();
            topbar::paint(&mut s, &SAMPLE_DATA, &look);
        }
        let at = |x: usize, y: usize| buf[y * w + x];

        let bg = px(look.bar_bg);
        // The left padding is background; the accent square follows it.
        assert!((0..topbar::PAD_X).all(|x| (0..h).all(|y| at(x, y) == bg)));
        assert_eq!(at(topbar::PAD_X, h / 2), px(look.bar_accent));
        // The session name is drawn in the primary colour.
        let scale = topbar::scale_for(w, h);
        assert_eq!(scale, 2, "a 1024-wide bar takes 2x text");
        let name_x = topbar::PAD_X + topbar::MARK * scale + topbar::MARK_GAP * scale;
        let name_ink =
            (name_x..name_x + 4 * 8 * scale).any(|x| (0..h).any(|y| at(x, y) == px(look.bar_fg)));
        assert!(name_ink, "no session name on the bar");
        // The clock's last digit ends exactly at the right padding.
        let last = w - topbar::PAD_X;
        let clock_ink =
            (last - 8 * scale..last).any(|x| (0..h).any(|y| at(x, y) == px(look.bar_fg)));
        assert!(clock_ink, "the clock does not reach the right edge");
    }

    #[test]
    fn a_narrow_bar_drops_items_rather_than_overdrawing_the_name() {
        let look = Look::DEFAULT;
        let (w, h) = (200, look::BAR_H);
        assert_eq!(topbar::scale_for(w, h), 1);
        let mut buf = surface_buf(w, h);
        {
            let mut s = aios_text_render::Surface::new(&mut buf, w, h, w, FMT).unwrap();
            topbar::paint(&mut s, &SAMPLE_DATA, &look);
        }
        // CPU and memory are the only dim-coloured items, and neither fits.
        assert!(
            !buf.iter().any(|&p| p == px(look.bar_dim)),
            "a dropped item was drawn"
        );
    }

    #[test]
    fn bar_at_800x600_draws_every_item_including_mem() {
        let look = Look::DEFAULT;
        let h = look::BAR_H;
        let bg = px(look.bar_bg);
        let fg = px(look.bar_fg);
        let dim = px(look.bar_dim);

        let paint_bar = |w: usize, data: &BarData| {
            let mut buf = surface_buf(w, h);
            {
                let mut s = aios_text_render::Surface::new(&mut buf, w, h, w, FMT).unwrap();
                topbar::paint(&mut s, data, &look);
            }
            buf
        };
        let span_has = |buf: &[u32], w: usize, x0: usize, x1: usize, color: u32| {
            (x0..x1).any(|x| (0..h).any(|y| buf[y * w + x] == color))
        };

        // Threshold boundaries: 800 drops to 1x so MEM fits; 1024+ keeps 2x; tiny stays 1x.
        assert_eq!(topbar::WIDE_W, 964);
        assert_eq!(topbar::scale_for(200, h), 1);
        assert_eq!(topbar::scale_for(800, h), 1);
        assert_eq!(topbar::scale_for(topbar::WIDE_W - 1, h), 1);
        assert_eq!(topbar::scale_for(topbar::WIDE_W, h), 2);
        assert_eq!(topbar::scale_for(1024, h), 2);
        assert_eq!(topbar::scale_for(1280, h), 2);

        let large = BarData {
            clock: Some((23, 59, 59)),
            uptime_secs: 86_399,
            cpu_online: 16,
            cpu_total: 16,
            mem_used_kb: 1024 * 1024,
            mem_total_kb: 16_384 * 1024,
        };

        for (w, expected_scale, data) in [
            (800, 1, SAMPLE_DATA),
            (800, 1, large),
            (topbar::WIDE_W, 2, large),
            (1024, 2, SAMPLE_DATA),
            (1024, 2, large),
        ] {
            let scale = topbar::scale_for(w, h);
            assert_eq!(scale, expected_scale, "bar scale at w={w}");

            let buf = paint_bar(w, &data);
            let mut other_mem = data;
            other_mem.mem_used_kb += 256 * 1024;
            let buf_other = paint_bar(w, &other_mem);
            assert_ne!(
                buf, buf_other,
                "changing MEM readout must change painted pixels at w={w}"
            );

            let gap = topbar::ITEM_GAP * scale;
            let name_x = topbar::PAD_X + topbar::MARK * scale + topbar::MARK_GAP * scale;
            let name_end = name_x + look::text_width(topbar::SESSION_NAME, scale);
            let hint_x = name_end + gap;
            let left_end = hint_x + look::text_width(topbar::HINT, scale);
            let clock_w = look::text_width(topbar::clock_text(&data).as_str(), scale);
            let cpu_w = look::text_width(topbar::cpu_text(&data).as_str(), scale);
            let mem_w = look::text_width(topbar::mem_text(&data).as_str(), scale);
            let clock_x = w - topbar::PAD_X - clock_w;
            let cpu_x = clock_x - gap - cpu_w;
            let mem_x = cpu_x - gap - mem_w;

            assert!(
                mem_x >= left_end + gap,
                "MEM at w={w} must not collide with HINT ({mem_x} < {})",
                left_end + gap
            );
            assert!(span_has(&buf, w, name_x, name_end, fg), "missing name at w={w}");
            assert!(span_has(&buf, w, hint_x, left_end, dim), "missing HINT at w={w}");
            assert!(span_has(&buf, w, mem_x, mem_x + mem_w, dim), "missing MEM at w={w}");
            assert!(span_has(&buf, w, cpu_x, cpu_x + cpu_w, dim), "missing CPU at w={w}");
            assert!(span_has(&buf, w, clock_x, clock_x + clock_w, fg), "missing clock at w={w}");
            assert!(
                (left_end..mem_x).all(|x| (0..h).all(|y| buf[y * w + x] == bg)),
                "gap between HINT and MEM must remain background at w={w}"
            );
        }
    }

    // -------------------------------------------------------------- sysinfo

    #[test]
    fn sysinfo_text_helpers_agree_with_the_data() {
        let data = SAMPLE_DATA;
        assert_eq!(sysinfo::uptime_text(&data).as_str(), "01:02:03");
        assert_eq!(sysinfo::cpus_text(&data).as_str(), "4/4 online");
        assert_eq!(sysinfo::memory_text(&data).as_str(), "512/2048 MiB");

        let none = BarData::UNAVAILABLE;
        assert_eq!(sysinfo::uptime_text(&none).as_str(), "--:--:--");
        assert_eq!(sysinfo::cpus_text(&none).as_str(), "--");
        assert_eq!(sysinfo::memory_text(&none).as_str(), "--");
    }

    #[test]
    fn sysinfo_gauge_is_a_quarter_full_for_a_quarter_used() {
        let look = Look::DEFAULT;
        let (w, h) = (336, 200);
        let mut buf = surface_buf(w, h);
        let mut s = aios_text_render::Surface::new(&mut buf, w, h, w, FMT).unwrap();
        sysinfo::paint(&mut s, &SAMPLE_DATA, &look);

        let scale = sysinfo::scale_for(w, h);
        assert_eq!(scale, 2, "336 pixels clears the 2x threshold of 326");
        let gauge_y = sysinfo::gauge_y(scale);
        let gauge_w = w - 2 * sysinfo::PAD;
        let fill = gauge_w * 25 / 100;
        let mid = gauge_y + sysinfo::GAUGE_H / 2;
        assert_eq!(
            s.pixel(sysinfo::PAD + fill - 1, mid),
            Some(px(look.gauge_fg))
        );
        assert_eq!(
            s.pixel(sysinfo::PAD + fill + 1, mid),
            Some(px(look.gauge_bg))
        );
        // The heading is in the accent colour.
        assert!(buf.iter().any(|&p| p == px(look.bar_accent)));
    }

    #[test]
    fn sysinfo_leaves_the_gauge_empty_when_memory_is_unknown() {
        let look = Look::DEFAULT;
        let (w, h) = (336, 200);
        let mut buf = surface_buf(w, h);
        let mut s = aios_text_render::Surface::new(&mut buf, w, h, w, FMT).unwrap();
        sysinfo::paint(&mut s, &BarData::UNAVAILABLE, &look);
        // Only the gauge's own rows: the heading shares the accent colour.
        let gauge_y = sysinfo::gauge_y(sysinfo::scale_for(w, h));
        let band = &buf[gauge_y * w..(gauge_y + sysinfo::GAUGE_H) * w];
        assert!(!band.iter().any(|&p| p == px(look.gauge_fg)));
        assert!(band.iter().any(|&p| p == px(look.gauge_bg)));
    }

    #[test]
    fn a_tiny_sysinfo_client_draws_background_only() {
        // Too short for the heading: the first row starts at PAD and needs
        // eight more pixels, so nothing is drawn over the background.
        let look = Look::DEFAULT;
        let mut buf = surface_buf(20, 12);
        let mut s = aios_text_render::Surface::new(&mut buf, 20, 12, 20, FMT).unwrap();
        sysinfo::paint(&mut s, &SAMPLE_DATA, &look);
        assert!(buf.iter().all(|&p| p == px(look.client_bg)));
    }

    // -------------------------------------------------------------- preview

    #[test]
    fn preview_frame_has_a_bar_two_windows_and_a_cursor() {
        let look = Look::DEFAULT;
        let frame = render_desktop(FMT, &SAMPLE_DATA);
        assert_eq!(frame.len(), SCREEN_W * SCREEN_H);
        let at = |x: usize, y: usize| frame[y * SCREEN_W + x];

        // The bar covers the top of the screen.
        assert_eq!(at(0, 0), px(look.bar_bg));
        // The bottom row is the dark foreground of the landscape.
        assert_eq!(at(SCREEN_W - 1, SCREEN_H - 1), px(look.wallpaper_bottom));
        // The terminal frame is focused, the info frame is not.
        let layout = layout::compute(SCREEN_W, SCREEN_H).expect("fits");
        let (tx, ty, _, _) = layout.terminal;
        assert_eq!(at(tx as usize, ty as usize), px(look.border_focused));
        let (ix, iy, _, _) = layout.info;
        assert_eq!(at(ix as usize, iy as usize), px(look.border));
        // The pointer's tip is on the frame at the hotspot.
        assert_eq!(
            at(CURSOR_AT.0 as usize, CURSOR_AT.1 as usize),
            px(look.cursor_outline)
        );
    }

    #[test]
    fn preview_shows_the_cursor_body_in_both_framebuffer_orders() {
        let look = Look::DEFAULT;
        let (x, y) = (CURSOR_AT.0 as usize, CURSOR_AT.1 as usize);
        for format in [PixelFormat::GOP_BGR, PixelFormat::GOP_RGB] {
            let frame = render_desktop(format, &SAMPLE_DATA);
            let tip = frame[y * SCREEN_W + x];
            let body = frame[(y + 2) * SCREEN_W + x + 1];
            assert_eq!(tip, look.cursor_outline.to_pixel(format));
            assert_eq!(body, look.cursor_fill.to_pixel(format));
            assert_ne!(body, tip);
            assert_ne!(body, look.term_bg.to_pixel(format));
        }
    }

    #[test]
    fn preview_is_deterministic() {
        let a = render_desktop(FMT, &SAMPLE_DATA);
        let b = render_desktop(FMT, &SAMPLE_DATA);
        assert_eq!(a, b);
        // And the RGB view is three bytes per pixel, top row first.
        let rgb = render_desktop_rgb(FMT, &SAMPLE_DATA);
        assert_eq!(rgb.len(), SCREEN_W * SCREEN_H * 3);
        let (r, g, b, _) = FMT.unpack(a[0]);
        assert_eq!(&rgb[..3], &[r, g, b]);
    }

    fn srgb_luminance(c: Rgb) -> f64 {
        let chan = |v: u8| {
            let s = v as f64 / 255.0;
            if s <= 0.03928 {
                s / 12.92
            } else {
                ((s + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * chan(c.r) + 0.7152 * chan(c.g) + 0.0722 * chan(c.b)
    }

    fn contrast_ratio(a: Rgb, b: Rgb) -> f64 {
        let (la, lb) = (srgb_luminance(a), srgb_luminance(b));
        let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
        (hi + 0.05) / (lo + 0.05)
    }

    #[test]
    fn look_default_has_readable_contrast_and_active_inactive_distinction() {
        let look = Look::DEFAULT;
        assert_eq!(look.term_bg, Rgb::BLACK, "terminal keeps true black background");
        assert!(contrast_ratio(look.bar_fg, look.bar_bg) >= 10.0);
        assert!(contrast_ratio(look.bar_dim, look.bar_bg) >= 4.5);
        assert!(contrast_ratio(look.bar_accent, look.bar_bg) >= 4.5);
        assert!(contrast_ratio(look::art::OPEN_SAGE, look.bar_bg) >= 4.5);
        assert!(contrast_ratio(look.bar_accent, look::art::KEYCAP_BG) >= 4.5);
        assert!(contrast_ratio(look.title_fg, look.title_bg_focused) >= 10.0);
        assert!(contrast_ratio(look.title_fg, look.title_bg) >= 7.0);
        assert!(contrast_ratio(look.text_fg, look.client_bg) >= 10.0);
        assert!(contrast_ratio(look.text_dim, look.client_bg) >= 4.5);
        assert!(contrast_ratio(look.bar_accent, look.client_bg) >= 4.5);
        assert!(contrast_ratio(look.prompt_fg, look.term_bg) >= 7.0);
        // Active vs inactive window chrome must be clearly distinguishable.
        assert_ne!(look.border_focused, look.border);
        assert!(
            (srgb_luminance(look.title_bg_focused) - srgb_luminance(look.title_bg)).abs() >= 0.15,
            "active and inactive title bars need clear luminance separation"
        );
    }

    #[test]
    fn topbar_cat_emblem_and_meow_brand_match_independent_bitmap() {
        const CAT_ROWS: [&str; 8] = [
            ".#....#.",
            "###..###",
            "########",
            "##.##.##",
            "########",
            "###..###",
            ".######.",
            "..####..",
        ];
        assert_eq!(topbar::SESSION_NAME, "MEOW");
        assert_eq!(topbar::WIDE_W, 964);
        let look = Look::DEFAULT;
        let h = look::BAR_H;
        for fmt in [PixelFormat::GOP_BGR, PixelFormat::GOP_RGB] {
            for (w, scale) in [(800usize, 1usize), (964, 2), (1280, 2)] {
                assert_eq!(topbar::scale_for(w, h), scale);
                let mut buf = surface_buf(w, h);
                {
                    let mut s = aios_text_render::Surface::new(&mut buf, w, h, w, fmt).unwrap();
                    topbar::paint(&mut s, &SAMPLE_DATA, &look);
                }
                let mark_y = (h - topbar::MARK * scale) / 2;
                let bg = look.bar_bg.to_pixel(fmt);
                let accent = look.bar_accent.to_pixel(fmt);
                for (ry, row_str) in CAT_ROWS.iter().enumerate() {
                    for (rx, ch) in row_str.bytes().enumerate() {
                        let expected = if ch == b'#' { accent } else { bg };
                        for dy in 0..scale {
                            for dx in 0..scale {
                                let x = topbar::PAD_X + rx * scale + dx;
                                let y = mark_y + ry * scale + dy;
                                assert_eq!(
                                    buf[y * w + x],
                                    expected,
                                    "cat mark mismatch at ({rx},{ry}) w={w} fmt={fmt:?}"
                                );
                            }
                        }
                    }
                }
                // Confirm corners & eyes are cutouts (not the old solid square).
                assert_eq!(buf[mark_y * w + topbar::PAD_X], bg);
                assert_eq!(buf[(mark_y + 3 * scale) * w + topbar::PAD_X + 2 * scale], bg);
                assert_eq!(buf[(mark_y + 3 * scale) * w + topbar::PAD_X + 5 * scale], bg);
                // Confirm ear tips & mid-cheek are accent.
                assert_eq!(buf[mark_y * w + topbar::PAD_X + scale], accent);
                assert_eq!(buf[mark_y * w + topbar::PAD_X + 6 * scale], accent);
                assert_eq!(buf[(h / 2) * w + topbar::PAD_X], accent);
            }
        }
    }

    #[test]
    fn narrow_and_large_data_topbar_keeps_clock_and_truthful_unavailable_state() {
        let look = Look::DEFAULT;
        let h = look::BAR_H;
        let fg = px(look.bar_fg);
        let bg = px(look.bar_bg);

        // Huge values at narrow, boundary (963/964), and wide bars must never
        // obscure the clock or draw over the left session brand.
        let huge = BarData {
            clock: Some((23, 59, 59)),
            uptime_secs: 999_999,
            cpu_online: 128,
            cpu_total: 128,
            mem_used_kb: 131_072 * 1024,
            mem_total_kb: 524_288 * 1024,
        };
        for w in [138usize, 140, 200, 512, 963, 964, 1280] {
            let scale = topbar::scale_for(w, h);
            let mut buf = surface_buf(w, h);
            {
                let mut s = aios_text_render::Surface::new(&mut buf, w, h, w, FMT).unwrap();
                topbar::paint(&mut s, &huge, &look);
            }
            let clock_w = look::text_width("23:59:59", scale);
            let clock_x = w - topbar::PAD_X - clock_w;
            assert!(
                (clock_x..w - topbar::PAD_X).any(|x| (0..h).any(|y| buf[y * w + x] == fg)),
                "clock must remain visible at w={w}"
            );
            assert!((0..topbar::PAD_X).all(|x| (0..h).all(|y| buf[y * w + x] == bg)));
        }

        // Unavailable snapshot prints dashes and differs visually from live data.
        let mut unavail = surface_buf(1280, h);
        let mut live = surface_buf(1280, h);
        {
            let mut s = aios_text_render::Surface::new(&mut unavail, 1280, h, 1280, FMT).unwrap();
            topbar::paint(&mut s, &BarData::UNAVAILABLE, &look);
            let mut s2 = aios_text_render::Surface::new(&mut live, 1280, h, 1280, FMT).unwrap();
            topbar::paint(&mut s2, &SAMPLE_DATA, &look);
        }
        assert_ne!(unavail, live);
    }

    #[test]
    fn preview_dawn_landscape_sun_lake_and_cat_are_visible_around_default_windows() {
        let bgr = render_desktop(PixelFormat::GOP_BGR, &SAMPLE_DATA);
        let rgb = render_desktop(PixelFormat::GOP_RGB, &SAMPLE_DATA);
        // Channel order invariance: unpacking RGB vs BGR yields identical RGB triples.
        assert_eq!(
            render_desktop_rgb(PixelFormat::GOP_BGR, &SAMPLE_DATA),
            render_desktop_rgb(PixelFormat::GOP_RGB, &SAMPLE_DATA)
        );
        let unpack = |buf: &[u32], fmt: PixelFormat, x: usize, y: usize| -> (u8, u8, u8) {
            let (r, g, b, _) = fmt.unpack(buf[y * SCREEN_W + x]);
            (r, g, b)
        };
        let layout = layout::compute(SCREEN_W, SCREEN_H).expect("fits");
        let term_right = (layout.terminal.0 + layout.terminal.2 as i32) as usize;
        let info_bottom = (layout.info.1 + layout.info.3 as i32) as usize;

        // Open right sky: cool blue zenith above, warm luminous sun core at (1120, 348).
        assert!(1120 > term_right, "sun centre must sit clear of terminal/info stack");
        let (sr, sg, sb) = unpack(&bgr, PixelFormat::GOP_BGR, 1120, 32);
        assert!(sb > sr && sb > sg, "upper dawn sky should be cool slate-blue, got ({sr},{sg},{sb})");
        let (cr, cg, cb) = unpack(&bgr, PixelFormat::GOP_BGR, 1120, 348);
        assert!(cr >= 250 && cg >= 240 && cb >= 220, "sun core must be luminous dawn gold, got ({cr},{cg},{cb})");
        assert_eq!(
            unpack(&bgr, PixelFormat::GOP_BGR, 1120, 348),
            unpack(&rgb, PixelFormat::GOP_RGB, 1120, 348)
        );

        // Open lower panorama below System info: mirror lake, reflection, and perched cat.
        assert!(668 > info_bottom, "cat silhouette must sit clear below System info");
        let (lr, _lg, lb) = unpack(&bgr, PixelFormat::GOP_BGR, 600, 640);
        assert!(lb > lr, "open mirror lake should carry cool slate reflection");
        let (rr, _rg, rb) = unpack(&bgr, PixelFormat::GOP_BGR, 1120, 590);
        assert!(rr > rb, "sun reflection on lake should be warm gold");

        // Cat silhouette (#0f151e) and warm dawn rim light (#ffd9a0) in open lower-centre-right
        // (also strictly left of the assistant window x=994).
        let mut saw_cat = false;
        let mut saw_rim = false;
        for y in 665..725 {
            for x in 725..780 {
                let c = unpack(&bgr, PixelFormat::GOP_BGR, x, y);
                if c == (15, 21, 30) {
                    saw_cat = true;
                }
                if c == (255, 217, 160) {
                    saw_rim = true;
                }
            }
        }
        assert!(saw_cat, "perched geometric cat silhouette must be visible below default windows");
        assert!(saw_rim, "warm dawn rim light on cat must be visible below default windows");
    }
}

/// The launcher (DESKTOP-8): the menu's model and the frame it draws.
#[cfg(test)]
mod launcher_tests {
    use super::launcher::{self, Action, Entry, Launcher};
    use super::look::Look;
    use super::PixelFormat;

    const FMT: PixelFormat = PixelFormat::GOP_BGR;

    /// Every byte the keyboard driver can produce that is not Tab: text, Enter
    /// and Backspace. Ctrl, Alt, the arrows and the function keys produce no
    /// byte at all, which is why the menu opens on Tab.
    const ORDINARY: [u8; 8] = [b'a', b'Z', b'1', b'9', b' ', b'\n', 0x08, b'~'];

    #[test]
    fn a_closed_menu_passes_every_byte_but_tab() {
        for byte in ORDINARY {
            let mut menu = Launcher::new();
            assert_eq!(menu.key(byte), Action::Pass, "{byte:?} must reach the shell");
            assert!(!menu.is_open(), "{byte:?} must not open the menu");
        }
        let mut menu = Launcher::new();
        assert_eq!(menu.key(launcher::KEY), Action::Consumed);
        assert!(menu.is_open());
    }

    #[test]
    fn tab_and_enter_close_an_open_menu() {
        for closer in [launcher::KEY, b'\n'] {
            let mut menu = Launcher::new();
            menu.key(launcher::KEY);
            assert_eq!(menu.key(closer), Action::Consumed, "{closer:?} must close");
            assert!(!menu.is_open(), "{closer:?} must leave the menu down");
        }
    }

    #[test]
    fn a_digit_toggles_an_installed_entry_and_closes_the_menu() {
        let mut menu = Launcher::new();
        menu.key(launcher::KEY);
        assert_eq!(menu.key(b'1'), Action::Toggle(Entry::Terminal));
        assert!(!menu.is_open(), "a pick closes the menu");

        let mut menu = Launcher::new();
        menu.key(launcher::KEY);
        assert_eq!(menu.key(b'2'), Action::Toggle(Entry::Assistant));
        assert!(!menu.is_open());
    }

    #[test]
    fn an_entry_with_no_window_says_so_and_leaves_the_menu_up() {
        for (digit, entry) in [(b'3', Entry::Files), (b'4', Entry::Monitor)] {
            let mut menu = Launcher::new();
            menu.key(launcher::KEY);
            assert_eq!(menu.key(digit), Action::Missing(entry));
            assert!(menu.is_open(), "a refused pick leaves the menu up");
        }
    }

    #[test]
    fn an_open_menu_swallows_everything_else() {
        for byte in [b'a', b'Z', b' ', 0x08, b'~', b'0', b'5', b'9'] {
            let mut menu = Launcher::new();
            menu.key(launcher::KEY);
            assert_eq!(menu.key(byte), Action::Consumed, "{byte:?} must not leak");
            assert!(menu.is_open(), "{byte:?} must leave the menu up");
        }
    }


    #[test]
    fn all_launcher_label_pixels_match_the_font_at_both_scales() {
        use aios_text_render::font::GLYPH_ART;
        let look = Look::DEFAULT;
        for scale in [1usize, 2] {
            let (w, h) = (228 * scale, 68 * scale);
            assert_eq!(launcher::scale_for(w, h), scale);
            for open in [[false; 4], [true, true, false, false]] {
                let stride = w + 7;
                let guard = 0xdeadbeef;
                let mut pixels = vec![guard; stride * h + 11];
                let mut s = aios_text_render::Surface::new(&mut pixels, w, h, stride, FMT).unwrap();
                launcher::paint(&mut s, &open, &look);
                for (i, label) in ["Terminal", "Assistant", "Files", "Monitor"].iter().enumerate() {
                    for (j, ch) in label.bytes().enumerate() {
                        let glyph = GLYPH_ART[usize::from(ch - b' ')];
                        for dy in 0..8 * scale {
                            let row = glyph[dy / scale].as_bytes();
                            for dx in 0..8 * scale {
                                let x = (launcher::LABEL_X + j * 8) * scale + dx;
                                let y = (12 + 12 * i) * scale + dy;
                                let expected = if row.get(dx / scale) == Some(&b'#') {
                                    look.bar_fg
                                } else {
                                    look.bar_bg
                                };
                                assert_eq!(
                                    pixels[y * stride + x],
                                    expected.to_pixel(FMT),
                                    "label={label} x={x} y={y} scale={scale}"
                                );
                            }
                        }
                    }
                }
                for line in pixels[..stride * h].chunks_exact(stride) {
                    assert!(line[w..].iter().all(|p| *p == guard));
                }
                assert!(pixels[stride * h..].iter().all(|p| *p == guard));
            }
        }
    }

    #[test]
    fn the_entries_are_the_ones_the_card_names() {
        assert_eq!(launcher::ENTRIES.len(), 4);
        let labels: [&str; 4] = [
            launcher::ENTRIES[0].label(),
            launcher::ENTRIES[1].label(),
            launcher::ENTRIES[2].label(),
            launcher::ENTRIES[3].label(),
        ];
        assert_eq!(labels, ["Terminal", "Assistant", "Files", "Monitor"]);
        for (index, entry) in launcher::ENTRIES.iter().enumerate() {
            assert_eq!(entry.index(), index);
            assert_eq!(entry.digit(), b'1' + index as u8);
            assert_eq!(Entry::from_digit(entry.digit()), Some(*entry));
        }
        assert!(Entry::Terminal.installed() && Entry::Assistant.installed());
        assert!(!Entry::Files.installed() && !Entry::Monitor.installed());
        assert_eq!(Entry::from_digit(b'5'), None);
    }

    #[test]
    fn the_menu_fits_its_rows_at_both_scales() {
        assert_eq!(launcher::scale_for(launcher::MENU_W, launcher::MENU_H), 1);
        assert_eq!(
            launcher::scale_for(launcher::MENU_W * 2, launcher::MENU_H * 2),
            2
        );
        // A client too small for even one scale falls back to scale 1 rather
        // than drawing nothing.
        assert_eq!(launcher::scale_for(launcher::MENU_W, launcher::MENU_H / 2), 1);
    }

    #[test]
    fn the_menu_draws_a_row_per_entry_and_shows_the_window_state() {
        let look = Look::DEFAULT;
        let w = launcher::MENU_W * 2;
        let h = launcher::MENU_H * 2;

        let mut closed = vec![0u32; w * h];
        {
            let mut s = aios_text_render::Surface::new(&mut closed, w, h, w, FMT).unwrap();
            launcher::paint(&mut s, &[false; 4], &look);
        }
        let mut open = vec![0u32; w * h];
        {
            let mut s = aios_text_render::Surface::new(&mut open, w, h, w, FMT).unwrap();
            launcher::paint(&mut s, &[true, false, false, false], &look);
        }

        // Not a blank panel: the menu's own background plus text.
        assert!(closed.iter().any(|p| *p != closed[0]));
        // Opening the terminal changes exactly the first row's band, because
        // only that row's state word differs.
        let row_h = launcher::ROW_H * 2;
        let pad = launcher::PAD * 2;
        let first_row = &closed[pad * w..(pad + row_h) * w];
        let first_row_open = &open[pad * w..(pad + row_h) * w];
        assert_ne!(first_row, first_row_open, "the first row must show the state");
        let below = &closed[(pad + row_h) * w..];
        let below_open = &open[(pad + row_h) * w..];
        assert_eq!(below, below_open, "no other row may change");
    }

    /// MUST: a byte the menu swallows must not read as an idle
    /// keyboard. The shell's line editor takes a serial byte when its keyboard
    /// poll returns nothing, so a consumed key that came back as `None` would
    /// let one pending COM1 byte into the line for every key the menu ate.
    /// Draining means `None` means empty — so the source is polled until it is.
    #[test]
    fn a_consumed_key_does_not_read_as_an_idle_keyboard() {
        // Tab opens the menu, `a` is typed at the open menu and swallowed, and
        // then the keyboard is empty.
        let source = [launcher::KEY, b'a'];
        let mut at = 0usize;
        let mut polls = 0usize;
        let mut next = || {
            polls += 1;
            let byte = source.get(at).copied();
            at += 1;
            byte
        };
        let mut model = Launcher::new();
        let mut route = |byte: u8| match model.key(byte) {
            Action::Pass => Some(byte),
            _ => None,
        };

        assert_eq!(launcher::drain_consumed(&mut next, &mut route), None);
        assert_eq!(
            polls, 3,
            "the source must be polled until it is empty, not stopped at the first swallowed key"
        );
    }

    /// A consumed key is drained and the next key still reaches the shell: Tab
    /// opens the menu, Tab closes it, and the byte after that is the shell's.
    #[test]
    fn a_consumed_key_is_drained_and_the_next_one_still_arrives() {
        let source = [launcher::KEY, launcher::KEY, b'x'];
        let mut at = 0usize;
        let mut next = || {
            let byte = source.get(at).copied();
            at += 1;
            byte
        };
        let mut model = Launcher::new();
        let mut route = |byte: u8| match model.key(byte) {
            Action::Pass => Some(byte),
            _ => None,
        };

        assert_eq!(launcher::drain_consumed(&mut next, &mut route), Some(b'x'));
    }

    /// A key the menu does not want comes out unchanged, and the drain stops
    /// there: one poll, one byte.
    #[test]
    fn a_key_the_menu_does_not_want_comes_out_unchanged() {
        let source = [b'x', b'y'];
        let mut at = 0usize;
        let mut polls = 0usize;
        let mut next = || {
            polls += 1;
            let byte = source.get(at).copied();
            at += 1;
            byte
        };
        let mut model = Launcher::new();
        let mut route = |byte: u8| match model.key(byte) {
            Action::Pass => Some(byte),
            _ => None,
        };

        assert_eq!(launcher::drain_consumed(&mut next, &mut route), Some(b'x'));
        assert_eq!(polls, 1, "a passing key must not cost a second poll");
    }

    /// An empty keyboard is `None` straight away, which is the one case the
    /// line editor is allowed to read as idle.
    #[test]
    fn an_empty_keyboard_is_none_at_once() {
        let mut polls = 0usize;
        let mut next = || {
            polls += 1;
            None
        };
        let mut route = |byte: u8| Some(byte);
        assert_eq!(launcher::drain_consumed(&mut next, &mut route), None);
        assert_eq!(polls, 1);
    }

    #[test]
    fn the_state_word_says_what_is_true() {
        assert_eq!(launcher::state_word(Entry::Terminal, true), "open");
        assert_eq!(launcher::state_word(Entry::Terminal, false), "closed");
        assert_eq!(launcher::state_word(Entry::Files, false), "not installed");
        assert_eq!(launcher::state_word(Entry::Files, true), "not installed");
    }

    #[test]
    fn launcher_draws_distinct_dock_icons_keycaps_and_truthful_state_indicators() {
        let look = Look::DEFAULT;
        for fmt in [PixelFormat::GOP_BGR, PixelFormat::GOP_RGB] {
            for scale in [1usize, 2] {
                let w = launcher::MENU_W * scale;
                let h = launcher::MENU_H * scale;
                let open = [true, false, true, false];
                let mut buf = vec![0u32; w * h];
                {
                    let mut s = aios_text_render::Surface::new(&mut buf, w, h, w, fmt).unwrap();
                    launcher::paint(&mut s, &open, &look);
                }
                let at = |x: usize, y: usize| buf[y * w + x];
                let bg = look.bar_bg.to_pixel(fmt);
                let accent = look.bar_accent.to_pixel(fmt);
                let sage = super::look::art::OPEN_SAGE.to_pixel(fmt);
                let dim = look.bar_dim.to_pixel(fmt);
                let border = super::look::art::DOCK_BORDER.to_pixel(fmt);

                // Floating dock outer border.
                assert_eq!(at(0, 0), border);
                assert_eq!(at(w - 1, h - 1), border);

                // Extract each row's 10x10 dock icon tile and verify all 4 icons
                // are non-blank, chamfered at corners, and pairwise distinct.
                let mut tiles: Vec<Vec<u32>> = Vec::new();
                for row in 0..4 {
                    let row_y = (launcher::PAD + row * launcher::ROW_H) * scale;
                    let tx0 = 18 * scale;
                    let ty0 = row_y + scale;
                    // Chamfered top-left corner stays bar_bg; interior has icon art.
                    assert_eq!(at(tx0, ty0), bg, "dock tile corner should be chamfered");
                    let mut tile = Vec::new();
                    for dy in 0..10 * scale {
                        for dx in 0..10 * scale {
                            tile.push(at(tx0 + dx, ty0 + dy));
                        }
                    }
                    let distinct: std::collections::HashSet<u32> = tile.iter().copied().collect();
                    assert!(distinct.len() >= 3, "icon row {row} must carry multi-colour art");
                    tiles.push(tile);
                }
                for a in 0..4 {
                    for b in (a + 1)..4 {
                        assert_ne!(tiles[a], tiles[b], "icons {a} and {b} must be distinct");
                    }
                }

                // Row 0 (Terminal, installed + open): terracotta left rail + filled sage dot.
                let r0 = launcher::PAD * scale;
                assert_eq!(at(3 * scale, r0 + 2 * scale), accent);
                assert_eq!(at(110 * scale, r0 + 4 * scale), sage);
                assert_eq!(at(111 * scale, r0 + 5 * scale), sage);

                // Row 1 (Assistant, installed + closed): no left rail, hollow slate ring.
                let r1 = (launcher::PAD + launcher::ROW_H) * scale;
                assert_eq!(at(3 * scale, r1 + 2 * scale), bg);
                assert_eq!(at(110 * scale, r1 + 4 * scale), dim);
                assert_eq!(at(111 * scale, r1 + 5 * scale), bg);

                // Row 2 (Files, NOT installed even though open[2] == true): no open rail,
                // no sage indicator — truthful muted dash instead.
                let r2 = (launcher::PAD + 2 * launcher::ROW_H) * scale;
                assert_eq!(at(3 * scale, r2 + 2 * scale), bg);
                assert_eq!(at(110 * scale, r2 + 4 * scale), bg);
                assert_eq!(at(110 * scale, r2 + 5 * scale), dim);
            }
        }
    }
}
