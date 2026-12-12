//! A deterministic rendering demonstration, runnable on the host.
//!
//! ```
//! cargo run -p aios-text-render --example render_demo
//! ```
//!
//! It renders one fixed screen through the real adapter into both UEFI GOP
//! pixel formats and prints, for each: the geometry, an FNV-1a checksum of the
//! pixel buffer, and a text preview. Two properties make the output usable as
//! evidence rather than as a screenshot:
//!
//! * **Deterministic.** Same input, same bytes, every run and every host. There
//!   is no clock, no allocator address, no iteration order, and no device.
//! * **Cross-checked.** The BGR buffer converted to RGB must hash equal to the
//!   buffer rendered directly in RGB. If the format handling regressed, the two
//!   hashes would diverge and the run says so.
//!
//! The same screen is pinned by a golden hash in `tests/demo.rs`, so a change
//! to the font, the palette or the scaling rule fails a test rather than
//! silently changing what a device would show.

use aios_text_render::{render_grid, Cell, PixelFormat, Target, TextTerminal};

/// The demonstration grid.
const COLS: usize = 40;
const ROWS: usize = 10;

/// A fixed screen that exercises the whole terminal model: glyphs, colours,
/// bold, wrapping, scrolling and explicit cursor placement.
fn build_screen() -> TextTerminal<COLS, ROWS> {
    let mut t: TextTerminal<COLS, ROWS> = TextTerminal::new();

    t.set_colors(15, 4); // bright white on blue
    t.write_str("AIOS TEXT RENDERER -- DETERMINISTIC DEMO\n");

    t.set_colors(2, 0); // green on black
    t.write_str("glyphs: ");
    t.set_colors(7, 0);
    t.write_str("ABCDEFGHIJKLMNOPQRSTUVWXYZ\n");

    t.set_colors(3, 0); // brown: three distinct channels
    t.write_str("colour: RGB and BGR must differ\n");

    t.set_bold(true);
    t.set_colors(1, 0); // bold brightens index 1 to 9
    t.write_str("bold:   brightened foreground\n");
    t.set_bold(false);

    // Deliberately longer than the row, so the wrap is part of the fixture.
    t.set_colors(6, 0);
    t.write_str("wrap:   a line long enough to overflow the last column twice over\n");

    // Fill past the bottom so the scroll is part of the fixture too.
    for i in 0..6 {
        t.set_colors(7, 0);
        t.write_str("scroll row ");
        t.put_char((b'0' + i) as char);
        t.put_char('\n');
    }

    t.set_cursor(0, ROWS - 1);
    t.set_colors(0, 7); // inverted cursor block
    t.write_str("cursor: placed explicitly here");

    t
}

/// FNV-1a over the little-endian bytes of the buffer. Chosen because it is
/// trivial to reimplement anywhere — a second implementation on the guest is a
/// real cross-check, not a re-run of this code.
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

/// The terminal's own grid, as text — what the user would read.
fn preview(cells: &[Cell], cols: usize, rows: usize) -> String {
    let mut s = String::with_capacity((cols + 1) * rows);
    for y in 0..rows {
        for x in 0..cols {
            let ch = cells[y * cols + x].ch;
            s.push(if ch.is_ascii_graphic() || ch == ' ' {
                ch
            } else {
                '?'
            });
        }
        s.push('\n');
    }
    s
}

/// An 8x8 cell's pixels as `#`/`.` art, so the glyph pixels are visible in the
/// terminal and not only in a hash.
fn cell_art(buf: &[u32], stride: usize, cx: usize, cy: usize, bg: u32) -> String {
    let mut s = String::new();
    for y in 0..8 {
        for x in 0..8 {
            let px = buf[(cy * 8 + y) * stride + cx * 8 + x];
            s.push(if px == bg { '.' } else { '#' });
        }
        s.push('\n');
    }
    s
}

fn main() {
    let term = build_screen();
    let cells: Vec<Cell> = term.cells().iter().flatten().copied().collect();

    let width = COLS * 8;
    let height = ROWS * 8;

    let bgr = Target::gop_bgr(width, height, width);
    let rgb = Target::gop_rgb(width, height, width);

    let mut buf_bgr = vec![0u32; width * height];
    let mut buf_rgb = vec![0u32; width * height];
    render_grid(&mut buf_bgr, bgr, &cells, COLS, ROWS).expect("BGR render");
    render_grid(&mut buf_rgb, rgb, &cells, COLS, ROWS).expect("RGB render");

    let hash_bgr = fnv1a(&buf_bgr);
    let hash_rgb = fnv1a(&buf_rgb);

    // The cross-check: re-express the BGR buffer in RGB. Colour is preserved and
    // the reserved byte is re-derived, so it must equal the direct RGB render.
    let converted: Vec<u32> = buf_bgr
        .iter()
        .map(|&w| PixelFormat::GOP_BGR.convert(w, PixelFormat::GOP_RGB))
        .collect();
    let hash_converted = fnv1a(&converted);

    println!("AIOS text renderer -- deterministic demonstration");
    println!("grid: {COLS} x {ROWS} cells, {width} x {height} pixels, stride {width}");
    println!();
    println!("  format                 checksum (FNV-1a)");
    println!("  GOP Bgr / Bgrx8888     {hash_bgr:#018x}");
    println!("  GOP Rgb / Rgbx8888     {hash_rgb:#018x}");
    println!("  Bgr converted to Rgb   {hash_converted:#018x}");
    println!();

    assert_ne!(
        hash_bgr, hash_rgb,
        "the two GOP formats must not render identically"
    );
    assert_eq!(
        hash_converted, hash_rgb,
        "converting BGR to RGB must reproduce the direct RGB render"
    );
    println!("  [ok] BGR != RGB  (the formats are genuinely different)");
    println!("  [ok] convert(BGR -> RGB) == direct RGB render");
    println!();

    println!("--- terminal grid ---");
    print!("{}", preview(&cells, COLS, ROWS));

    // Cell (0, 0) holds 'A' of "AIOS..." -- the first glyph, at 1:1 scale.
    let black_bgr = PixelFormat::GOP_BGR.pack(0, 0, 0);
    println!("--- cell (0,0) pixels, '#' = ink ---");
    print!("{}", cell_art(&buf_bgr, width, 0, 0, black_bgr));
}
