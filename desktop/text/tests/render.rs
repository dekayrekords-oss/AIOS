//! Pixel-level rendering: exact assertions, plus controls that show those
//! assertions can fail.
//!
//! The expected pixels are re-derived here by an independent 1:1 expansion of
//! the glyph bits rather than by calling the renderer's own scaling code, so a
//! mistake in `draw_cell` cannot be masked by the same mistake in the oracle.

use aios_text_render::{
    draw_cell, glyph, palette, palette_for, Cell, PixelFormat, RenderError, Surface, TextTerminal,
    DEFAULT_BG, DEFAULT_FG, FALLBACK_GLYPH, PALETTE_RGB,
};

const FMT: PixelFormat = PixelFormat::Bgra8888;

fn ink() -> u32 {
    palette(DEFAULT_FG)
}

fn bgword() -> u32 {
    palette(DEFAULT_BG)
}

/// An independent re-derivation of a single 8x8 cell: background everywhere,
/// then ink wherever the glyph bit is set.
fn expected_cell(g: &[u8; 8], fg: u32, bg: u32) -> Vec<u32> {
    let mut v = vec![bg; 64];
    for (gy, row) in g.iter().enumerate() {
        for gx in 0..8 {
            if row & (1 << gx) != 0 {
                v[gy * 8 + gx] = fg;
            }
        }
    }
    v
}

/// Copy one `cw x ch` cell out of a rendered buffer.
fn region(buf: &[u32], stride: usize, cw: usize, ch: usize, cx: usize, cy: usize) -> Vec<u32> {
    let mut v = Vec::with_capacity(cw * ch);
    for y in 0..ch {
        let base = (cy * ch + y) * stride + cx * cw;
        v.extend_from_slice(&buf[base..base + cw]);
    }
    v
}

/// Render `text` into a `cols x rows` grid on a `cols*8 x rows*8` surface and
/// hand back the pixels.
fn render<const COLS: usize, const ROWS: usize>(text: &str) -> Vec<u32> {
    let mut buf = vec![0u32; COLS * 8 * ROWS * 8];
    let stride = COLS * 8;
    {
        let mut s = Surface::new(&mut buf, stride, ROWS * 8, stride, FMT).unwrap();
        let mut t: TextTerminal<COLS, ROWS> = TextTerminal::new();
        t.write_str(text);
        t.render_into(&mut s).unwrap();
    }
    buf
}

#[test]
fn one_character_lands_exactly_on_its_glyph_pixels() {
    let buf = render::<1, 1>("A");
    assert_eq!(buf, expected_cell(glyph('A').unwrap(), ink(), bgword()));
}

#[test]
fn every_visible_ascii_character_renders_some_ink() {
    // A character whose glyph is all-zero would be indistinguishable from a
    // space, so each printable character except the space itself must put ink
    // somewhere in its cell.
    for code in 0x21u32..=0x7E {
        let c = char::from_u32(code).unwrap();
        let buf = render::<1, 1>(&c.to_string());
        assert!(
            buf.iter().any(|p| *p == ink()),
            "character {c:?} ({code:#04x}) rendered no ink at all"
        );
    }
}

#[test]
fn whitespace_is_pure_background() {
    let buf = render::<1, 1>(" ");
    assert!(buf.iter().all(|p| *p == bgword()));
}

#[test]
fn foreground_and_background_are_exact_palette_words() {
    let mut buf = [0u32; 64];
    {
        let mut s = Surface::new(&mut buf, 8, 8, 8, FMT).unwrap();
        let cell = Cell {
            ch: 'I',
            fg: 1, // red
            bg: 4, // blue
            bold: false,
        };
        draw_cell(&mut s, 0, 0, 8, 8, &cell);
    }
    assert_eq!(
        buf.to_vec(),
        expected_cell(glyph('I').unwrap(), palette(1), palette(4))
    );
    assert!(buf.contains(&palette(1)) && buf.contains(&palette(4)));
    assert!(!buf.contains(&palette(7)));
}

#[test]
fn bold_brightens_a_low_foreground_and_leaves_a_high_one_alone() {
    let mut buf = [0u32; 64];
    {
        let mut s = Surface::new(&mut buf, 8, 8, 8, FMT).unwrap();
        draw_cell(
            &mut s,
            0,
            0,
            8,
            8,
            &Cell {
                ch: 'I',
                fg: 1,
                bg: 0,
                bold: true,
            },
        );
    }
    assert_eq!(
        buf.to_vec(),
        expected_cell(glyph('I').unwrap(), palette(9), palette(0)),
        "bold index 1 draws as 9"
    );

    let mut buf = [0u32; 64];
    {
        let mut s = Surface::new(&mut buf, 8, 8, 8, FMT).unwrap();
        draw_cell(
            &mut s,
            0,
            0,
            8,
            8,
            &Cell {
                ch: 'I',
                fg: 12,
                bg: 0,
                bold: true,
            },
        );
    }
    assert_eq!(
        buf.to_vec(),
        expected_cell(glyph('I').unwrap(), palette(12), palette(0)),
        "an already-bright index is not shifted again"
    );
}

#[test]
fn a_missing_glyph_draws_the_fallback_and_does_not_vanish() {
    let buf = render::<1, 1>("\u{2603}");
    assert_eq!(buf, expected_cell(&FALLBACK_GLYPH, ink(), bgword()));
    assert!(
        buf.iter().any(|p| *p == ink()),
        "an unsupported character must be visible, not blank"
    );
    assert_ne!(buf, vec![bgword(); 64]);
}

#[test]
fn wrapping_puts_the_overflow_on_the_next_row() {
    let buf = render::<2, 2>("abc");
    let stride = 16;
    assert_eq!(
        region(&buf, stride, 8, 8, 0, 0),
        expected_cell(glyph('a').unwrap(), ink(), bgword())
    );
    assert_eq!(
        region(&buf, stride, 8, 8, 1, 0),
        expected_cell(glyph('b').unwrap(), ink(), bgword())
    );
    assert_eq!(
        region(&buf, stride, 8, 8, 0, 1),
        expected_cell(glyph('c').unwrap(), ink(), bgword()),
        "'c' wrapped to the start of row 1"
    );
    assert_eq!(region(&buf, stride, 8, 8, 1, 1), vec![bgword(); 64]);
}

#[test]
fn scrolling_moves_the_oldest_row_off_the_top() {
    // One column, two rows: A, B, then C pushes A out.
    let buf = render::<1, 2>("A\nB\nC");
    let stride = 8;
    assert_eq!(
        region(&buf, stride, 8, 8, 0, 0),
        expected_cell(glyph('B').unwrap(), ink(), bgword()),
        "row 0 now holds B"
    );
    assert_eq!(
        region(&buf, stride, 8, 8, 0, 1),
        expected_cell(glyph('C').unwrap(), ink(), bgword())
    );
}

#[test]
fn clearing_returns_every_pixel_to_the_background() {
    let mut buf = vec![0u32; 16 * 8];
    let mut t: TextTerminal<2, 1> = TextTerminal::new();
    t.write_str("II");
    {
        let mut s = Surface::new(&mut buf, 16, 8, 16, FMT).unwrap();
        t.render_into(&mut s).unwrap();
    }
    assert!(buf.iter().any(|p| *p == ink()), "text was drawn");

    t.clear();
    {
        let mut s = Surface::new(&mut buf, 16, 8, 16, FMT).unwrap();
        t.render_into(&mut s).unwrap();
    }
    assert!(
        buf.iter().all(|p| *p == bgword()),
        "after clear the surface is pure background"
    );
}

#[test]
fn the_cursor_places_the_next_character() {
    let mut buf = vec![0u32; 16 * 8];
    {
        let mut s = Surface::new(&mut buf, 16, 8, 16, FMT).unwrap();
        let mut t: TextTerminal<2, 1> = TextTerminal::new();
        t.set_cursor(1, 0);
        t.write_str("I");
        t.render_into(&mut s).unwrap();
    }
    assert_eq!(
        region(&buf, 16, 8, 8, 0, 0),
        vec![bgword(); 64],
        "the skipped cell stays blank"
    );
    assert_eq!(
        region(&buf, 16, 8, 8, 1, 0),
        expected_cell(glyph('I').unwrap(), ink(), bgword())
    );
}

#[test]
fn a_larger_cell_scales_the_glyph_by_whole_pixels() {
    // A 1-cell terminal on a 16x16 surface: every glyph pixel becomes 2x2.
    let mut buf = vec![0u32; 16 * 16];
    {
        let mut s = Surface::new(&mut buf, 16, 16, 16, FMT).unwrap();
        let mut t: TextTerminal<1, 1> = TextTerminal::new();
        t.write_str("I");
        t.render_into(&mut s).unwrap();
    }

    for gy in 0..8usize {
        for gx in 0..8usize {
            let set = glyph('I').unwrap()[gy] & (1 << gx) != 0;
            for dy in 0..2 {
                for dx in 0..2 {
                    let px = buf[(gy * 2 + dy) * 16 + gx * 2 + dx];
                    let want = if set { ink() } else { bgword() };
                    assert_eq!(px, want, "pixel ({gx},{gy}) sub ({dx},{dy})");
                }
            }
        }
    }
}

#[test]
fn the_grid_area_is_drawn_and_the_margin_and_padding_are_not() {
    // 3 columns of 6 px = 18 px of grid inside a 20 px visible width, with a
    // 22 px stride. Columns 18 and 19 are margin; 20 and 21 are padding.
    const W: usize = 20;
    const STRIDE: usize = 22;
    const H: usize = 10;
    const SENTINEL: u32 = 0xC0DE_C0DE;
    let mut buf = vec![SENTINEL; STRIDE * H];
    {
        let mut s = Surface::new(&mut buf, W, H, STRIDE, FMT).unwrap();
        let mut t: TextTerminal<3, 1> = TextTerminal::new();
        t.write_str("III");
        t.render_into(&mut s).unwrap();
    }
    for y in 0..H {
        for x in 0..W {
            let px = buf[y * STRIDE + x];
            if x < 18 {
                assert_ne!(px, SENTINEL, "grid pixel ({x},{y}) should be drawn");
            } else {
                assert_eq!(px, SENTINEL, "margin pixel ({x},{y}) must be untouched");
            }
        }
        assert_eq!(buf[y * STRIDE + 20], SENTINEL, "padding column 20, row {y}");
        assert_eq!(buf[y * STRIDE + 21], SENTINEL, "padding column 21, row {y}");
    }
}

#[test]
fn a_surface_too_small_for_the_grid_is_refused() {
    // 8 columns cannot fit in 4 pixels: a cell would be 0 px wide, so the
    // renderer refuses instead of drawing a partial grid.
    let mut buf = vec![0u32; 4 * 4];
    {
        let mut s = Surface::new(&mut buf, 4, 4, 4, FMT).unwrap();
        let t: TextTerminal<8, 1> = TextTerminal::new();
        assert_eq!(
            t.render_into(&mut s),
            Err(RenderError::CellTooSmall {
                cell_w: 0,
                cell_h: 4
            })
        );
    }
    // A grid that *does* fit is not refused: 2 columns in 4 px is 2 px each.
    {
        let mut s = Surface::new(&mut buf, 4, 4, 4, FMT).unwrap();
        let t: TextTerminal<2, 1> = TextTerminal::new();
        assert_eq!(t.render_into(&mut s), Ok(()));
    }
}

// ---------------------------------------------------------------------------
// Controls. Without these, "the pixels matched" could be satisfied by a
// renderer that draws nothing meaningful.
// ---------------------------------------------------------------------------

#[test]
fn control_background_only_rendering_fails_the_pixel_assertion() {
    // The scaffold this crate replaces painted each cell's background and
    // never its glyph. Reproduce that output exactly and show that the
    // assertions above reject it.
    let background_only = vec![bgword(); 64];
    for c in ['A', 'I', 'W', '|', '#', '8'] {
        let want = expected_cell(glyph(c).unwrap(), ink(), bgword());
        assert_ne!(
            want, background_only,
            "background-only output must not satisfy {c:?}"
        );
        let got = render::<1, 1>(&c.to_string());
        assert_ne!(
            got, background_only,
            "the renderer must not produce background-only output for {c:?}"
        );
    }
}

#[test]
fn control_a_missing_glyph_is_distinguishable_from_a_space() {
    // If unsupported characters fell through to "draw nothing", the fallback
    // assertion above would be vacuous. The fallback is not blank...
    assert!(FALLBACK_GLYPH.iter().any(|r| *r != 0));
    // ...and neither is the space, which *is* meant to be blank.
    assert!(glyph(' ').unwrap().iter().all(|r| *r == 0));
    assert_ne!(
        render::<1, 1>("\u{2603}"),
        render::<1, 1>(" "),
        "unsupported and whitespace must not render identically"
    );
}

#[test]
fn control_a_shifted_glyph_fails_an_exact_assertion() {
    // The exactness is real: rendering 'I' where 'H' was expected does not
    // pass. This is the assertion that would catch an off-by-one in the cell
    // index or a mis-ordered font table.
    let got = render::<1, 1>("I");
    assert_ne!(got, expected_cell(glyph('H').unwrap(), ink(), bgword()));
    assert_ne!(got, expected_cell(glyph('T').unwrap(), ink(), bgword()));
}

// ===========================================================================
// Phase 2 — the format boundary, awkward geometries, redraw, fragmentation.
// ===========================================================================

/// Render `text` on a `COLS x ROWS` grid into a surface of the given geometry.
fn render_on<const COLS: usize, const ROWS: usize>(
    text: &str,
    width: usize,
    height: usize,
    stride: usize,
    fmt: PixelFormat,
) -> Vec<u32> {
    let mut buf = vec![0u32; stride * height];
    {
        let mut s = Surface::new(&mut buf, width, height, stride, fmt).unwrap();
        let mut t: TextTerminal<COLS, ROWS> = TextTerminal::new();
        t.write_str(text);
        t.render_into(&mut s).unwrap();
    }
    buf
}

/// Every pixel of `text` rendered as a single 8x8 cell on a surface in `fmt`.
fn cell8(text: &str, fmt: PixelFormat) -> Vec<u32> {
    render_on::<1, 1>(text, 8, 8, 8, fmt)
}

/// As [`cell8`], but with an explicit foreground palette index. `set_colors`
/// runs before the write, so the stored cell carries that index.
fn cell8_fg(text: &str, fmt: PixelFormat, fg: u8) -> Vec<u32> {
    let mut buf = vec![0u32; 8 * 8];
    {
        let mut s = Surface::new(&mut buf, 8, 8, 8, fmt).unwrap();
        let mut t: TextTerminal<1, 1> = TextTerminal::new();
        t.set_colors(fg, DEFAULT_BG);
        t.write_str(text);
        t.render_into(&mut s).unwrap();
    }
    buf
}

/// The set glyph bits of `c`, as `(gx, gy)` pairs — the same independent source
/// of truth the other tests use, so no expectation comes from `draw_cell`.
fn bits(c: char) -> Vec<(usize, usize)> {
    let g = glyph(c).unwrap();
    let mut v = Vec::new();
    for (gy, row) in g.iter().enumerate() {
        for gx in 0..8usize {
            if row & (1 << gx) != 0 {
                v.push((gx, gy));
            }
        }
    }
    v
}

#[test]
fn colours_are_packed_in_the_surfaces_own_format() {
    // Pins a defect: `draw_cell` called `palette()`, which is hardcoded to
    // Bgra8888, so a surface declared Bgrx8888 was still filled with Bgra
    // words. The declared format was carried and then ignored by the only code
    // that writes pixels -- on a real framebuffer, a channel swap.
    //
    // Two colours are needed, because they catch different halves of the bug.
    // The default foreground is a grey, so its BGR and RGB words coincide and
    // only the *reserved byte* distinguishes the formats -- that is the half
    // the shipped bug got wrong. A colour with three distinct channels is what
    // actually exercises channel *order*.
    const ALL: [PixelFormat; 3] = [
        PixelFormat::Bgra8888,
        PixelFormat::Bgrx8888,
        PixelFormat::Rgbx8888,
    ];

    // Half one: a grey foreground. Every format's word must appear on every ink
    // pixel, and the reserved byte alone already separates Bgra from the rest.
    let (r, g, b) = PALETTE_RGB[DEFAULT_FG as usize];
    assert_eq!(
        (r, g, b),
        (r, r, r),
        "the premise: the default fg is a grey"
    );
    for fmt in ALL {
        let buf = cell8("A", fmt);
        let ink = palette_for(fmt, DEFAULT_FG);
        assert_eq!(ink, fmt.pack(r, g, b), "the format's own word for {fmt:?}");
        for (gx, gy) in bits('A') {
            assert_eq!(buf[gy * 8 + gx], ink, "({gx},{gy}) in {fmt:?}");
        }
    }
    assert_ne!(
        PixelFormat::Bgra8888.pack(r, g, b),
        PixelFormat::Bgrx8888.pack(r, g, b),
        "grey separates Bgra from Bgrx only by the reserved byte"
    );

    // Half two: a foreground whose channels are all different, so BGR and RGB
    // really do disagree and the three formats are pairwise distinct. Without
    // this, a renderer that swapped R and B would pass the grey half untouched.
    const VIVID: u8 = 3; // classic "brown": (0xAA, 0x55, 0x00)
    let (vr, vg, vb) = PALETTE_RGB[VIVID as usize];
    assert!(
        vr != vg && vg != vb && vr != vb,
        "the premise: {VIVID} has three distinct channels, got ({vr},{vg},{vb})"
    );
    for fmt in ALL {
        let buf = cell8_fg("A", fmt, VIVID);
        let ink = palette_for(fmt, VIVID);
        assert_eq!(
            ink,
            fmt.pack(vr, vg, vb),
            "the format's own word for {fmt:?}"
        );
        for (gx, gy) in bits('A') {
            assert_eq!(buf[gy * 8 + gx], ink, "({gx},{gy}) in {fmt:?}");
        }
    }
    let words: Vec<u32> = ALL.iter().map(|f| f.pack(vr, vg, vb)).collect();
    assert_ne!(
        words[0], words[1],
        "Bgra and Bgrx differ in the reserved byte"
    );
    assert_ne!(words[1], words[2], "Bgrx and Rgbx differ in channel order");
    assert_ne!(words[0], words[2], "and so do Bgra and Rgbx");
}

#[test]
fn control_a_fixed_format_palette_fails_on_a_device_format_surface() {
    // The control for the test above: `palette()` is Bgra8888-only, so using it
    // to predict what a Bgrx8888 surface holds is exactly the mistake that
    // shipped. Both halves are asserted -- the words differ, and the rendered
    // surface follows the format rather than `palette()`.
    let bgra_word = palette(DEFAULT_FG);
    let bgrx_word = palette_for(PixelFormat::Bgrx8888, DEFAULT_FG);
    assert_ne!(bgra_word, bgrx_word, "the two formats must differ");

    let buf = cell8("A", PixelFormat::Bgrx8888);
    assert!(bits('A').contains(&(2, 0)), "'A' has ink at glyph column 2");
    assert_eq!(buf[2], bgrx_word);
    assert_ne!(
        buf[2], bgra_word,
        "an assertion written with palette() fails here"
    );
}

#[test]
fn an_odd_surface_width_leaves_the_remainder_margin_untouched() {
    // 2 columns in 21 px: cell_w = 10, the grid covers 0..20 and column 20 is
    // margin. 1 row in 11 px: cell_h = 11, so there is no vertical margin.
    const SENTINEL: u32 = 0xDEAD_BEEF;
    let mut buf = vec![SENTINEL; 21 * 11];
    {
        let mut s = Surface::new(&mut buf, 21, 11, 21, FMT).unwrap();
        let mut t: TextTerminal<2, 1> = TextTerminal::new();
        t.write_str("AB");
        t.render_into(&mut s).unwrap();
    }
    for y in 0..11 {
        assert_eq!(buf[y * 21 + 20], SENTINEL, "margin column, row {y}");
    }
    // Not vacuous: the grid area was drawn.
    assert_eq!(buf[0], palette(DEFAULT_BG));
}

#[test]
fn an_odd_surface_height_leaves_the_remainder_margin_untouched() {
    // 2 rows in 21 px: cell_h = 10, the grid covers rows 0..20 and row 20 is
    // margin.
    const SENTINEL: u32 = 0xDEAD_BEEF;
    let mut buf = vec![SENTINEL; 8 * 21];
    {
        let mut s = Surface::new(&mut buf, 8, 21, 8, FMT).unwrap();
        let mut t: TextTerminal<1, 2> = TextTerminal::new();
        t.write_str("A");
        t.render_into(&mut s).unwrap();
    }
    for x in 0..8 {
        assert_eq!(buf[20 * 8 + x], SENTINEL, "margin row, column {x}");
    }
    assert_eq!(buf[0], palette(DEFAULT_BG));
}

#[test]
fn non_square_cells_scale_each_axis_independently() {
    // One cell on a 16x8 surface: cell_w = 16 (2x), cell_h = 8 (1x). A shared
    // scale factor would put ink at the wrong rows.
    let buf = render_on::<1, 1>("A", 16, 8, 16, FMT);
    for gy in 0..8usize {
        for gx in 0..8usize {
            let want = if bits('A').contains(&(gx, gy)) {
                ink()
            } else {
                bgword()
            };
            for dx in 0..2usize {
                assert_eq!(buf[gy * 16 + gx * 2 + dx], want, "({gx},{gy}) dx={dx}");
            }
        }
    }
}

#[test]
fn a_cell_narrower_than_the_glyph_samples_without_writing_out_of_bounds() {
    // One cell on a 4x4 surface: cell_w = cell_h = 4, below the 8x8 glyph, so
    // the expansion samples. What matters is that it stays inside the surface
    // and still draws something legible rather than nothing.
    const SENTINEL: u32 = 0xDEAD_BEEF;
    let mut buf = vec![SENTINEL; 4 * 4];
    {
        let mut s = Surface::new(&mut buf, 4, 4, 4, FMT).unwrap();
        let mut t: TextTerminal<1, 1> = TextTerminal::new();
        t.write_str("A");
        t.render_into(&mut s).unwrap();
    }
    assert!(
        buf.iter().any(|&px| px == ink()),
        "some ink survives sampling"
    );
    assert!(
        buf.iter().all(|&px| px == ink() || px == bgword()),
        "every pixel is one of the two cell colours"
    );
    assert!(
        !buf.contains(&SENTINEL),
        "the whole surface is inside the single cell"
    );
}

#[test]
fn rendering_into_a_padded_stride_leaves_the_padding_untouched() {
    // One column of 8 px inside a 12 px stride.
    const STRIDE: usize = 12;
    const SENTINEL: u32 = 0xDEAD_BEEF;
    let mut buf = vec![SENTINEL; STRIDE * 8];
    {
        let mut s = Surface::new(&mut buf, 8, 8, STRIDE, FMT).unwrap();
        let mut t: TextTerminal<1, 1> = TextTerminal::new();
        t.write_str("A");
        t.render_into(&mut s).unwrap();
    }
    for y in 0..8 {
        for x in 8..STRIDE {
            assert_eq!(buf[y * STRIDE + x], SENTINEL, "padding ({x},{y})");
        }
    }
    assert!(buf[0..8].iter().any(|&px| px == ink()), "the row was drawn");
}

#[test]
fn rendering_the_same_grid_twice_is_idempotent() {
    let once = render::<3, 2>("hello");
    let mut buf = vec![0u32; 24 * 16];
    {
        let mut s = Surface::new(&mut buf, 24, 16, 24, FMT).unwrap();
        let mut t: TextTerminal<3, 2> = TextTerminal::new();
        t.write_str("hello");
        t.render_into(&mut s).unwrap();
        t.render_into(&mut s).unwrap();
    }
    assert_eq!(once, buf, "a second render must not change the pixels");
}

#[test]
fn a_narrower_grid_leaves_previous_contents_stale_until_cleared() {
    // `render_into` writes the grid area only (spec 5.4), so a surface reused
    // across renders keeps whatever lay outside the new grid. That is the
    // documented limitation; it is asserted here so a caller cannot be
    // surprised by it, and the remedy is asserted too.
    const W: usize = 26; // 3 columns of 8 px = 24, so columns 24 and 25 are margin
    const H: usize = 8;
    let stale = 0x0011_2233u32; // stand-in for a previous render's pixels

    let mut buf = vec![stale; W * H];
    {
        let mut s = Surface::new(&mut buf, W, H, W, FMT).unwrap();
        let mut t: TextTerminal<3, 1> = TextTerminal::new();
        t.write_str("III");
        t.render_into(&mut s).unwrap();
    }
    for y in 0..H {
        assert_eq!(buf[y * W + 24], stale, "margin column is stale, row {y}");
        assert_eq!(buf[y * W + 25], stale, "margin column is stale, row {y}");
        assert_ne!(buf[y * W], stale, "the grid was drawn, row {y}");
    }

    // Clearing first is what removes it.
    let mut buf2 = vec![stale; W * H];
    {
        let mut s = Surface::new(&mut buf2, W, H, W, FMT).unwrap();
        s.clear(palette(DEFAULT_BG));
        let mut t: TextTerminal<3, 1> = TextTerminal::new();
        t.write_str("III");
        t.render_into(&mut s).unwrap();
    }
    for y in 0..H {
        assert_eq!(
            buf2[y * W + 24],
            palette(DEFAULT_BG),
            "margin cleared, row {y}"
        );
    }
}

#[test]
fn fragmented_writes_produce_the_same_grid_as_one_write() {
    let whole = render::<8, 2>("hello world");
    let mut buf = vec![0u32; 64 * 16];
    {
        let mut s = Surface::new(&mut buf, 64, 16, 64, FMT).unwrap();
        let mut t: TextTerminal<8, 2> = TextTerminal::new();
        for piece in ["hel", "lo ", "wor", "ld"] {
            t.write_str(piece);
        }
        t.render_into(&mut s).unwrap();
    }
    assert_eq!(
        whole, buf,
        "how the bytes were split must not change the pixels"
    );
}

#[test]
fn a_colour_change_mid_line_applies_only_to_later_cells() {
    let mut buf = vec![0u32; 64 * 16];
    {
        let mut s = Surface::new(&mut buf, 64, 16, 64, FMT).unwrap();
        let mut t: TextTerminal<8, 2> = TextTerminal::new();
        t.write_str("AA");
        t.set_colors(1, 0); // red on black
        t.write_str("BB");
        t.render_into(&mut s).unwrap();
    }
    let grey = palette(DEFAULT_FG);
    let red = palette(1);

    // Cells 0 and 1 ('A') keep the default foreground...
    for cell_x in [0usize, 1] {
        let got: Vec<u32> = bits('A')
            .into_iter()
            .map(|(gx, gy)| buf[gy * 64 + cell_x * 8 + gx])
            .collect();
        assert!(!got.is_empty());
        assert!(
            got.iter().all(|&px| px == grey),
            "cell {cell_x} keeps the default fg"
        );
    }
    // ...and cells 2 and 3 ('B') take the new one.
    for cell_x in [2usize, 3] {
        let got: Vec<u32> = bits('B')
            .into_iter()
            .map(|(gx, gy)| buf[gy * 64 + cell_x * 8 + gx])
            .collect();
        assert!(!got.is_empty());
        assert!(
            got.iter().all(|&px| px == red),
            "cell {cell_x} takes the new fg"
        );
    }
}

#[test]
fn control_an_incorrect_scroll_fails_the_row_assertion() {
    // Scrolling is where an off-by-one is easiest to miss: the grid still looks
    // like a grid. Two rows of two columns, then a newline on the last row.
    let mut buf = vec![0u32; 16 * 16];
    let mut t: TextTerminal<2, 2> = TextTerminal::new();
    {
        let mut s = Surface::new(&mut buf, 16, 16, 16, FMT).unwrap();
        t.write_str("ab\ncd\n");
        t.render_into(&mut s).unwrap();
    }

    // Correct post-scroll state: "cd" has moved up to row 0.
    assert_eq!(t.cell(0, 0).unwrap().ch, 'c');
    assert_eq!(t.cell(1, 0).unwrap().ch, 'd');
    assert_eq!(t.cell(0, 1).unwrap().ch, ' ');

    // ...and the pixels agree with the cells.
    let c_ink: Vec<u32> = bits('c')
        .into_iter()
        .map(|(gx, gy)| buf[gy * 16 + gx])
        .collect();
    assert!(!c_ink.is_empty());
    assert!(c_ink.iter().all(|&px| px == ink()));

    // Control: an implementation that did not scroll would leave 'a' on row 0,
    // and this is the assertion that rejects it.
    let a_still_on_top = !bits('a').is_empty()
        && bits('a')
            .into_iter()
            .all(|(gx, gy)| buf[gy * 16 + gx] == ink());
    assert!(
        !a_still_on_top,
        "a non-scrolling implementation would pass this"
    );
}

#[test]
fn the_smallest_surface_that_fits_a_cell_is_a_single_pixel() {
    // 1x1 px with a 1x1 grid gives cell_w = cell_h = 1 -- the smallest geometry
    // the renderer accepts. Sampling a glyph into a 1-px cell is the degenerate
    // end of the scaling rule: `x1 = px + (gx+1)*1/8` is 1 only when gx == 7,
    // and likewise for y, so the one pixel is glyph bit (7, 7).
    let mut buf = vec![0u32; 1];
    let mut t: TextTerminal<1, 1> = TextTerminal::new();
    t.write_str("A");
    {
        let mut s = Surface::new(&mut buf, 1, 1, 1, FMT).unwrap();
        t.render_into(&mut s).unwrap();
    }
    let a = glyph('A').unwrap();
    let expected = if a[7] & (1 << 7) != 0 {
        ink()
    } else {
        bgword()
    };
    assert_eq!(buf[0], expected, "only glyph bit (7,7) is sampled");

    // One column more does not fit: cell_w would be 0 and the render is refused
    // rather than drawn half-width.
    let mut tiny = vec![0u32; 1];
    {
        let mut s = Surface::new(&mut tiny, 1, 1, 1, FMT).unwrap();
        let two: TextTerminal<2, 1> = TextTerminal::new();
        assert_eq!(
            two.render_into(&mut s),
            Err(RenderError::CellTooSmall {
                cell_w: 0,
                cell_h: 1
            })
        );
    }
}

#[test]
fn a_byte_widened_to_a_char_above_ascii_draws_the_fallback() {
    // The kernel adapter stores one *byte* per cell and widens it with
    // `cell.ch as char`, so any byte >= 0x80 becomes a Latin-1 codepoint. This
    // font covers only U+0020..=U+007E, so every such character must draw as
    // the fallback box -- visible and identical, not silently blank.
    for byte in [0x80u8, 0xA9, 0xFF] {
        let c = byte as char;
        assert!(glyph(c).is_none(), "{byte:#04x} must have no glyph here");
        let buf = render::<1, 1>(&c.to_string());
        assert_eq!(
            buf,
            expected_cell(&FALLBACK_GLYPH, ink(), bgword()),
            "{byte:#04x} widened to {c:?}"
        );
    }
}

#[test]
fn an_escape_byte_is_stored_verbatim_and_never_interpreted() {
    // This crate deliberately does not parse escape sequences: the platform's
    // terminal owns that parser (see the crate docs and
    // `docs/WORKBUDDY_TEXT_RENDER_20261005.md` §1). So a raw ESC is just
    // another character -- it takes a cell and draws the fallback. If a future
    // revision starts clearing the screen here, escape parsing has leaked into
    // the renderer and this test says so.
    let buf = render::<4, 1>("\u{1b}[2J");
    let stride = 32;
    assert_eq!(
        region(&buf, stride, 8, 8, 0, 0),
        expected_cell(&FALLBACK_GLYPH, ink(), bgword()),
        "ESC drew as the fallback in cell 0"
    );
    for (cell_x, ch) in [(1usize, '['), (2, '2'), (3, 'J')] {
        assert_eq!(
            region(&buf, stride, 8, 8, cell_x, 0),
            expected_cell(glyph(ch).unwrap(), ink(), bgword()),
            "cell {cell_x} holds {ch:?} as an ordinary glyph"
        );
    }
}

#[test]
fn control_a_stride_crossing_write_would_corrupt_the_padding() {
    // The negative control for the padding rule, at the renderer level: 8
    // visible columns in a 12-word stride, with every padding word seeded.
    // `an_odd_surface_width_...` and `rendering_into_a_padded_stride_...` assert
    // the padding survives; this shows what a renderer that wrote a full
    // `stride`-wide row would leave behind, so those assertions have teeth.
    const SENTINEL: u32 = 0xDEAD_BEEF;
    const STRIDE: usize = 12;
    let mut buf = vec![SENTINEL; STRIDE * 8];
    {
        let mut s = Surface::new(&mut buf, 8, 8, STRIDE, FMT).unwrap();
        let mut t: TextTerminal<1, 1> = TextTerminal::new();
        t.write_str("A");
        t.render_into(&mut s).unwrap();
    }
    // The visible window really was drawn...
    assert_eq!(buf[0], bgword());
    assert!(buf[..8].iter().any(|p| *p == ink()));
    // ...and every padding word is still the sentinel.
    for y in 0..8 {
        for x in 8..STRIDE {
            assert_eq!(buf[y * STRIDE + x], SENTINEL, "padding ({x},{y})");
        }
    }

    // Control: one extra word per row is enough to be caught by the loop above.
    let mut corrupted = buf.clone();
    for y in 0..8 {
        corrupted[y * STRIDE + 8] = bgword();
    }
    assert!(
        corrupted.chunks(STRIDE).any(|row| row[8] != SENTINEL),
        "a stride-crossing write is detectable"
    );
    assert_ne!(SENTINEL, bgword());
}
