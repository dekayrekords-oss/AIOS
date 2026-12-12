//! Live terminal demonstration integrating Workbuddy's `aios-text-render`.
//!
//! Demonstrates:
//! 1. Identifiable font glyphs from Workbuddy's 8x8 font asset.
//! 2. Multiple distinct ANSI palette colors (foreground & background).
//! 3. Deferred automatic line wrapping across column boundaries.
//! 4. Cursor movement (`set_cursor`) and placement.
//! 5. Vertical terminal scrolling (`scroll_up`) retaining active background color.
//! 6. Distinction between background cells and glyph ink pixels.

use super::Color;
use aios_text_render::{PixelFormat as CrateFormat, Surface, TextTerminal};

/// Visible cell dimensions for the demonstration terminal.
pub const DEMO_COLS: usize = 64;
pub const DEMO_ROWS: usize = 14;
pub const DEMO_PIXEL_W: usize = DEMO_COLS * 8; // 512 pixels
pub const DEMO_PIXEL_H: usize = DEMO_ROWS * 8; // 112 pixels

/// Top-left display placement on the standard 1280x800 resolution.
pub const DEMO_DST_X: usize = 384;
pub const DEMO_DST_Y: usize = 530;

/// Render an integrated terminal demonstration into the live framebuffer.
pub fn render_terminal_demo() {
    let mut term: TextTerminal<DEMO_COLS, DEMO_ROWS> = TextTerminal::new();

    // 1. Initial banner line (will be scrolled off to prove scroll history)
    term.set_colors(2, 0); // Green on Black
    term.write_str("AIOS LIVE GRAPHICS INITIALIZING...\n");

    // 2. Palette colors line (will land on Row 0 after 1 scroll)
    term.set_colors(1, 0);
    term.write_str("[RED] ");
    term.set_colors(2, 0);
    term.write_str("[GRN] ");
    term.set_colors(4, 0);
    term.write_str("[BLU] ");
    term.set_colors(6, 0);
    term.write_str("[CYN] ");
    term.set_colors(5, 0);
    term.write_str("[MAG] ");
    term.set_colors(11, 0);
    term.write_str("[YEL]\n");

    // 3. Cursor movement line (lands on Row 1)
    term.set_cursor(10, 2);
    term.set_colors(14, 0); // Bright Cyan
    term.write_str("CURSOR AT COL 10\n");

    // 4. Automatic line wrapping (78 chars into 64-col terminal, lands on Rows 2 & 3)
    term.set_cursor(0, 3);
    term.set_colors(7, 0); // Light Gray
    term.write_str("WRAP: 0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789ABCDEF_OVERFLOW_WRAPPED");
    term.put_char('\n');

    // 5. Several lines of scroll content (Rows 4..=11)
    for i in 1..=8 {
        term.set_colors(15, 0); // White
        term.write_str("Scroll buffer line ");
        term.put_char((b'0' + (i % 10)) as char);
        term.put_char('\n');
    }

    // 6. Scrolled status line (Row 12): White on Blue (palette 4)
    term.set_colors(15, 4); // Bright White on Blue
    term.write_str("SCROLL STATUS: VERIFIED OK");
    term.put_char('\n');

    // 7. Interactive prompt simulation with cursor block (Row 13)
    term.set_colors(10, 0); // Bright Green prompt
    term.write_str("aios> ");
    term.set_colors(0, 7); // Inverted cursor block
    term.put_char(' ');

    // Render into an offscreen DRAM buffer.
    //
    // The buffer must be in the *device's* format: `blit_rect` below copies
    // raw u32 words, so building it Bgra8888 would write 0xFF into the
    // reserved byte on Bgr devices and swap R/B on Rgb devices.
    let Some(desc) = super::descriptor() else {
        return;
    };
    let crate_format = match desc.format {
        super::PixelFormat::Bgr => CrateFormat::GOP_BGR,
        super::PixelFormat::Rgb => CrateFormat::GOP_RGB,
    };

    let mut offscreen = alloc::vec![0u32; DEMO_PIXEL_W * DEMO_PIXEL_H];
    let Ok(mut offscreen_surf) = Surface::new(
        &mut offscreen,
        DEMO_PIXEL_W,
        DEMO_PIXEL_H,
        DEMO_PIXEL_W,
        crate_format,
    ) else {
        return;
    };

    if term.render_into(&mut offscreen_surf).is_err() {
        return;
    }

    // Transfer offscreen buffer to live MMIO framebuffer under exclusive lock
    let success = super::with_surface(|hw_surf| {
        // Draw 3px cyan border around the terminal window
        hw_surf.fill_rect(
            DEMO_DST_X.saturating_sub(4),
            DEMO_DST_Y.saturating_sub(4),
            DEMO_PIXEL_W + 8,
            DEMO_PIXEL_H + 8,
            Color::CYAN,
        );
        // Blit offscreen buffer to hardware MMIO via volatile writes
        hw_surf.blit_rect(
            &offscreen,
            DEMO_PIXEL_W,
            DEMO_PIXEL_W,
            DEMO_PIXEL_H,
            DEMO_DST_X,
            DEMO_DST_Y,
        );
    })
    .is_some();

    if success {
        crate::kprintln!(
            "[GRAPHICS] Terminal demo rendered: {}x{} cells at ({},{}) offscreen-to-live blit OK",
            DEMO_COLS,
            DEMO_ROWS,
            DEMO_DST_X,
            DEMO_DST_Y
        );
    }
}
