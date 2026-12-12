//! The kernel-facing adapter: descriptor geometry and format in, pixels out.
//!
//! The oracle for the GOP formats is the graphics backend's own arithmetic,
//! written out longhand here rather than reached for through
//! `PixelFormat::pack`. `tests/surface.rs` does the same thing one level down;
//! the reason is the same — an oracle that calls the code under test confirms a
//! mistake in that code.

use aios_text_render::{
    blit, cell_size, draw_grid, glyph, render_grid, AdapterError, Cell, PixelFormat, Source,
    Surface, SurfaceError, Target, TextTerminal, DEFAULT_BG, DEFAULT_FG,
};

/// The graphics backend's `Color::to_pixel_val`, `PixelFormat::Bgr` arm.
fn backend_bgr(r: u8, g: u8, b: u8) -> u32 {
    (b as u32) | ((g as u32) << 8) | ((r as u32) << 16)
}

/// The graphics backend's `Color::to_pixel_val`, `PixelFormat::Rgb` arm.
fn backend_rgb(r: u8, g: u8, b: u8) -> u32 {
    (r as u32) | ((g as u32) << 8) | ((b as u32) << 16)
}

/// The classic VGA "brown", whose three channels are all different — the only
/// kind of colour that can tell BGR from RGB apart.
const VIVID: (u8, u8, u8) = (0xAA, 0x55, 0x00);

fn one_cell(text: &str, fg: u8) -> Vec<Cell> {
    text.chars()
        .map(|ch| Cell {
            ch,
            fg,
            bg: DEFAULT_BG,
            bold: false,
        })
        .collect()
}

// ---------------------------------------------------------------------------
// The GOP mapping
// ---------------------------------------------------------------------------

#[test]
fn the_gop_mapping_is_the_backends_enum_not_a_lookalike() {
    // Both enums say "BGR" and "RGB" while being different types. If the
    // mapping is ever crossed, this is the test that says so.
    assert_eq!(PixelFormat::GOP_BGR, PixelFormat::Bgrx8888);
    assert_eq!(PixelFormat::GOP_RGB, PixelFormat::Rgbx8888);
    assert_ne!(
        PixelFormat::GOP_BGR,
        PixelFormat::GOP_RGB,
        "the two GOP modes are not interchangeable"
    );

    let (r, g, b) = VIVID;
    assert_eq!(PixelFormat::GOP_BGR.pack(r, g, b), backend_bgr(r, g, b));
    assert_eq!(PixelFormat::GOP_RGB.pack(r, g, b), backend_rgb(r, g, b));
    // Control: the backend's own two arms disagree for this colour, so the
    // assertions above are not two spellings of one value.
    assert_ne!(backend_bgr(r, g, b), backend_rgb(r, g, b));
}

#[test]
fn a_bgr_target_is_filled_with_the_backends_bgr_words() {
    // A 2x1 grid in a 16x8 target: cell 0 holds a vivid glyph, cell 1 is blank.
    let (r, g, b) = VIVID;
    let cells = one_cell("A ", 3); // palette 3 is (0xAA,0x55,0x00)
    let target = Target::gop_bgr(16, 8, 16);
    let mut buf = vec![0u32; 16 * 8];
    render_grid(&mut buf, target, &cells, 2, 1).unwrap();

    let ink = backend_bgr(r, g, b);
    let bg = backend_bgr(0, 0, 0);
    let a = glyph('A').unwrap();
    let mut ink_count = 0;
    for gy in 0..8 {
        for gx in 0..8 {
            let expect = if a[gy] & (1 << gx) != 0 {
                ink_count += 1;
                ink
            } else {
                bg
            };
            assert_eq!(buf[gy * 16 + gx], expect, "cell 0 at ({gx},{gy})");
        }
    }
    assert!(ink_count > 0, "the glyph really was drawn");
    // The blank second cell is pure background in the same format.
    for gy in 0..8 {
        for gx in 8..16 {
            assert_eq!(buf[gy * 16 + gx], bg, "cell 1 at ({gx},{gy})");
        }
    }
}

#[test]
fn control_the_rgb_target_swaps_r_and_b_against_the_bgr_one() {
    // The negative control for the test above. A renderer that ignored
    // `target.format` and always wrote one format would produce identical
    // buffers for the two targets -- and the two must differ, because the
    // backend's two arms differ.
    let (r, g, b) = VIVID;
    let cells = one_cell("A ", 3);

    let mut bgr = vec![0u32; 16 * 8];
    render_grid(&mut bgr, Target::gop_bgr(16, 8, 16), &cells, 2, 1).unwrap();
    let mut rgb = vec![0u32; 16 * 8];
    render_grid(&mut rgb, Target::gop_rgb(16, 8, 16), &cells, 2, 1).unwrap();

    assert_eq!(bgr[0], backend_bgr(0, 0, 0));
    assert_eq!(rgb[0], backend_rgb(0, 0, 0));
    assert_ne!(bgr, rgb, "a format-blind renderer would make these equal");

    // And the swap is specifically R<->B: find an ink pixel and compare.
    let a = glyph('A').unwrap();
    let (gx, gy) = (0..8)
        .flat_map(|gy| (0..8).map(move |gx| (gx, gy)))
        .find(|&(gx, gy)| a[gy] & (1 << gx) != 0)
        .expect("'A' has ink");
    assert_eq!(bgr[gy * 16 + gx], backend_bgr(r, g, b));
    assert_eq!(rgb[gy * 16 + gx], backend_rgb(r, g, b));
    assert_eq!(
        (bgr[gy * 16 + gx] >> 16) & 0xFF,
        r as u32,
        "the BGR word carries R in bits 16..24"
    );
    assert_eq!(
        (rgb[gy * 16 + gx] >> 16) & 0xFF,
        b as u32,
        "the RGB word carries B there instead"
    );
}

// ---------------------------------------------------------------------------
// Descriptor geometry
// ---------------------------------------------------------------------------

#[test]
fn a_padded_stride_target_never_writes_the_padding() {
    // A descriptor whose stride has alignment padding: 8 visible in a 12-word
    // scanline. The padding is seeded and must survive.
    const SENTINEL: u32 = 0xDEAD_BEEF;
    const STRIDE: usize = 12;
    let cells = one_cell("A", DEFAULT_FG);
    let mut buf = vec![SENTINEL; STRIDE * 8];
    render_grid(&mut buf, Target::gop_bgr(8, 8, STRIDE), &cells, 1, 1).unwrap();

    assert_ne!(buf[0], SENTINEL, "the visible window was drawn");
    for y in 0..8 {
        for x in 8..STRIDE {
            assert_eq!(buf[y * STRIDE + x], SENTINEL, "padding ({x},{y})");
        }
    }
}

#[test]
fn a_descriptor_with_a_narrow_stride_is_refused_with_the_surface_error() {
    // `stride < width` is a descriptor the backend's own `validate` rejects
    // too; the adapter must not paper over it.
    let cells = one_cell("A", DEFAULT_FG);
    let mut buf = vec![0u32; 8 * 8];
    assert_eq!(
        render_grid(&mut buf, Target::gop_bgr(8, 8, 4), &cells, 1, 1),
        Err(AdapterError::Surface(SurfaceError::StrideTooSmall {
            stride: 4,
            width: 8
        }))
    );
}

#[test]
fn a_buffer_too_short_for_the_descriptor_is_refused() {
    let cells = one_cell("A", DEFAULT_FG);
    // 8x8 visible, stride 8 -> needs 64 words; give 63.
    let mut buf = vec![0u32; 63];
    assert_eq!(
        render_grid(&mut buf, Target::gop_bgr(8, 8, 8), &cells, 1, 1),
        Err(AdapterError::Surface(SurfaceError::BufferTooShort {
            need: 64,
            got: 63
        }))
    );
}

#[test]
fn a_cell_slice_shorter_than_the_grid_is_refused() {
    let mut buf = vec![0u32; 32 * 16];
    let cells = one_cell("AB", DEFAULT_FG); // 2 cells
    assert_eq!(
        render_grid(&mut buf, Target::gop_bgr(32, 16, 32), &cells, 3, 1),
        Err(AdapterError::GridTooShort { need: 3, got: 2 })
    );
}

#[test]
fn cell_size_names_the_drawn_region_and_the_remainder_margin() {
    // 2 columns in 21 px: cell_w = 10, so the grid covers 0..20 and column 20
    // is margin. 1 row in 11 px: cell_h = 11, no vertical margin.
    let mut buf = vec![0u32; 21 * 11];
    let s = Surface::new(&mut buf, 21, 11, 21, PixelFormat::GOP_BGR).unwrap();
    assert_eq!(cell_size(&s, 2, 1), Ok((10, 11)));

    // A grid too fine for the surface is refused rather than drawn at a scale
    // the caller did not ask for.
    assert_eq!(
        cell_size(&s, 22, 1),
        Err(aios_text_render::RenderError::CellTooSmall {
            cell_w: 0,
            cell_h: 11
        })
    );
    // ...and an empty grid is refused too, not treated as "nothing to draw".
    assert_eq!(
        cell_size(&s, 0, 1),
        Err(aios_text_render::RenderError::CellTooSmall {
            cell_w: 0,
            cell_h: 0
        })
    );
}

#[test]
fn draw_grid_and_render_into_produce_the_same_pixels() {
    // `render_grid` is the descriptor-driven path; `TextTerminal::render_into`
    // is the owned-grid path. They must agree, or a caller choosing between
    // them gets different output for the same grid.
    const COLS: usize = 4;
    const ROWS: usize = 2;
    let target = Target::gop_bgr(COLS * 8, ROWS * 8, COLS * 8);

    let mut term: TextTerminal<COLS, ROWS> = TextTerminal::new();
    term.set_colors(3, 0);
    term.write_str("AI\nOS");

    let mut via_terminal = vec![0u32; COLS * 8 * ROWS * 8];
    {
        let mut s = Surface::new(
            &mut via_terminal,
            target.width,
            target.height,
            target.stride,
            target.format,
        )
        .unwrap();
        term.render_into(&mut s).unwrap();
    }

    let flat: Vec<Cell> = term.cells().iter().flatten().copied().collect();
    let mut via_adapter = vec![0u32; COLS * 8 * ROWS * 8];
    render_grid(&mut via_adapter, target, &flat, COLS, ROWS).unwrap();

    assert_eq!(via_adapter, via_terminal);
    assert!(via_adapter.iter().any(|p| *p != 0), "and it is not blank");
}

#[test]
fn draw_grid_into_an_existing_surface_matches_render_grid() {
    // The composition path: a caller that already owns a surface (to draw a
    // border, say) uses `draw_grid` and must get the same grid pixels.
    let target = Target::gop_rgb(16, 8, 16);
    let cells = one_cell("A ", 3);

    let mut a = vec![0u32; 16 * 8];
    render_grid(&mut a, target, &cells, 2, 1).unwrap();

    let mut b = vec![0u32; 16 * 8];
    {
        let mut s = Surface::new(&mut b, 16, 8, 16, target.format).unwrap();
        draw_grid(&mut s, &cells, 2, 1).unwrap();
    }
    assert_eq!(a, b);
}

// ---------------------------------------------------------------------------
// blit — the format-converting copy
// ---------------------------------------------------------------------------

#[test]
fn blit_between_identical_formats_is_a_word_for_word_copy() {
    let target = Target::gop_bgr(16, 8, 16);
    let src_words: Vec<u32> = (0..8 * 8).map(|i| 0x0010_0000 + i as u32).collect();
    let src = Source::new(&src_words, 8, 8, 8, PixelFormat::GOP_BGR);

    let mut dst = vec![0u32; 16 * 8];
    let n = blit(&mut dst, target, 0, 0, &src).unwrap();
    assert_eq!(n, 64, "every source pixel landed");
    for y in 0..8 {
        for x in 0..8 {
            assert_eq!(dst[y * 16 + x], src_words[y * 8 + x], "({x},{y})");
        }
    }
    // Nothing outside the copied region.
    for y in 0..8 {
        for x in 8..16 {
            assert_eq!(dst[y * 16 + x], 0, "({x},{y}) outside the copy");
        }
    }
}

#[test]
fn blit_converts_and_re_derives_the_fourth_byte() {
    // The case the live demo has: an offscreen buffer in `Bgra8888` copied into
    // a GOP-format device. Colour must be preserved and the alpha byte must not
    // leak into the reserved byte.
    let (r, g, b) = VIVID;
    let src_word = PixelFormat::Bgra8888.pack(r, g, b);
    assert_eq!(src_word >> 24, 0xFF, "the source really is opaque-alpha");

    let src_words = [src_word];
    let src = Source::new(&src_words, 1, 1, 1, PixelFormat::Bgra8888);
    let mut dst = vec![0u32; 1];
    let n = blit(&mut dst, Target::gop_bgr(1, 1, 1), 0, 0, &src).unwrap();
    assert_eq!(n, 1);
    assert_eq!(dst[0], backend_bgr(r, g, b));
    assert_eq!(dst[0] >> 24, 0x00, "the reserved byte was re-derived");
}

#[test]
fn control_a_blit_without_conversion_leaks_alpha_and_swaps_channels() {
    // The negative control for the test above, and the reason `blit` converts:
    // copying the raw word is what a fixed-format offscreen buffer does today.
    let (r, g, b) = VIVID;
    let raw = PixelFormat::Bgra8888.pack(r, g, b);

    // Raw copy into a BGR device: channels happen to agree, but the fourth byte
    // does not -- the source's alpha survives into a reserved byte.
    assert_eq!(
        raw & 0x00FF_FFFF,
        backend_bgr(r, g, b),
        "BGR channels agree"
    );
    assert_ne!(
        raw >> 24,
        backend_bgr(r, g, b) >> 24,
        "so only the fourth byte differs"
    );

    // Raw copy into an RGB device: R and B are swapped outright.
    let converted = PixelFormat::Bgra8888.convert(raw, PixelFormat::GOP_RGB);
    assert_eq!(converted, backend_rgb(r, g, b));
    assert_ne!(
        raw, converted,
        "a raw copy into an RGB device would be wrong"
    );
    assert_eq!(
        (raw >> 16) & 0xFF,
        r as u32,
        "the raw word puts R in bits 16..24..."
    );
    assert_eq!(
        (converted >> 16) & 0xFF,
        b as u32,
        "...where an RGB device expects B"
    );
}

#[test]
fn blit_clips_at_the_target_edge_and_reports_how_much_it_wrote() {
    let target = Target::gop_bgr(8, 8, 8);
    let src_words = vec![0x00FF_FFFFu32; 8 * 8];
    let src = Source::new(&src_words, 8, 8, 8, PixelFormat::GOP_BGR);
    let mut dst = vec![0u32; 8 * 8];

    // 4 columns of room: 4 x 8 = 32 pixels land, the rest is clipped away.
    let n = blit(&mut dst, target, 4, 0, &src).unwrap();
    assert_eq!(n, 32);
    for y in 0..8 {
        for x in 0..4 {
            assert_eq!(dst[y * 8 + x], 0, "({x},{y}) left of the destination");
        }
        for x in 4..8 {
            assert_eq!(dst[y * 8 + x], 0x00FF_FFFF, "({x},{y}) inside it");
        }
    }

    // Entirely off the target: nothing written, and it says so.
    let mut dst2 = vec![0u32; 8 * 8];
    assert_eq!(blit(&mut dst2, target, 8, 0, &src).unwrap(), 0);
    assert!(dst2.iter().all(|p| *p == 0));
}

#[test]
fn blit_refuses_a_source_too_short_for_the_region_it_claims() {
    let src_words = vec![0u32; 10]; // claims 8x8 = 64
    let src = Source::new(&src_words, 8, 8, 8, PixelFormat::GOP_BGR);
    let mut dst = vec![0u32; 8 * 8];
    assert_eq!(
        blit(&mut dst, Target::gop_bgr(8, 8, 8), 0, 0, &src),
        Err(AdapterError::GridTooShort { need: 64, got: 10 })
    );
}
