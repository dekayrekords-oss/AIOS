//! The surface contract: dimensions, stride, length, format, clipping and
//! refusal. Every assertion here is about the *boundary* of a write, because
//! that is the failure a later pixel read cannot detect.

use aios_text_render::{required_len, PixelFormat, Surface, SurfaceError};

const SENTINEL: u32 = 0xDEAD_BEEF;
const FMT: PixelFormat = PixelFormat::Bgra8888;

#[test]
fn a_valid_geometry_is_accepted_and_reported_back() {
    let mut buf = [0u32; 6 * 4];
    let s = Surface::new(&mut buf, 6, 4, 6, FMT).unwrap();
    assert_eq!(s.width(), 6);
    assert_eq!(s.height(), 4);
    assert_eq!(s.stride(), 6);
    assert_eq!(s.format(), FMT);
    assert_eq!(s.buffer_len(), 24);
}

#[test]
fn zero_dimensions_are_refused() {
    let mut buf = [0u32; 4];
    assert_eq!(
        Surface::new(&mut buf, 0, 2, 0, FMT).err(),
        Some(SurfaceError::ZeroWidth)
    );
    assert_eq!(
        Surface::new(&mut buf, 2, 0, 2, FMT).err(),
        Some(SurfaceError::ZeroHeight)
    );
}

#[test]
fn a_stride_narrower_than_the_width_is_refused() {
    let mut buf = [0u32; 64];
    assert_eq!(
        Surface::new(&mut buf, 8, 4, 7, FMT).err(),
        Some(SurfaceError::StrideTooSmall {
            stride: 7,
            width: 8
        })
    );
}

#[test]
fn a_short_buffer_is_refused_with_both_numbers() {
    let mut buf = [0u32; 7];
    // 4 columns x 2 rows needs 8 pixels; only 7 were offered.
    assert_eq!(
        Surface::new(&mut buf, 4, 2, 4, FMT).err(),
        Some(SurfaceError::BufferTooShort { need: 8, got: 7 })
    );
    // Exactly enough is accepted -- the boundary is inclusive.
    let mut buf = [0u32; 8];
    assert!(Surface::new(&mut buf, 4, 2, 4, FMT).is_ok());
}

#[test]
fn an_absurd_geometry_overflows_rather_than_wrapping() {
    // stride * height does not fit in usize.
    assert_eq!(
        required_len(usize::MAX, 2),
        Err(SurfaceError::Overflow {
            stride: 2,
            height: usize::MAX
        })
    );
    let mut empty: [u32; 0] = [];
    assert_eq!(
        Surface::new(&mut empty, 2, usize::MAX, 2, FMT).err(),
        Some(SurfaceError::Overflow {
            stride: 2,
            height: usize::MAX
        })
    );
}

#[test]
fn writes_are_clipped_to_the_window() {
    let mut buf = [0u32; 4 * 2];
    {
        let mut s = Surface::new(&mut buf, 4, 2, 4, FMT).unwrap();

        assert!(s.set_pixel(0, 0, 1));
        assert!(s.set_pixel(3, 1, 2));
        // Outside on every side: refused, and nothing written.
        assert!(!s.set_pixel(4, 0, 9));
        assert!(!s.set_pixel(0, 2, 9));
        assert!(!s.set_pixel(usize::MAX, usize::MAX, 9));

        assert_eq!(s.pixel(0, 0), Some(1));
        assert_eq!(s.pixel(3, 1), Some(2));
        assert_eq!(s.pixel(4, 0), None);
    }
    assert_eq!(buf, [1, 0, 0, 0, 0, 0, 0, 2]);
}

#[test]
fn a_rectangle_that_hangs_off_the_edge_is_clipped_not_truncated() {
    let mut buf = [0u32; 4 * 3];
    {
        let mut s = Surface::new(&mut buf, 4, 3, 4, FMT).unwrap();
        // Start inside, run far past both edges.
        s.fill_rect(2, 1, 1000, 1000, 7);
    }
    assert_eq!(
        buf,
        [
            0, 0, 0, 0, // row 0 untouched
            0, 0, 7, 7, // row 1: columns 2..4
            0, 0, 7, 7, // row 2: columns 2..4
        ]
    );

    {
        let mut s = Surface::new(&mut buf, 4, 3, 4, FMT).unwrap();
        // A rectangle entirely outside writes nothing at all.
        s.fill_rect(10, 10, 5, 5, 9);
        s.fill_rect(0, 0, 0, 5, 9); // zero width
        s.fill_rect(0, 0, 5, 0, 9); // zero height
    }
    assert!(buf.iter().all(|p| *p == 0 || *p == 7));
}

#[test]
fn padded_stride_is_never_written() {
    // 3 visible columns, stride 5: two padding words per row.
    let mut buf = [SENTINEL; 5 * 2];
    {
        let mut s = Surface::new(&mut buf, 3, 2, 5, FMT).unwrap();
        s.clear(0x1111_1111);
        s.set_pixel(2, 1, 0x2222_2222);
    }
    assert_eq!(
        buf,
        [
            0x1111_1111,
            0x1111_1111,
            0x1111_1111,
            SENTINEL,
            SENTINEL, // row 0
            0x1111_1111,
            0x1111_1111,
            0x2222_2222,
            SENTINEL,
            SENTINEL, // row 1
        ]
    );
}

#[test]
fn memory_around_the_surface_is_untouched() {
    // The buffer is a window into a larger allocation with sentinels on both
    // sides. A write that ran past `stride * height` would show up here even
    // though every in-window pixel still looked right.
    const W: usize = 3;
    const H: usize = 2;
    const STRIDE: usize = 4;
    const PAD: usize = 5;
    let need = STRIDE * H;

    let mut backing = vec![SENTINEL; PAD + need + PAD];
    {
        let (_, rest) = backing.split_at_mut(PAD);
        let (window, _) = rest.split_at_mut(need);
        let mut s = Surface::new(window, W, H, STRIDE, FMT).unwrap();
        s.clear(0x0BAD_F00D);
        s.fill_rect(0, 0, 1000, 1000, 0x0BAD_F00D); // deliberately oversize
        s.set_pixel(W, H, 0x0BAD_F00D); // deliberately out of range
    }
    assert!(
        backing[..PAD].iter().all(|p| *p == SENTINEL),
        "memory before the surface was written"
    );
    assert!(
        backing[PAD + need..].iter().all(|p| *p == SENTINEL),
        "memory after the surface was written"
    );
    // Inside the window every visible pixel took the fill colour; the padding
    // word of each row did not.
    for y in 0..H {
        for x in 0..W {
            assert_eq!(
                backing[PAD + y * STRIDE + x],
                0x0BAD_F00D,
                "visible pixel ({x},{y})"
            );
        }
        assert_eq!(
            backing[PAD + y * STRIDE + W],
            SENTINEL,
            "padding pixel in row {y}"
        );
    }
}

#[test]
fn the_pixel_format_round_trips_and_is_channel_correct() {
    assert_eq!(FMT.bytes_per_pixel(), 4);
    // BGRA8888, little-endian 0xAARRGGBB: red is the high colour byte.
    assert_eq!(FMT.pack(0xAA, 0x00, 0x00), 0xFFAA_0000);
    assert_eq!(FMT.pack(0x00, 0x00, 0xAA), 0xFF00_00AA);
    assert_eq!(FMT.unpack(FMT.pack(1, 2, 3)), (1, 2, 3, 0xFF));
    assert_eq!(FMT.unpack(0xFF00_0000), (0, 0, 0, 0xFF));
}

// ---------------------------------------------------------------------------
// The format boundary with the graphics backend.
//
// The backend (kernel/src/graphics/framebuffer.rs) reports UEFI GOP
// PixelFormat::{Rgb, Bgr} and computes its own pixel words in
// Color::to_pixel_val. These tests assert the arithmetic *by hand*, in the
// backend's terms, rather than by calling this crate's own pack -- otherwise a
// mistake in pack would be confirmed by pack.
// ---------------------------------------------------------------------------

#[test]
fn the_three_formats_differ_only_in_channel_order_and_the_fourth_byte() {
    let (r, g, b) = (0x11u8, 0x22u8, 0x33u8);
    // Written out longhand from the documented byte orders, low byte first.
    assert_eq!(PixelFormat::Bgra8888.pack(r, g, b), 0xFF11_2233);
    assert_eq!(PixelFormat::Bgrx8888.pack(r, g, b), 0x0011_2233);
    assert_eq!(PixelFormat::Rgbx8888.pack(r, g, b), 0x0033_2211);
    // The fourth byte is a property of the format, not a constant in pack.
    assert_eq!(PixelFormat::Bgra8888.reserved_byte(), 0xFF);
    assert_eq!(PixelFormat::Bgrx8888.reserved_byte(), 0x00);
    assert_eq!(PixelFormat::Rgbx8888.reserved_byte(), 0x00);
}

#[test]
fn bgrx_is_the_backends_bgr_arithmetic_exactly() {
    // The backend's Bgr arm is `b | g<<8 | r<<16`, with byte 3 reserved (0).
    for &(r, g, b) in &[(0u8, 0u8, 0u8), (0xFF, 0, 0), (0, 0xFF, 0), (0, 0, 0xFF)] {
        let backend = (b as u32) | ((g as u32) << 8) | ((r as u32) << 16);
        assert_eq!(PixelFormat::Bgrx8888.pack(r, g, b), backend);
    }
    assert_eq!(PixelFormat::Bgrx8888.pack(0xFF, 0, 0), 0x00FF_0000);
}

#[test]
fn rgbx_is_the_backends_rgb_arithmetic_exactly() {
    // The backend's Rgb arm is `r | g<<8 | b<<16`, with byte 3 reserved (0).
    for &(r, g, b) in &[(0u8, 0u8, 0u8), (0xFF, 0, 0), (0, 0xFF, 0), (0, 0, 0xFF)] {
        let backend = (r as u32) | ((g as u32) << 8) | ((b as u32) << 16);
        assert_eq!(PixelFormat::Rgbx8888.pack(r, g, b), backend);
    }
    assert_eq!(PixelFormat::Rgbx8888.pack(0xFF, 0, 0), 0x0000_00FF);
}

#[test]
fn control_the_channel_swap_is_visible_in_the_word() {
    // If Rgbx8888 were secretly Bgrx8888 (or vice versa) the two words would be
    // equal for every colour, and every "matches the backend" assertion above
    // would still pass on a swapped implementation. Pure red is the colour that
    // separates them: the difference must be real and large.
    let red_bgrx = PixelFormat::Bgrx8888.pack(0xFF, 0x00, 0x00);
    let red_rgbx = PixelFormat::Rgbx8888.pack(0xFF, 0x00, 0x00);
    assert_ne!(red_bgrx, red_rgbx);
    assert_eq!(red_bgrx, 0x00FF_0000);
    assert_eq!(red_rgbx, 0x0000_00FF);
    // And the swap really is a channel swap: feeding Rgbx the same channels in
    // the other order must reproduce Bgrx's word for the original order.
    assert_eq!(
        PixelFormat::Rgbx8888.pack(0xFF, 0x00, 0x00),
        PixelFormat::Bgrx8888.pack(0x00, 0x00, 0xFF)
    );
}

#[test]
fn converting_across_the_boundary_preserves_colour_and_re_derives_the_fourth_byte() {
    let (r, g, b) = (0x12u8, 0x34u8, 0x56u8);
    // Colour survives a round trip through every format.
    for from in [
        PixelFormat::Bgra8888,
        PixelFormat::Bgrx8888,
        PixelFormat::Rgbx8888,
    ] {
        for to in [
            PixelFormat::Bgra8888,
            PixelFormat::Bgrx8888,
            PixelFormat::Rgbx8888,
        ] {
            let px = from.pack(r, g, b);
            // `convert` is a method on the *source* format: it must be told
            // which format the word it is reading was written in. Calling it on
            // `to` instead would reinterpret the word and swap R and B for the
            // Bgrx/Rgbx pair -- which is exactly the failure this asserts
            // against.
            assert_eq!(
                to.unpack(from.convert(px, to)),
                (r, g, b, to.reserved_byte())
            );
        }
    }
    // Alpha does not leak into a reserved byte.
    let with_alpha = PixelFormat::Bgra8888.pack(r, g, b);
    assert_eq!(with_alpha >> 24, 0xFF);
    assert_eq!(
        PixelFormat::Bgra8888.convert(with_alpha, PixelFormat::Bgrx8888),
        PixelFormat::Bgrx8888.pack(r, g, b)
    );
    assert_eq!(
        PixelFormat::Bgra8888.convert(with_alpha, PixelFormat::Bgrx8888) >> 24,
        0x00
    );
}

#[test]
fn a_row_exposes_the_visible_pixels_and_never_the_padding() {
    let mut buf = [SENTINEL; 6 * 3];
    {
        let mut s = Surface::new(&mut buf, 4, 3, 6, PixelFormat::Bgrx8888).unwrap();
        s.fill_rect(0, 0, 4, 3, 0x00AA_BBCC);
        // Rows are 4 visible pixels followed by 2 padding pixels.
        for y in 0..3 {
            let row = s.row(y).unwrap();
            assert_eq!(row.len(), 4);
            assert!(row.iter().all(|&px| px == 0x00AA_BBCC));
        }
        assert!(s.row(3).is_none());
    }
    // The padding the row slice did not expose is still the sentinel.
    for y in 0..3 {
        assert_eq!(buf[y * 6 + 4], SENTINEL);
        assert_eq!(buf[y * 6 + 5], SENTINEL);
    }
}

#[test]
fn words_exposes_the_whole_buffer_including_padding() {
    let mut buf = [SENTINEL; 6 * 2];
    {
        let mut s = Surface::new(&mut buf, 4, 2, 6, PixelFormat::Bgra8888).unwrap();
        s.fill_rect(0, 0, 4, 2, 0xFF00_00FF);
        // `words` is for a device whose stride matches, so it must be the whole
        // buffer -- padding included -- and not a clipped view.
        assert_eq!(s.words().len(), 12);
        assert_eq!(s.words()[0], 0xFF00_00FF);
        assert_eq!(s.words()[5], SENTINEL);
    }
}
