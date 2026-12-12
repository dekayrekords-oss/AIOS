//! The deterministic-demonstration contract.
//!
//! `examples/render_demo.rs` prints checksums for a human or an agent to
//! compare across runs. This file asserts the three properties that make those
//! numbers meaningful, and pins a golden hash so an unintended change to the
//! font, the palette or the scaling rule fails a test instead of quietly
//! changing what a device would display.

use aios_text_render::{render_grid, Cell, PixelFormat, Target, TextTerminal};

const COLS: usize = 16;
const ROWS: usize = 4;

/// A small fixed screen: two colours, a bold run, a wrap and a scroll.
fn fixture() -> TextTerminal<COLS, ROWS> {
    let mut t: TextTerminal<COLS, ROWS> = TextTerminal::new();
    t.set_colors(15, 4);
    t.write_str("AIOS DEMO\n");
    t.set_colors(3, 0);
    t.write_str("wrap 0123456789AB\n");
    t.set_bold(true);
    t.set_colors(1, 0);
    t.write_str("bold\n");
    t.set_bold(false);
    t.set_colors(7, 0);
    t.write_str("scroll one\nscroll two\n");
    t.set_cursor(0, ROWS - 1);
    t.set_colors(0, 7);
    t.write_str("cursor");
    t
}

fn fnv1a(words: &[u32]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for w in words {
        for byte in w.to_le_bytes() {
            h ^= byte as u64;
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    h
}

fn render_in(format: PixelFormat) -> (Vec<u32>, u64) {
    let term = fixture();
    let cells: Vec<Cell> = term.cells().iter().flatten().copied().collect();
    let target = Target::new(COLS * 8, ROWS * 8, COLS * 8, format);
    let mut buf = vec![0u32; COLS * 8 * ROWS * 8];
    render_grid(&mut buf, target, &cells, COLS, ROWS).unwrap();
    let h = fnv1a(&buf);
    (buf, h)
}

#[test]
fn the_demonstration_is_deterministic() {
    let (a, ha) = render_in(PixelFormat::GOP_BGR);
    let (b, hb) = render_in(PixelFormat::GOP_BGR);
    assert_eq!(a, b, "same input, same pixels");
    assert_eq!(ha, hb);
    // The buffer is not trivially blank, so determinism is not vacuous.
    assert!(a.iter().any(|p| *p != 0));
}

#[test]
fn the_two_gop_formats_render_differently_and_converting_bridges_them() {
    let (bgr, hash_bgr) = render_in(PixelFormat::GOP_BGR);
    let (rgb, hash_rgb) = render_in(PixelFormat::GOP_RGB);
    assert_ne!(hash_bgr, hash_rgb, "BGR and RGB are genuinely different");

    let converted: Vec<u32> = bgr
        .iter()
        .map(|&w| PixelFormat::GOP_BGR.convert(w, PixelFormat::GOP_RGB))
        .collect();
    assert_eq!(
        converted, rgb,
        "converting the BGR render reproduces the direct RGB render"
    );
    assert_eq!(fnv1a(&converted), hash_rgb);
}

#[test]
fn the_demonstration_screen_hashes_to_its_recorded_value() {
    // A golden. It changes only if the font, the palette, the scaling rule or
    // the terminal model changes -- all of which change what a device shows, so
    // a failure here is a prompt to re-derive the expected image deliberately
    // rather than an inconvenience to be silenced.
    let (_, hash_bgr) = render_in(PixelFormat::GOP_BGR);
    let (_, hash_rgb) = render_in(PixelFormat::GOP_RGB);
    assert_eq!(hash_bgr, 0xa592_bbae_8019_3681, "GOP Bgr golden");
    assert_eq!(hash_rgb, 0xcadf_36cb_d0f3_1859, "GOP Rgb golden");
}
