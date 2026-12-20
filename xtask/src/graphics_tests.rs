//! Host tests for the framebuffer descriptor, validation arithmetic,
//! and surface contract primitives.
//!
//! Compiles `kernel/src/graphics/framebuffer.rs`, `kernel/src/graphics/surface.rs`,
//! and `kernel/src/graphics/fallback.rs` directly on the host to verify bounds
//! checks, overflow protection, raster operations, and the acquire-miss policy
//! without needing QEMU.

#![cfg(test)]
#![allow(dead_code)]

#[path = "../../kernel/src/graphics/framebuffer.rs"]
pub mod framebuffer;

#[path = "../../kernel/src/graphics/surface.rs"]
pub mod surface;

#[path = "../../kernel/src/graphics/viewport.rs"]
pub mod viewport;

#[path = "../../kernel/src/graphics/fallback.rs"]
pub mod fallback;

use framebuffer::{FramebufferDescriptor, FramebufferError, PixelFormat};
use surface::{Color, FramebufferSurface, SubRect};
use viewport::{DamageTracker, GridMargins, PresentationStats, Viewport, ViewportError};

#[test]
fn test_valid_descriptor_passes_validation() {
    // Typical OVMF 1024x768 32bpp BGR framebuffer
    let desc = FramebufferDescriptor::new(
        1024,
        768,
        1024,
        PixelFormat::Bgr,
        0x8000_0000,
        1024 * 768 * 4,
    );
    assert_eq!(desc.validate(), Ok(()));
    assert_eq!(desc.bytes_per_pixel(), 4);
    assert_eq!(desc.required_bytes(), Ok(1024 * 768 * 4));
    assert_eq!(desc.page_count(), (1024 * 768 * 4) / 4096);
}

#[test]
fn test_padded_stride_passes_validation() {
    // 800x600 resolution with 1024 pixel stride (stride > width)
    let desc = FramebufferDescriptor::new(
        800,
        600,
        1024,
        PixelFormat::Rgb,
        0x9000_0000,
        1024 * 600 * 4 + 4096,
    );
    assert_eq!(desc.validate(), Ok(()));
    assert_eq!(desc.required_bytes(), Ok(1024 * 600 * 4));
}

#[test]
fn test_zero_dimensions_rejected() {
    let desc_zero_w = FramebufferDescriptor::new(0, 600, 800, PixelFormat::Bgr, 0x8000_0000, 4096);
    assert_eq!(desc_zero_w.validate(), Err(FramebufferError::ZeroDimension));

    let desc_zero_h = FramebufferDescriptor::new(800, 0, 800, PixelFormat::Bgr, 0x8000_0000, 4096);
    assert_eq!(desc_zero_h.validate(), Err(FramebufferError::ZeroDimension));
}

#[test]
fn test_stride_smaller_than_width_rejected() {
    let desc = FramebufferDescriptor::new(
        1024,
        768,
        800,
        PixelFormat::Bgr,
        0x8000_0000,
        1024 * 768 * 4,
    );
    assert_eq!(
        desc.validate(),
        Err(FramebufferError::StrideSmallerThanWidth)
    );
}

#[test]
fn test_null_address_rejected() {
    let desc = FramebufferDescriptor::new(800, 600, 800, PixelFormat::Bgr, 0, 800 * 600 * 4);
    assert_eq!(desc.validate(), Err(FramebufferError::NullAddress));
}

#[test]
fn test_buffer_size_too_small_rejected() {
    let required = 1024 * 768 * 4;
    let actual = required - 1;
    let desc = FramebufferDescriptor::new(1024, 768, 1024, PixelFormat::Bgr, 0x8000_0000, actual);
    assert_eq!(
        desc.validate(),
        Err(FramebufferError::BufferSizeTooSmall { required, actual })
    );
}

#[test]
fn test_arithmetic_overflow_rejected() {
    // Stride causing overflow on stride * 4
    let desc_overflow_stride = FramebufferDescriptor::new(
        100,
        100,
        usize::MAX / 2,
        PixelFormat::Bgr,
        0x8000_0000,
        1024 * 1024,
    );
    assert_eq!(
        desc_overflow_stride.validate(),
        Err(FramebufferError::ArithmeticOverflow)
    );

    // Height causing overflow on bytes_per_row * height
    let desc_overflow_height = FramebufferDescriptor::new(
        1000,
        usize::MAX / 2,
        1000,
        PixelFormat::Bgr,
        0x8000_0000,
        1024 * 1024,
    );
    assert_eq!(
        desc_overflow_height.validate(),
        Err(FramebufferError::ArithmeticOverflow)
    );
}

#[test]
fn test_address_overflow_rejected() {
    let desc = FramebufferDescriptor::new(100, 100, 100, PixelFormat::Bgr, u64::MAX - 100, 40960);
    assert_eq!(desc.validate(), Err(FramebufferError::AddressOverflow));
}

#[test]
fn test_color_pixel_conversion() {
    // Pure Red (255, 0, 0)
    assert_eq!(Color::RED.to_pixel_val(PixelFormat::Rgb), 0x0000_00FF);
    assert_eq!(Color::RED.to_pixel_val(PixelFormat::Bgr), 0x00FF_0000);

    // Pure Blue (0, 0, 255)
    assert_eq!(Color::BLUE.to_pixel_val(PixelFormat::Rgb), 0x00FF_0000);
    assert_eq!(Color::BLUE.to_pixel_val(PixelFormat::Bgr), 0x0000_00FF);

    // Pure Green (0, 255, 0)
    assert_eq!(Color::GREEN.to_pixel_val(PixelFormat::Rgb), 0x0000_FF00);
    assert_eq!(Color::GREEN.to_pixel_val(PixelFormat::Bgr), 0x0000_FF00);

    // White (255, 255, 255) & Black (0, 0, 0)
    assert_eq!(Color::WHITE.to_pixel_val(PixelFormat::Rgb), 0x00FF_FFFF);
    assert_eq!(Color::WHITE.to_pixel_val(PixelFormat::Bgr), 0x00FF_FFFF);
    assert_eq!(Color::BLACK.to_pixel_val(PixelFormat::Rgb), 0x0000_0000);
    assert_eq!(Color::BLACK.to_pixel_val(PixelFormat::Bgr), 0x0000_0000);
}

#[test]
fn test_surface_bounds_and_drawing() {
    let width = 200;
    let height = 150;
    let stride = 256;
    let size = stride * height * 4;
    let mut mem = vec![0u8; size];

    let desc = FramebufferDescriptor::new(width, height, stride, PixelFormat::Bgr, 0x1000, size);
    assert_eq!(desc.validate(), Ok(()));

    let mut surf = unsafe { FramebufferSurface::new(&desc, mem.as_mut_ptr()) };

    // 1. Single pixel within bounds
    surf.put_pixel(10, 10, Color::RED);
    let offset = (10 * stride + 10) * 4;
    let pixel_u32 = u32::from_le_bytes(mem[offset..offset + 4].try_into().unwrap());
    assert_eq!(pixel_u32, Color::RED.to_pixel_val(PixelFormat::Bgr));

    // 2. Pixel out of bounds: must not modify memory or panic
    let mem_before = mem.clone();
    surf.put_pixel(width, 10, Color::BLUE);
    surf.put_pixel(10, height, Color::BLUE);
    surf.put_pixel(width + 50, height + 50, Color::BLUE);
    assert_eq!(mem, mem_before);

    // 3. Rect fill with clipping
    // Fill a 20x20 rect at (190, 140) which extends beyond (width=200, height=150)
    surf.fill_rect(190, 140, 20, 20, Color::GREEN);
    // Check that inside pixel is green
    let in_offset = (145 * stride + 195) * 4;
    let in_val = u32::from_le_bytes(mem[in_offset..in_offset + 4].try_into().unwrap());
    assert_eq!(in_val, Color::GREEN.to_pixel_val(PixelFormat::Bgr));

    // 4. Clear screen
    surf.clear(Color::BLACK);
    // Pixel (10, 10) should now be 0
    let cleared_val = u32::from_le_bytes(mem[offset..offset + 4].try_into().unwrap());
    assert_eq!(cleared_val, 0);

    // 5. Draw diagnostic pattern
    surf.draw_diagnostic_pattern();

    // Verify outer border pixel at (0, 0) is white
    let top_left = u32::from_le_bytes(mem[0..4].try_into().unwrap());
    assert_eq!(top_left, Color::WHITE.to_pixel_val(PixelFormat::Bgr));

    // Verify bottom-right border pixel at (width-1, height-1) is white
    let br_offset = ((height - 1) * stride + (width - 1)) * 4;
    let br_val = u32::from_le_bytes(mem[br_offset..br_offset + 4].try_into().unwrap());
    assert_eq!(br_val, Color::WHITE.to_pixel_val(PixelFormat::Bgr));
}

#[test]
fn test_viewport_computations_and_bounded_scaling() {
    // 1. 1280x800 standard display: fits 80x24 at scale 2 (1280x384), vertically centered
    let vp1 = Viewport::compute(1280, 800, 1280, 80, 24, GridMargins { x: 0, y: 0 }, 2).unwrap();
    assert_eq!(vp1.scale, 2);
    assert_eq!(vp1.pix_w, 1280);
    assert_eq!(vp1.pix_h, 384);
    assert_eq!(vp1.offset_x, 0);
    assert_eq!(vp1.offset_y, (800 - 384) / 2);
    assert_eq!(vp1.cell_w, 16);
    assert_eq!(vp1.cell_h, 16);

    // 2. 1024x768 display: cannot fit scale 2 (1280 > 1024), falls back to scale 1 (640x192)
    let vp2 = Viewport::compute(1024, 768, 1024, 80, 24, GridMargins { x: 0, y: 0 }, 2).unwrap();
    assert_eq!(vp2.scale, 1);
    assert_eq!(vp2.pix_w, 640);
    assert_eq!(vp2.pix_h, 192);
    assert_eq!(vp2.offset_x, (1024 - 640) / 2);
    assert_eq!(vp2.offset_y, (768 - 192) / 2);

    // 3. 800x600 display: scale 1 centered
    let vp3 = Viewport::compute(800, 600, 800, 80, 24, GridMargins { x: 0, y: 0 }, 2).unwrap();
    assert_eq!(vp3.scale, 1);
    assert_eq!(vp3.offset_x, (800 - 640) / 2);
    assert_eq!(vp3.offset_y, (600 - 192) / 2);

    // 4. 640x480 minimum fit: scale 1 exact width
    let vp4 = Viewport::compute(640, 480, 640, 80, 24, GridMargins { x: 0, y: 0 }, 2).unwrap();
    assert_eq!(vp4.scale, 1);
    assert_eq!(vp4.offset_x, 0);
    assert_eq!(vp4.offset_y, (480 - 192) / 2);

    // 5. 1920x1080 display: scale 2 with margins
    let vp5 = Viewport::compute(1920, 1080, 1920, 80, 24, GridMargins { x: 0, y: 0 }, 2).unwrap();
    assert_eq!(vp5.scale, 2);
    assert_eq!(vp5.offset_x, (1920 - 1280) / 2);
    assert_eq!(vp5.offset_y, (1080 - 384) / 2);

    // 6. Odd dimensions: 1281x801 display
    let vp6 = Viewport::compute(1281, 801, 1281, 80, 24, GridMargins { x: 0, y: 0 }, 2).unwrap();
    assert_eq!(vp6.scale, 2);
    assert_eq!(vp6.offset_x, (1281 - 1280) / 2);
    assert_eq!(vp6.offset_y, (801 - 384) / 2);
}

#[test]
fn test_viewport_clean_rejections() {
    // Zero dimensions
    assert_eq!(
        Viewport::compute(0, 800, 1280, 80, 24, GridMargins { x: 0, y: 0 }, 2),
        Err(ViewportError::ZeroDimension)
    );
    assert_eq!(
        Viewport::compute(1280, 0, 1280, 80, 24, GridMargins { x: 0, y: 0 }, 2),
        Err(ViewportError::ZeroDimension)
    );
    assert_eq!(
        Viewport::compute(1280, 800, 1280, 0, 24, GridMargins { x: 0, y: 0 }, 2),
        Err(ViewportError::ZeroDimension)
    );
    assert_eq!(
        Viewport::compute(1280, 800, 1280, 80, 0, GridMargins { x: 0, y: 0 }, 2),
        Err(ViewportError::ZeroDimension)
    );

    // Stride smaller than width
    assert_eq!(
        Viewport::compute(1280, 800, 1000, 80, 24, GridMargins { x: 0, y: 0 }, 2),
        Err(ViewportError::StrideSmallerThanWidth {
            width: 1280,
            stride: 1000
        })
    );

    // Display too small (600x400 cannot fit 80*8=640)
    assert!(matches!(
        Viewport::compute(600, 400, 600, 80, 24, GridMargins { x: 0, y: 0 }, 2),
        Err(ViewportError::DisplayTooSmall { .. })
    ));

    // Height too small (800x150 cannot fit 24*8=192)
    assert!(matches!(
        Viewport::compute(800, 150, 800, 80, 24, GridMargins { x: 0, y: 0 }, 2),
        Err(ViewportError::DisplayTooSmall { .. })
    ));
}

#[test]
fn test_blit_subrect_matches_full_blit_and_protects_padding() {
    let width = 640;
    let height = 192;
    let stride = 700; // Padded stride: 60 pixels of padding per row
    let size = stride * height * 4;

    // Fill source offscreen DRAM buffer with a distinctive pattern
    let mut offscreen = vec![0u32; width * height];
    for y in 0..height {
        for x in 0..width {
            offscreen[y * width + x] = ((y as u32) << 16) | (x as u32);
        }
    }

    let desc = FramebufferDescriptor::new(width, height, stride, PixelFormat::Bgr, 0x1000, size);

    // Destination memory A: updated via full blit_rect
    let mut mem_full = vec![0xEEu8; size];
    let mut surf_full = unsafe { FramebufferSurface::new(&desc, mem_full.as_mut_ptr()) };
    let transferred_full = surf_full.blit_rect(&offscreen, width, width, height, 0, 0);
    assert_eq!(transferred_full, width * height);

    // Destination memory B: updated row-by-row via blit_subrect
    let mut mem_partial = vec![0xEEu8; size];
    let mut surf_partial = unsafe { FramebufferSurface::new(&desc, mem_partial.as_mut_ptr()) };
    let mut total_transferred = 0;
    for row in 0..height {
        let transferred =
            surf_partial.blit_subrect(&offscreen, width, SubRect::new(0, row, width, 1), 0, row);
        assert_eq!(transferred, width);
        total_transferred += transferred;
    }
    assert_eq!(total_transferred, width * height);

    // Assert that the visible output of partial blits matches full blit exactly
    assert_eq!(mem_full, mem_partial);

    // Assert that stride padding bytes (x=width..stride) in every row are completely untouched (still 0xEE)
    for y in 0..height {
        let pad_start = (y * stride + width) * 4;
        let pad_end = (y * stride + stride) * 4;
        for &byte in &mem_partial[pad_start..pad_end] {
            assert_eq!(byte, 0xEE, "stride padding was modified at row {y}!");
        }
    }
}

#[test]
fn test_blit_rows_and_stats() {
    let width = 320;
    let height = 100;
    let stride = 320;
    let size = stride * height * 4;

    let offscreen = vec![0x12345678u32; width * height];
    let desc = FramebufferDescriptor::new(width, height, stride, PixelFormat::Bgr, 0x2000, size);
    let mut mem = vec![0u8; size];
    let mut surf = unsafe { FramebufferSurface::new(&desc, mem.as_mut_ptr()) };

    // Transfer 10 rows starting at row 20
    let transferred = surf.blit_rows(&offscreen, width, SubRect::new(0, 20, width, 10), 0, 0);
    assert_eq!(transferred, width * 10);

    // Check stats tracker
    let mut stats = PresentationStats::default();
    stats.record_transfer(transferred, false);
    assert_eq!(stats.partial_blits, 1);
    assert_eq!(stats.full_redraws, 0);
    assert_eq!(stats.pixels_transferred, width * 10);
    assert_eq!(stats.bytes_transferred, width * 10 * 4);

    stats.record_transfer(width * height, true);
    assert_eq!(stats.full_redraws, 1);
    assert_eq!(stats.pixels_transferred, width * 10 + width * height);
}

#[test]
fn test_grouped_blit_geometry_places_every_pixel() {
    // Asymmetric source pattern: every pixel value names its own (row, col), so
    // a transposed grouped field changes an observed pixel, not only a count.
    let src_w = 12usize;
    let src_h = 12usize;
    let mut src = vec![0u32; src_w * src_h];
    for y in 0..src_h {
        for x in 0..src_w {
            src[y * src_w + x] = ((y as u32) << 8) | (x as u32);
        }
    }

    let width = 40usize;
    let height = 30usize;
    let stride = 48usize;
    let size = stride * height * 4;
    let desc = FramebufferDescriptor::new(width, height, stride, PixelFormat::Bgr, 0x3000, size);
    let sentinel = 0xA5A5_A5A5u32;

    // Reads the destination through the backing Vec: the blit writes are volatile
    // and the surface holds no borrow of `mem`, which is how the sibling tests
    // above compare whole buffers.
    let cell = |mem: &[u8], x: usize, y: usize| -> u32 {
        let at = (y * stride + x) * 4;
        u32::from_le_bytes([mem[at], mem[at + 1], mem[at + 2], mem[at + 3]])
    };

    // A row run at a non-zero destination row: dst row = dst_y + run.y + index.
    {
        let mut mem = vec![0xA5u8; size];
        let mut surf = unsafe { FramebufferSurface::new(&desc, mem.as_mut_ptr()) };
        let transferred = surf.blit_rows(&src, src_w, SubRect::new(0, 3, src_w, 5), 0, 7);
        assert_eq!(transferred, src_w * 5);
        for row in 0..5usize {
            let src_row = 3 + row;
            let dst_row = 7 + src_row;
            for col in 0..src_w {
                assert_eq!(
                    cell(&mem, col, dst_row),
                    src[src_row * src_w + col],
                    "row run landed at the wrong row or column"
                );
            }
            for col in src_w..stride {
                assert_eq!(
                    cell(&mem, col, dst_row),
                    sentinel,
                    "row run wrote into stride padding"
                );
            }
        }
        for dst_row in [9usize, 15] {
            for col in 0..width {
                assert_eq!(
                    cell(&mem, col, dst_row),
                    sentinel,
                    "row run bled past row_count at row {dst_row}"
                );
            }
        }
    }

    // SubRect with distinct x/y/w/h, all four non-zero and w != h.
    {
        let mut mem = vec![0xA5u8; size];
        let mut surf = unsafe { FramebufferSurface::new(&desc, mem.as_mut_ptr()) };
        let transferred = surf.blit_subrect(&src, src_w, SubRect::new(2, 1, 3, 7), 20, 5);
        assert_eq!(transferred, 3 * 7);
        for dy in 0..7usize {
            for dx in 0..3usize {
                let expected = src[(1 + dy) * src_w + 2 + dx];
                assert_eq!(
                    cell(&mem, 20 + dx, 5 + dy),
                    expected,
                    "sub-rectangle landed at the wrong offset"
                );
            }
            assert_eq!(cell(&mem, 23, 5 + dy), sentinel, "rect.w exceeded 3");
        }
        assert_eq!(cell(&mem, 20, 12), sentinel, "rect.h exceeded 7");
    }

    // A run taller than the source keeps the source-extent guard: rows past the
    // buffer transfer nothing and write nothing.
    {
        let mut mem = vec![0xA5u8; size];
        let mut surf = unsafe { FramebufferSurface::new(&desc, mem.as_mut_ptr()) };
        let transferred = surf.blit_rows(&src, src_w, SubRect::new(0, 8, src_w, 9), 0, 0);
        assert_eq!(transferred, src_w * 4);
        for col in 0..src_w {
            assert_eq!(cell(&mem, col, 11), src[11 * src_w + col]);
            assert_eq!(
                cell(&mem, col, 12),
                sentinel,
                "rows past the source extent were written"
            );
        }
    }

    // Negative cases through the grouped types.
    let mut mem = vec![0xA5u8; size];
    let mut surf = unsafe { FramebufferSurface::new(&desc, mem.as_mut_ptr()) };
    assert_eq!(
        surf.blit_rows(&src, src_w, SubRect::new(0, 25, src_w, 5), 0, 7),
        0,
        "a run whose destination starts off-screen must transfer nothing"
    );
    assert_eq!(
        surf.blit_rows(&src, src_w, SubRect::new(0, 0, src_w, 0), 0, 0),
        0,
        "an empty row run must transfer nothing"
    );
    assert_eq!(
        surf.blit_subrect(&src, src_w, SubRect::new(0, 0, 0, 5), 0, 0),
        0
    );
    assert_eq!(
        surf.blit_subrect(&src, src_w, SubRect::new(0, 0, 5, 0), 0, 0),
        0
    );
    assert_eq!(
        surf.blit_subrect(&src, src_w, SubRect::new(12, 0, 5, 5), 0, 0),
        0
    );
    assert_eq!(
        surf.blit_subrect(&src, src_w, SubRect::new(0, 0, 5, 5), 40, 0),
        0
    );
    assert_eq!(
        surf.blit_subrect(&src, src_w, SubRect::new(0, 0, 5, 5), 0, 30),
        0
    );
    assert!(
        mem.iter().all(|&b| b == 0xA5),
        "refused blits still wrote pixels"
    );
}

#[test]
fn test_damage_tracker_scenarios() {
    let vp = Viewport::compute(1280, 800, 1280, 80, 24, GridMargins { x: 0, y: 0 }, 2).unwrap();
    let mut tracker = DamageTracker::new();
    assert_eq!(tracker.to_pixel_rect(&vp), None);

    // Single character modification
    tracker.mark_cell(5, 10);
    assert!(tracker.is_damaged());
    let rect = tracker.to_pixel_rect(&vp).unwrap();
    assert_eq!(rect, (5 * 16, 10 * 16, 16, 16));

    // Expand with adjacent character
    tracker.mark_cell(6, 10);
    let rect = tracker.to_pixel_rect(&vp).unwrap();
    assert_eq!(rect, (5 * 16, 10 * 16, 32, 16));

    // Reset
    tracker.reset();
    assert!(!tracker.is_damaged());
    assert_eq!(tracker.to_pixel_rect(&vp), None);

    // Full screen damage
    tracker.mark_all(80, 24);
    assert_eq!(tracker.to_pixel_rect(&vp), Some((0, 0, 1280, 384)));
}

#[test]
fn test_small_odd_and_arbitrary_display_dimensions() {
    // 1023x767 (odd dimensions): max scale 1, non-zero centered margins
    let vp_odd = Viewport::compute(1023, 767, 1023, 80, 24, GridMargins { x: 0, y: 0 }, 2).unwrap();
    assert_eq!(vp_odd.scale, 1);
    assert_eq!(vp_odd.cell_w, 8);
    assert_eq!(vp_odd.cell_h, 8);
    assert_eq!(vp_odd.pix_w, 640);
    assert_eq!(vp_odd.pix_h, 192);
    assert_eq!(vp_odd.offset_x, (1023 - 640) / 2);
    assert_eq!(vp_odd.offset_y, (767 - 192) / 2);

    // 1366x768 (typical 16:9 laptop): fits scale 2 comfortably (1280x384 <= 1366x768)
    let vp_laptop =
        Viewport::compute(1366, 768, 1366, 80, 24, GridMargins { x: 0, y: 0 }, 2).unwrap();
    assert_eq!(vp_laptop.scale, 2);
    assert_eq!(vp_laptop.pix_w, 1280);
    assert_eq!(vp_laptop.pix_h, 384);
    assert_eq!(vp_laptop.offset_x, (1366 - 1280) / 2);
    assert_eq!(vp_laptop.offset_y, (768 - 384) / 2);

    // 800x600 (SVGA): scale 1
    let vp_svga = Viewport::compute(800, 600, 800, 80, 24, GridMargins { x: 0, y: 0 }, 2).unwrap();
    assert_eq!(vp_svga.scale, 1);
    assert_eq!(vp_svga.offset_x, 80);
    assert_eq!(vp_svga.offset_y, 204);

    // 1920x1080 (FHD): scale capped at max_scale 2
    let vp_fhd =
        Viewport::compute(1920, 1080, 1920, 80, 24, GridMargins { x: 0, y: 0 }, 2).unwrap();
    assert_eq!(vp_fhd.scale, 2);
    assert_eq!(vp_fhd.pix_w, 1280);
    assert_eq!(vp_fhd.pix_h, 384);
    assert_eq!(vp_fhd.offset_x, (1920 - 1280) / 2);
    assert_eq!(vp_fhd.offset_y, (1080 - 384) / 2);

    // 639x191: below 640x192 minimum requirement -> rejected
    let vp_too_small = Viewport::compute(639, 191, 639, 80, 24, GridMargins { x: 0, y: 0 }, 2);
    assert_eq!(
        vp_too_small,
        Err(ViewportError::DisplayTooSmall {
            screen_w: 639,
            screen_h: 191,
            min_w: 640,
            min_h: 192,
        })
    );
}

#[test]
fn test_rgb_bgr_formats_and_channel_integrity() {
    let red = Color::RED;
    let green = Color::GREEN;
    let blue = Color::BLUE;

    // In BGR: Little-endian 32-bit: byte0 = Blue, byte1 = Green, byte2 = Red, byte3 = Alpha/0
    let red_bgr = red.to_pixel_val(PixelFormat::Bgr);
    assert_eq!(
        red_bgr.to_le_bytes()[2],
        0xFF,
        "Red channel must be byte 2 in BGR"
    );
    assert_eq!(
        red_bgr.to_le_bytes()[0],
        0x00,
        "Blue channel must be 0 in BGR for pure Red"
    );

    // In RGB: Little-endian 32-bit: byte0 = Red, byte1 = Green, byte2 = Blue, byte3 = Alpha/0
    let red_rgb = red.to_pixel_val(PixelFormat::Rgb);
    assert_eq!(
        red_rgb.to_le_bytes()[0],
        0xFF,
        "Red channel must be byte 0 in RGB"
    );
    assert_eq!(
        red_rgb.to_le_bytes()[2],
        0x00,
        "Blue channel must be 0 in RGB for pure Red"
    );

    // Green (symmetric R/B) has byte 1 set in both
    let green_bgr = green.to_pixel_val(PixelFormat::Bgr);
    let green_rgb = green.to_pixel_val(PixelFormat::Rgb);
    assert_eq!(green_bgr.to_le_bytes()[1], 0xFF);
    assert_eq!(green_rgb.to_le_bytes()[1], 0xFF);

    // Blue has byte 0 set in BGR, byte 2 set in RGB
    let blue_bgr = blue.to_pixel_val(PixelFormat::Bgr);
    let blue_rgb = blue.to_pixel_val(PixelFormat::Rgb);
    assert_eq!(blue_bgr.to_le_bytes()[0], 0xFF);
    assert_eq!(blue_rgb.to_le_bytes()[2], 0xFF);
}

#[test]
fn test_clipping_and_out_of_bounds_protection() {
    let width = 100;
    let height = 50;
    let stride = 100;
    let size = stride * height * 4;

    let desc = FramebufferDescriptor::new(width, height, stride, PixelFormat::Bgr, 0x1000, size);
    let mut mem = vec![0u8; size];
    let mut surf = unsafe { FramebufferSurface::new(&desc, mem.as_mut_ptr()) };

    let src = vec![0x44u32; 100 * 50];

    // Destination x completely off screen (x=100) -> 0 pixels transferred
    let t1 = surf.blit_subrect(&src, 100, SubRect::new(0, 0, 20, 10), 100, 0);
    assert_eq!(t1, 0);

    // Destination y completely off screen (y=50) -> 0 pixels transferred
    let t2 = surf.blit_subrect(&src, 100, SubRect::new(0, 0, 20, 10), 0, 50);
    assert_eq!(t2, 0);

    // Destination partially off screen (dst_x=90, width=20 -> clamped to 10 pixels wide)
    let t3 = surf.blit_subrect(&src, 100, SubRect::new(0, 0, 20, 10), 90, 0);
    assert_eq!(t3, 10 * 10);

    // Destination partially off bottom (dst_y=45, height=10 -> clamped to 5 rows high)
    let t4 = surf.blit_subrect(&src, 100, SubRect::new(0, 0, 20, 10), 0, 45);
    assert_eq!(t4, 20 * 5);
}

#[test]
fn test_empty_damage_and_accumulated_damage() {
    use aios_ps2kbd::Damage;

    // Empty damage
    let none = Damage::none();
    assert!(none.is_empty());
    assert_eq!(none.cells, 0);

    // Single cell damage
    let c1 = Damage::cell(5, 10);
    assert!(!c1.is_empty());
    assert_eq!(c1.cells, 1);
    assert_eq!(c1.x0, 5);
    assert_eq!(c1.y0, 10);
    assert_eq!(c1.x1, 5);
    assert_eq!(c1.y1, 10);

    // Union with another cell on same row
    let c2 = Damage::cell(8, 10);
    let u1 = c1.union(c2);
    assert!(!u1.is_empty());
    assert_eq!(u1.x0, 5);
    assert_eq!(u1.x1, 8);
    assert_eq!(u1.y0, 10);
    assert_eq!(u1.y1, 10);
    assert_eq!(u1.cells, 2);

    // Union with cell on next row
    let c3 = Damage::cell(2, 11);
    let u2 = u1.union(c3);
    assert_eq!(u2.x0, 2);
    assert_eq!(u2.x1, 8);
    assert_eq!(u2.y0, 10);
    assert_eq!(u2.y1, 11);

    // Union with full grid
    let full = Damage::full(80, 24);
    assert!(full.full);
    let u3 = u2.union(full);
    assert!(u3.full);
    assert_eq!(u3.x0, 0);
    assert_eq!(u3.y0, 0);
    assert_eq!(u3.x1, 79);
    assert_eq!(u3.y1, 23);
}

#[test]
fn test_partial_presentation_vs_full_redraw_oracle() {
    use aios_ps2kbd::{Damage, LineEdit};
    use aios_text_render::{
        cell_size, draw_cell, PixelFormat as CrateFormat, Surface, TextTerminal,
    };

    const COLS: usize = 80;
    const ROWS: usize = 24;

    let vp = Viewport::compute(1280, 800, 1280, COLS, ROWS, GridMargins { x: 0, y: 0 }, 2).unwrap();
    let desc =
        FramebufferDescriptor::new(1280, 800, 1280, PixelFormat::Bgr, 0x1000, 1280 * 800 * 4);

    let mut term: TextTerminal<COLS, ROWS> = TextTerminal::new();
    let mut edit: LineEdit<COLS, ROWS> = LineEdit::new();

    // Offscreen buffer
    let mut off_oracle = vec![0u32; vp.pix_w * vp.pix_h];
    let mut off_partial = vec![0u32; vp.pix_w * vp.pix_h];

    // Destination surfaces (oracle vs incremental)
    let mut dest_oracle = vec![0u8; 1280 * 800 * 4];
    let mut dest_partial = vec![0u8; 1280 * 800 * 4];

    // Helper closure to apply damage incrementally to off_partial and dest_partial
    let apply_partial =
        |t: &TextTerminal<COLS, ROWS>, dmg: Damage, off: &mut [u32], dest: &mut [u8]| {
            if dmg.is_empty() {
                return;
            }
            let mut surf =
                Surface::new(off, vp.pix_w, vp.pix_h, vp.pix_w, CrateFormat::GOP_BGR).unwrap();
            if dmg.full {
                t.render_into(&mut surf).unwrap();
                let mut hw = unsafe { FramebufferSurface::new(&desc, dest.as_mut_ptr()) };
                hw.blit_subrect(
                    off,
                    vp.pix_w,
                    SubRect::new(0, 0, vp.pix_w, vp.pix_h),
                    vp.offset_x,
                    vp.offset_y,
                );
            } else {
                let (cell_w, cell_h) = cell_size(&surf, COLS, ROWS).unwrap();
                let x0 = (dmg.x0 as usize).min(COLS - 1);
                let y0 = (dmg.y0 as usize).min(ROWS - 1);
                let x1 = (dmg.x1 as usize).min(COLS - 1);
                let y1 = (dmg.y1 as usize).min(ROWS - 1);
                for y in y0..=y1 {
                    for x in x0..=x1 {
                        if let Some(cell) = t.cell(x, y) {
                            draw_cell(&mut surf, x * cell_w, y * cell_h, cell_w, cell_h, &cell);
                        }
                    }
                }
                let pix_y = y0 * cell_h;
                let pix_h = (y1 - y0 + 1) * cell_h;
                let mut hw = unsafe { FramebufferSurface::new(&desc, dest.as_mut_ptr()) };
                hw.blit_subrect(
                    off,
                    vp.pix_w,
                    SubRect::new(0, pix_y, vp.pix_w, pix_h),
                    vp.offset_x,
                    vp.offset_y + pix_y,
                );
            }
        };

    // Helper closure to apply full oracle redraw
    let apply_oracle = |t: &TextTerminal<COLS, ROWS>, off: &mut [u32], dest: &mut [u8]| {
        let mut surf =
            Surface::new(off, vp.pix_w, vp.pix_h, vp.pix_w, CrateFormat::GOP_BGR).unwrap();
        t.render_into(&mut surf).unwrap();
        let mut hw = unsafe { FramebufferSurface::new(&desc, dest.as_mut_ptr()) };
        hw.blit_subrect(
            off,
            vp.pix_w,
            SubRect::new(0, 0, vp.pix_w, vp.pix_h),
            vp.offset_x,
            vp.offset_y,
        );
    };

    // Step 1: Initial banner and prompt
    term.reset();
    edit.clear();
    term.set_colors(11, 0);
    term.write_str("AIOS prompt test\n");
    let init_dmg = Damage::full(COLS, ROWS);
    apply_partial(&term, init_dmg, &mut off_partial, &mut dest_partial);
    apply_oracle(&term, &mut off_oracle, &mut dest_oracle);
    assert_eq!(dest_partial, dest_oracle, "Step 1: Banner output mismatch!");

    // Step 2: Write prompt "aios> "
    term.set_colors(10, 0);
    let mut prompt_dmg = Damage::none();
    for byte in b"aios> " {
        prompt_dmg = prompt_dmg.union(edit.write_output(&mut term, *byte));
    }
    term.set_colors(7, 0);
    apply_partial(&term, prompt_dmg, &mut off_partial, &mut dest_partial);
    apply_oracle(&term, &mut off_oracle, &mut dest_oracle);
    assert_eq!(dest_partial, dest_oracle, "Step 2: Prompt output mismatch!");

    // Step 3: Insert 25 characters
    for ch in "cargo test --bin xtask".chars() {
        let d = edit.insert_char(&mut term, ch);
        apply_partial(&term, d, &mut off_partial, &mut dest_partial);
        apply_oracle(&term, &mut off_oracle, &mut dest_oracle);
        assert_eq!(
            dest_partial, dest_oracle,
            "Step 3: Character insert mismatch!"
        );
    }

    // Step 4: Backspace 6 characters
    for _ in 0..6 {
        let d = edit.backspace(&mut term);
        apply_partial(&term, d, &mut off_partial, &mut dest_partial);
        apply_oracle(&term, &mut off_oracle, &mut dest_oracle);
        assert_eq!(dest_partial, dest_oracle, "Step 4: Backspace mismatch!");
    }

    // Step 5: Type wrapped line across column 80 into row 2
    for _ in 0..70 {
        let d = edit.insert_char(&mut term, 'w');
        apply_partial(&term, d, &mut off_partial, &mut dest_partial);
        apply_oracle(&term, &mut off_oracle, &mut dest_oracle);
        assert_eq!(
            dest_partial, dest_oracle,
            "Step 5: Wrapped line typing mismatch!"
        );
    }

    // Step 6: Erase across row boundary (wrapped backspaces)
    for _ in 0..30 {
        let d = edit.backspace(&mut term);
        apply_partial(&term, d, &mut off_partial, &mut dest_partial);
        apply_oracle(&term, &mut off_oracle, &mut dest_oracle);
        assert_eq!(
            dest_partial, dest_oracle,
            "Step 6: Wrapped backspace mismatch!"
        );
    }

    // Step 7: Newline and multiline output causing scroll
    let d = edit.break_line(&mut term);
    apply_partial(&term, d, &mut off_partial, &mut dest_partial);
    apply_oracle(&term, &mut off_oracle, &mut dest_oracle);
    assert_eq!(dest_partial, dest_oracle, "Step 7: Break line mismatch!");

    for line in 0..30 {
        term.set_colors(15, 0);
        let mut scroll_dmg = Damage::none();
        for b in format!("Output line {line}\n").bytes() {
            scroll_dmg = scroll_dmg.union(edit.write_output(&mut term, b));
        }
        apply_partial(&term, scroll_dmg, &mut off_partial, &mut dest_partial);
        apply_oracle(&term, &mut off_oracle, &mut dest_oracle);
        assert_eq!(
            dest_partial, dest_oracle,
            "Step 7 (line {line}): Scroll mismatch!"
        );
    }
}

#[test]
fn test_measured_transferred_bytes_and_timing_bench() {
    let width = 1280;
    let height = 384;
    let stride = 1280;
    let size = stride * 800 * 4;

    let desc = FramebufferDescriptor::new(width, 800, stride, PixelFormat::Bgr, 0x1000, size);
    let off = vec![0x11223344u32; width * height];
    let mut mem = vec![0u8; size];
    let mut surf = unsafe { FramebufferSurface::new(&desc, mem.as_mut_ptr()) };

    // 1. Measure partial row transfer (1 row = 16 pixels high at scale 2)
    let t0 = std::time::Instant::now();
    let iters = 100;
    let mut partial_bytes = 0;
    for _ in 0..iters {
        let transferred =
            surf.blit_subrect(&off, width, SubRect::new(0, 16, width, 16), 0, 208 + 16);
        partial_bytes = transferred * 4;
    }
    let elapsed_partial = t0.elapsed();

    // 2. Measure full console redraw (all 24 rows = 384 pixels high at scale 2)
    let t1 = std::time::Instant::now();
    let mut full_bytes = 0;
    for _ in 0..iters {
        let transferred = surf.blit_subrect(&off, width, SubRect::new(0, 0, width, height), 0, 208);
        full_bytes = transferred * 4;
    }
    let elapsed_full = t1.elapsed();

    // Exact byte assertions:
    assert_eq!(partial_bytes, 1280 * 16 * 4); // 81,920 bytes
    assert_eq!(full_bytes, 1280 * 384 * 4); // 1,966,080 bytes
    let theoretical_ratio = full_bytes as f64 / partial_bytes as f64;
    assert_eq!(theoretical_ratio, 24.0);

    let partial_us_per_op = elapsed_partial.as_micros() as f64 / iters as f64;
    let full_us_per_op = elapsed_full.as_micros() as f64 / iters as f64;

    println!(
        "[PERF BENCHMARK] Partial (1 row, {} B): {:.2} µs/op | Full (24 rows, {} B): {:.2} µs/op | Theoretical transfer savings: {:.1}x",
        partial_bytes, partial_us_per_op, full_bytes, full_us_per_op, theoretical_ratio
    );
}

#[test]
fn test_subrect_incremental_presentation_vs_full_oracle_with_sentinels() {
    use aios_ps2kbd::{Damage, LineEdit};
    use aios_text_render::{
        cell_size, draw_cell, PixelFormat as CrateFormat, Surface, TextTerminal,
    };

    const COLS: usize = 80;
    const ROWS: usize = 24;

    let width = 1280;
    let height = 800;
    let stride = 1400; // Padded stride: 120 pixels of row padding
    let size = stride * height * 4;

    let vp = Viewport::compute(
        width,
        height,
        stride,
        COLS,
        ROWS,
        GridMargins { x: 0, y: 0 },
        2,
    )
    .unwrap();
    assert_eq!(vp.scale, 2);
    assert_eq!(vp.offset_x, 0);
    assert_eq!(vp.offset_y, 208);
    assert_eq!(vp.pix_w, 1280);
    assert_eq!(vp.pix_h, 384);

    let desc =
        FramebufferDescriptor::new(width, height, stride, PixelFormat::Bgr, 0x8000_0000, size);
    assert_eq!(desc.validate(), Ok(()));

    let mut term: TextTerminal<COLS, ROWS> = TextTerminal::new();
    let mut edit: LineEdit<COLS, ROWS> = LineEdit::new();

    let mut off_oracle = vec![0u32; vp.pix_w * vp.pix_h];
    let mut off_partial = vec![0u32; vp.pix_w * vp.pix_h];

    // Initialize destination surfaces with distinct non-zero sentinel bytes
    const SENTINEL: u8 = 0x5A;
    let mut dest_oracle = vec![SENTINEL; size];
    let mut dest_partial = vec![SENTINEL; size];

    // Helper: apply subrect incremental damage
    let apply_partial =
        |t: &TextTerminal<COLS, ROWS>, dmg: Damage, off: &mut [u32], dest: &mut [u8]| {
            if dmg.is_empty() {
                return;
            }
            let mut surf =
                Surface::new(off, vp.pix_w, vp.pix_h, vp.pix_w, CrateFormat::GOP_BGR).unwrap();
            if dmg.full {
                t.render_into(&mut surf).unwrap();
                let mut hw = unsafe { FramebufferSurface::new(&desc, dest.as_mut_ptr()) };
                hw.blit_subrect(
                    off,
                    vp.pix_w,
                    SubRect::new(0, 0, vp.pix_w, vp.pix_h),
                    vp.offset_x,
                    vp.offset_y,
                );
            } else {
                let (cell_w, cell_h) = cell_size(&surf, COLS, ROWS).unwrap();
                let (sub_x, sub_y, sub_w, sub_h) =
                    dmg.pixel_rect(COLS, ROWS, cell_w, cell_h).unwrap();
                let x0 = (dmg.x0 as usize).min(COLS - 1);
                let y0 = (dmg.y0 as usize).min(ROWS - 1);
                let x1 = (dmg.x1 as usize).min(COLS - 1);
                let y1 = (dmg.y1 as usize).min(ROWS - 1);
                for y in y0..=y1 {
                    for x in x0..=x1 {
                        if let Some(cell) = t.cell(x, y) {
                            draw_cell(&mut surf, x * cell_w, y * cell_h, cell_w, cell_h, &cell);
                        }
                    }
                }
                let mut hw = unsafe { FramebufferSurface::new(&desc, dest.as_mut_ptr()) };
                hw.blit_subrect(
                    off,
                    vp.pix_w,
                    SubRect::new(sub_x, sub_y, sub_w, sub_h),
                    vp.offset_x + sub_x,
                    vp.offset_y + sub_y,
                );
            }
        };

    // Helper: apply full oracle redraw
    let apply_oracle = |t: &TextTerminal<COLS, ROWS>, off: &mut [u32], dest: &mut [u8]| {
        let mut surf =
            Surface::new(off, vp.pix_w, vp.pix_h, vp.pix_w, CrateFormat::GOP_BGR).unwrap();
        t.render_into(&mut surf).unwrap();
        let mut hw = unsafe { FramebufferSurface::new(&desc, dest.as_mut_ptr()) };
        hw.blit_subrect(
            off,
            vp.pix_w,
            SubRect::new(0, 0, vp.pix_w, vp.pix_h),
            vp.offset_x,
            vp.offset_y,
        );
    };

    // Helper: assert sentinels outside viewport and in stride padding are 100% untouched
    let assert_sentinels_intact = |dest: &[u8], step: &str| {
        // 1. Top margin: y in 0..vp.offset_y
        for y in 0..vp.offset_y {
            let row_start = y * stride * 4;
            for x in 0..width {
                let idx = row_start + x * 4;
                for b in 0..4 {
                    assert_eq!(
                        dest[idx + b],
                        SENTINEL,
                        "{step}: Top margin corrupted at ({x}, {y}) byte {b}!"
                    );
                }
            }
        }
        // 2. Bottom margin: y in (vp.offset_y + vp.pix_h)..height
        for y in (vp.offset_y + vp.pix_h)..height {
            let row_start = y * stride * 4;
            for x in 0..width {
                let idx = row_start + x * 4;
                for b in 0..4 {
                    assert_eq!(
                        dest[idx + b],
                        SENTINEL,
                        "{step}: Bottom margin corrupted at ({x}, {y}) byte {b}!"
                    );
                }
            }
        }
        // 3. Stride padding: for every row y in 0..height, pixels width..stride
        for y in 0..height {
            let pad_start = (y * stride + width) * 4;
            let pad_end = (y * stride + stride) * 4;
            for (i, byte) in dest[pad_start..pad_end].iter().enumerate() {
                assert_eq!(
                    *byte,
                    SENTINEL,
                    "{step}: Stride padding corrupted at row {y}, offset {}!",
                    pad_start + i
                );
            }
        }
    };

    // Step 1: Initial banner and prompt
    term.reset();
    edit.clear();
    term.set_colors(11, 0);
    term.write_str("AIOS sentinel and subrect test\n");
    let init_dmg = Damage::full(COLS, ROWS);
    apply_partial(&term, init_dmg, &mut off_partial, &mut dest_partial);
    apply_oracle(&term, &mut off_oracle, &mut dest_oracle);
    assert_eq!(dest_partial, dest_oracle, "Step 1: Banner mismatch!");
    assert_sentinels_intact(&dest_partial, "Step 1");

    // Step 2: Write prompt "aios> "
    term.set_colors(10, 0);
    let mut prompt_dmg = Damage::none();
    for byte in b"aios> " {
        prompt_dmg = prompt_dmg.union(edit.write_output(&mut term, *byte));
    }
    term.set_colors(7, 0);
    apply_partial(&term, prompt_dmg, &mut off_partial, &mut dest_partial);
    apply_oracle(&term, &mut off_oracle, &mut dest_oracle);
    assert_eq!(dest_partial, dest_oracle, "Step 2: Prompt mismatch!");
    assert_sentinels_intact(&dest_partial, "Step 2");

    // Step 3: Type interactive characters one by one
    for ch in "help command test".chars() {
        let d = edit.insert_char(&mut term, ch);
        apply_partial(&term, d, &mut off_partial, &mut dest_partial);
        apply_oracle(&term, &mut off_oracle, &mut dest_oracle);
        assert_eq!(
            dest_partial, dest_oracle,
            "Step 3: Character insert mismatch!"
        );
        assert_sentinels_intact(&dest_partial, "Step 3");
    }

    // Step 4: Backspaces erasing individual cells
    for _ in 0..5 {
        let d = edit.backspace(&mut term);
        apply_partial(&term, d, &mut off_partial, &mut dest_partial);
        apply_oracle(&term, &mut off_oracle, &mut dest_oracle);
        assert_eq!(dest_partial, dest_oracle, "Step 4: Backspace mismatch!");
        assert_sentinels_intact(&dest_partial, "Step 4");
    }

    // Step 5: Wrap over column 80 onto the next row
    for _ in 0..75 {
        let d = edit.insert_char(&mut term, 'z');
        apply_partial(&term, d, &mut off_partial, &mut dest_partial);
        apply_oracle(&term, &mut off_oracle, &mut dest_oracle);
        assert_eq!(dest_partial, dest_oracle, "Step 5: Wrap mismatch!");
        assert_sentinels_intact(&dest_partial, "Step 5");
    }

    // Step 6: Backspace across the row wrap boundary
    for _ in 0..20 {
        let d = edit.backspace(&mut term);
        apply_partial(&term, d, &mut off_partial, &mut dest_partial);
        apply_oracle(&term, &mut off_oracle, &mut dest_oracle);
        assert_eq!(
            dest_partial, dest_oracle,
            "Step 6: Wrapped backspace mismatch!"
        );
        assert_sentinels_intact(&dest_partial, "Step 6");
    }

    // Step 7: Newline and scrolling
    let d = edit.break_line(&mut term);
    apply_partial(&term, d, &mut off_partial, &mut dest_partial);
    apply_oracle(&term, &mut off_oracle, &mut dest_oracle);
    assert_eq!(dest_partial, dest_oracle, "Step 7: Break line mismatch!");
    assert_sentinels_intact(&dest_partial, "Step 7");

    for line in 0..26 {
        term.set_colors(15, 0);
        let mut scroll_dmg = Damage::none();
        for b in format!("Scroll test line {line}\n").bytes() {
            scroll_dmg = scroll_dmg.union(edit.write_output(&mut term, b));
        }
        apply_partial(&term, scroll_dmg, &mut off_partial, &mut dest_partial);
        apply_oracle(&term, &mut off_oracle, &mut dest_oracle);
        assert_eq!(
            dest_partial, dest_oracle,
            "Step 7 (scroll line {line}) mismatch!"
        );
        assert_sentinels_intact(&dest_partial, &format!("Step 7 scroll {line}"));
    }
}

#[test]
fn test_supported_display_profiles_matrix() {
    struct Profile {
        name: &'static str,
        screen_w: usize,
        screen_h: usize,
        stride: usize,
        expected_scale: usize,
        expected_pix_w: usize,
        expected_pix_h: usize,
        expected_off_x: usize,
        expected_off_y: usize,
    }

    let profiles = [
        // Standard OVMF 16:10
        Profile {
            name: "1280x800 OVMF",
            screen_w: 1280,
            screen_h: 800,
            stride: 1280,
            expected_scale: 2,
            expected_pix_w: 1280,
            expected_pix_h: 384,
            expected_off_x: 0,
            expected_off_y: 208,
        },
        // Padded stride 1280x800 with 2048 stride
        Profile {
            name: "1280x800 padded stride 2048",
            screen_w: 1280,
            screen_h: 800,
            stride: 2048,
            expected_scale: 2,
            expected_pix_w: 1280,
            expected_pix_h: 384,
            expected_off_x: 0,
            expected_off_y: 208,
        },
        // 1024x768 classic 4:3
        Profile {
            name: "1024x768 4:3",
            screen_w: 1024,
            screen_h: 768,
            stride: 1024,
            expected_scale: 1,
            expected_pix_w: 640,
            expected_pix_h: 192,
            expected_off_x: 192,
            expected_off_y: 288,
        },
        // 800x600 SVGA
        Profile {
            name: "800x600 SVGA",
            screen_w: 800,
            screen_h: 600,
            stride: 800,
            expected_scale: 1,
            expected_pix_w: 640,
            expected_pix_h: 192,
            expected_off_x: 80,
            expected_off_y: 204,
        },
        // 640x480 VGA (exact width match at scale 1)
        Profile {
            name: "640x480 VGA",
            screen_w: 640,
            screen_h: 480,
            stride: 640,
            expected_scale: 1,
            expected_pix_w: 640,
            expected_pix_h: 192,
            expected_off_x: 0,
            expected_off_y: 144,
        },
        // 1366x768 common laptop
        Profile {
            name: "1366x768 laptop",
            screen_w: 1366,
            screen_h: 768,
            stride: 1366,
            expected_scale: 2,
            expected_pix_w: 1280,
            expected_pix_h: 384,
            expected_off_x: 43,
            expected_off_y: 192,
        },
        // 1920x1080 Full HD (scale capped at 2)
        Profile {
            name: "1920x1080 FHD",
            screen_w: 1920,
            screen_h: 1080,
            stride: 1920,
            expected_scale: 2,
            expected_pix_w: 1280,
            expected_pix_h: 384,
            expected_off_x: 320,
            expected_off_y: 348,
        },
    ];

    for p in &profiles {
        let vp = Viewport::compute(
            p.screen_w,
            p.screen_h,
            p.stride,
            80,
            24,
            GridMargins { x: 0, y: 0 },
            2,
        )
        .unwrap_or_else(|e| panic!("Profile {} layout failed: {:?}", p.name, e));
        assert_eq!(
            vp.scale, p.expected_scale,
            "Profile {}: scale mismatch",
            p.name
        );
        assert_eq!(
            vp.pix_w, p.expected_pix_w,
            "Profile {}: pix_w mismatch",
            p.name
        );
        assert_eq!(
            vp.pix_h, p.expected_pix_h,
            "Profile {}: pix_h mismatch",
            p.name
        );
        assert_eq!(
            vp.offset_x, p.expected_off_x,
            "Profile {}: offset_x mismatch",
            p.name
        );
        assert_eq!(
            vp.offset_y, p.expected_off_y,
            "Profile {}: offset_y mismatch",
            p.name
        );

        // Required buffer words safety
        let words = vp.required_buffer_words().unwrap();
        assert_eq!(words, p.expected_pix_w * p.expected_pix_h);

        // Descriptor validation with this profile
        let size = p.stride * p.screen_h * 4;
        let desc = FramebufferDescriptor::new(
            p.screen_w,
            p.screen_h,
            p.stride,
            PixelFormat::Bgr,
            0x1000,
            size,
        );
        assert_eq!(
            desc.validate(),
            Ok(()),
            "Profile {}: descriptor validation failed",
            p.name
        );
    }
}

#[test]
fn test_honest_presentation_performance_breakdown() {
    use std::time::Instant;

    let width = 1280;
    let height = 800;
    let stride = 1280;
    let size = stride * height * 4;

    let desc = FramebufferDescriptor::new(width, height, stride, PixelFormat::Bgr, 0x1000, size);
    let mut mem = vec![0u8; size];
    let mut surf = unsafe { FramebufferSurface::new(&desc, mem.as_mut_ptr()) };

    let off = vec![0xAABBCCDDu32; width * 384];

    // Measure:
    // 1. Single cell blit (16x16 pixels at scale 2)
    // 2. Single row blit (1280x16 pixels at scale 2)
    // 3. Full console blit (1280x384 pixels at scale 2)
    let iters = 200;

    let t_cell = Instant::now();
    let mut cell_bytes = 0;
    for _ in 0..iters {
        let px = surf.blit_subrect(&off, width, SubRect::new(0, 0, 16, 16), 0, 208);
        cell_bytes = px * 4;
    }
    let dur_cell = t_cell.elapsed();

    let t_row = Instant::now();
    let mut row_bytes = 0;
    for _ in 0..iters {
        let px = surf.blit_subrect(&off, width, SubRect::new(0, 0, width, 16), 0, 208);
        row_bytes = px * 4;
    }
    let dur_row = t_row.elapsed();

    let t_full = Instant::now();
    let mut full_bytes = 0;
    for _ in 0..iters {
        let px = surf.blit_subrect(&off, width, SubRect::new(0, 0, width, 384), 0, 208);
        full_bytes = px * 4;
    }
    let dur_full = t_full.elapsed();

    // Byte verifications
    assert_eq!(cell_bytes, 16 * 16 * 4); // 1,024 bytes (1 KB)
    assert_eq!(row_bytes, 1280 * 16 * 4); // 81,920 bytes (81.92 KB)
    assert_eq!(full_bytes, 1280 * 384 * 4); // 1,966,080 bytes (1.97 MB)

    let ratio_bandwidth_cell = full_bytes as f64 / cell_bytes as f64;
    let ratio_bandwidth_row = full_bytes as f64 / row_bytes as f64;

    assert_eq!(ratio_bandwidth_cell, 1920.0);
    assert_eq!(ratio_bandwidth_row, 24.0);

    let us_cell = dur_cell.as_micros() as f64 / iters as f64;
    let us_row = dur_row.as_micros() as f64 / iters as f64;
    let us_full = dur_full.as_micros() as f64 / iters as f64;

    let ratio_speedup_cell = us_full / us_cell.max(0.001);
    let ratio_speedup_row = us_full / us_row.max(0.001);

    println!(
        "\n================ HONEST PERFORMANCE AUDIT ================\n\
         Target Display: 1280x800 (Scale 2 Viewport 1280x384)\n\
         Operation         | Bytes Transferred | MMIO Savings | Host Elapsed Time | Measured Speedup\n\
         Single Cell       | {:>13} B | {:>10.1}x | {:>14.2} µs | {:>14.1}x\n\
         Single Row        | {:>13} B | {:>10.1}x | {:>14.2} µs | {:>14.1}x\n\
         Full Console (24) | {:>13} B | {:>10.1}x | {:>14.2} µs | {:>14.1}x\n\
         ==========================================================",
        cell_bytes, ratio_bandwidth_cell, us_cell, ratio_speedup_cell,
        row_bytes, ratio_bandwidth_row, us_row, ratio_speedup_row,
        full_bytes, 1.0, us_full, 1.0,
    );
}

#[test]
fn test_extended_backend_safety_matrix() {
    let width = 1280;
    let height = 800;
    let stride = 1400; // Padded stride
    let size = stride * height * 4;

    let desc =
        FramebufferDescriptor::new(width, height, stride, PixelFormat::Bgr, 0x8000_0000, size);
    assert_eq!(desc.validate(), Ok(()));

    let mut mem = vec![0x5Au8; size];
    let mut surf = unsafe { FramebufferSurface::new(&desc, mem.as_mut_ptr()) };

    // 1. Degenerate source buffer: empty slice
    assert_eq!(
        surf.blit_subrect(&[], stride, SubRect::new(0, 0, 16, 16), 0, 0),
        0
    );

    // 2. Degenerate source stride: zero stride
    let valid_src = vec![0x11223344u32; 1000];
    assert_eq!(
        surf.blit_subrect(&valid_src, 0, SubRect::new(0, 0, 16, 16), 0, 0),
        0
    );

    // 3. Degenerate sub-rectangle dimensions
    assert_eq!(
        surf.blit_subrect(&valid_src, 100, SubRect::new(0, 0, 0, 16), 0, 0),
        0
    );
    assert_eq!(
        surf.blit_subrect(&valid_src, 100, SubRect::new(0, 0, 16, 0), 0, 0),
        0
    );

    // 4. Out-of-bounds start coordinates
    assert_eq!(
        surf.blit_subrect(&valid_src, 100, SubRect::new(100, 0, 16, 16), 0, 0),
        0
    ); // sub_x >= src_stride
    assert_eq!(
        surf.blit_subrect(&valid_src, 100, SubRect::new(0, 0, 16, 16), width, 0),
        0
    ); // dst_x >= width
    assert_eq!(
        surf.blit_subrect(&valid_src, 100, SubRect::new(0, 0, 16, 16), 0, height),
        0
    ); // dst_y >= height

    // 5. Truncated source slice: src has fewer elements than requested sub-rectangle
    // Requesting 10x10 = 100 pixels with stride 10, but src only has 45 elements
    let truncated_src = vec![0xAABBCCDDu32; 45];
    let copied = surf.blit_subrect(&truncated_src, 10, SubRect::new(0, 0, 10, 10), 0, 0);
    // Rows 0..4 (indices 0..40..49) -> row 0..3 have 40 elements, row 4 has 5 elements
    assert_eq!(copied, 45); // Gracefully stops when src_idx >= src.len(), zero panic

    // 6. Arithmetic overflow in coordinate calculations
    assert_eq!(
        surf.blit_subrect(
            &valid_src,
            100,
            SubRect::new(0, usize::MAX - 2, 10, 10),
            0,
            0
        ),
        0
    );
    assert_eq!(
        surf.blit_subrect(
            &valid_src,
            100,
            SubRect::new(0, 0, 10, 10),
            0,
            usize::MAX - 2
        ),
        0
    );

    // 7. Independent destination buffer bounds verification:
    // Create descriptor with artificially constrained size_bytes (e.g. only enough for 10 rows)
    let tiny_size = stride * 10 * 4;
    let tiny_desc =
        FramebufferDescriptor::new(width, 10, stride, PixelFormat::Bgr, 0x8000_0000, tiny_size);
    let mut tiny_mem = vec![0u8; tiny_size];
    let mut tiny_surf = unsafe { FramebufferSurface::new(&tiny_desc, tiny_mem.as_mut_ptr()) };
    let px = tiny_surf.blit_subrect(&valid_src, 100, SubRect::new(0, 0, 10, 20), 0, 0);
    assert_eq!(px, 10 * 10); // Clamped to 10 rows high, zero write beyond tiny_size

    // 8. RGB vs BGR channel integrity
    let mut rgb_mem = vec![0u8; 100 * 4];
    let rgb_desc = FramebufferDescriptor::new(10, 10, 10, PixelFormat::Rgb, 0x1000, 100 * 4);
    let mut rgb_surf = unsafe { FramebufferSurface::new(&rgb_desc, rgb_mem.as_mut_ptr()) };
    let red = Color::rgb(0xAA, 0xBB, 0xCC);
    rgb_surf.fill_rect(0, 0, 1, 1, red);
    // In RGB32: byte 0 is R (0xAA), byte 1 is G (0xBB), byte 2 is B (0xCC)
    assert_eq!(rgb_mem[0], 0xAA);
    assert_eq!(rgb_mem[1], 0xBB);
    assert_eq!(rgb_mem[2], 0xCC);
    assert_eq!(rgb_surf.get_pixel(0, 0), Some(red));

    let mut bgr_mem = vec![0u8; 100 * 4];
    let bgr_desc = FramebufferDescriptor::new(10, 10, 10, PixelFormat::Bgr, 0x1000, 100 * 4);
    let mut bgr_surf = unsafe { FramebufferSurface::new(&bgr_desc, bgr_mem.as_mut_ptr()) };
    bgr_surf.fill_rect(0, 0, 1, 1, red);
    // In BGR32: byte 0 is B (0xCC), byte 1 is G (0xBB), byte 2 is R (0xAA)
    assert_eq!(bgr_mem[0], 0xCC);
    assert_eq!(bgr_mem[1], 0xBB);
    assert_eq!(bgr_mem[2], 0xAA);
    assert_eq!(bgr_surf.get_pixel(0, 0), Some(red));

    // 9. Clean refusal of invalid dimensions
    assert!(matches!(
        Viewport::compute(639, 480, 639, 80, 24, GridMargins { x: 0, y: 0 }, 2),
        Err(ViewportError::DisplayTooSmall { .. })
    ));
    assert!(matches!(
        Viewport::compute(800, 191, 800, 80, 24, GridMargins { x: 0, y: 0 }, 2),
        Err(ViewportError::DisplayTooSmall { .. })
    ));
    assert!(matches!(
        Viewport::compute(800, 600, 700, 80, 24, GridMargins { x: 0, y: 0 }, 2),
        Err(ViewportError::StrideSmallerThanWidth { .. })
    ));
}

#[test]
fn test_complete_damage_transitions_matrix() {
    use aios_ps2kbd::{Damage, LineEdit};
    use aios_text_render::{
        cell_size, draw_cell, PixelFormat as CrateFormat, Surface, TextTerminal,
    };

    const COLS: usize = 80;
    const ROWS: usize = 24;

    let width = 1280;
    let height = 800;
    let stride = 1400; // Padded stride
    let size = stride * height * 4;

    let vp = Viewport::compute(
        width,
        height,
        stride,
        COLS,
        ROWS,
        GridMargins { x: 0, y: 0 },
        2,
    )
    .unwrap();
    assert_eq!(vp.scale, 2);
    assert_eq!(vp.offset_x, 0);
    assert_eq!(vp.offset_y, 208);
    assert_eq!(vp.pix_w, 1280);
    assert_eq!(vp.pix_h, 384);

    let desc =
        FramebufferDescriptor::new(width, height, stride, PixelFormat::Bgr, 0x8000_0000, size);

    let mut term: TextTerminal<COLS, ROWS> = TextTerminal::new();
    let mut edit: LineEdit<COLS, ROWS> = LineEdit::new();

    let mut off_oracle = vec![0u32; vp.pix_w * vp.pix_h];
    let mut off_partial = vec![0u32; vp.pix_w * vp.pix_h];

    const SENTINEL: u8 = 0x5A;
    let mut dest_oracle = vec![SENTINEL; size];
    let mut dest_partial = vec![SENTINEL; size];

    // Incremental presenter simulating fb::present()
    let apply_partial =
        |t: &TextTerminal<COLS, ROWS>, dmg: Damage, off: &mut [u32], dest: &mut [u8]| -> bool {
            if dmg.is_empty() {
                return false; // Empty damage: clean frame, ZERO writes
            }
            let mut surf =
                Surface::new(off, vp.pix_w, vp.pix_h, vp.pix_w, CrateFormat::GOP_BGR).unwrap();
            if dmg.full {
                t.render_into(&mut surf).unwrap();
                let mut hw = unsafe { FramebufferSurface::new(&desc, dest.as_mut_ptr()) };
                hw.blit_subrect(
                    off,
                    vp.pix_w,
                    SubRect::new(0, 0, vp.pix_w, vp.pix_h),
                    vp.offset_x,
                    vp.offset_y,
                );
            } else {
                let (cell_w, cell_h) = cell_size(&surf, COLS, ROWS).unwrap();
                let (sub_x, sub_y, sub_w, sub_h) =
                    dmg.pixel_rect(COLS, ROWS, cell_w, cell_h).unwrap();
                let x0 = (dmg.x0 as usize).min(COLS - 1);
                let y0 = (dmg.y0 as usize).min(ROWS - 1);
                let x1 = (dmg.x1 as usize).min(COLS - 1);
                let y1 = (dmg.y1 as usize).min(ROWS - 1);
                for y in y0..=y1 {
                    for x in x0..=x1 {
                        if let Some(cell) = t.cell(x, y) {
                            draw_cell(&mut surf, x * cell_w, y * cell_h, cell_w, cell_h, &cell);
                        }
                    }
                }
                let mut hw = unsafe { FramebufferSurface::new(&desc, dest.as_mut_ptr()) };
                hw.blit_subrect(
                    off,
                    vp.pix_w,
                    SubRect::new(sub_x, sub_y, sub_w, sub_h),
                    vp.offset_x + sub_x,
                    vp.offset_y + sub_y,
                );
            }
            true
        };

    let apply_oracle = |t: &TextTerminal<COLS, ROWS>, off: &mut [u32], dest: &mut [u8]| {
        let mut surf =
            Surface::new(off, vp.pix_w, vp.pix_h, vp.pix_w, CrateFormat::GOP_BGR).unwrap();
        t.render_into(&mut surf).unwrap();
        let mut hw = unsafe { FramebufferSurface::new(&desc, dest.as_mut_ptr()) };
        hw.blit_subrect(
            off,
            vp.pix_w,
            SubRect::new(0, 0, vp.pix_w, vp.pix_h),
            vp.offset_x,
            vp.offset_y,
        );
    };

    let assert_sentinels_and_oracle = |dest_part: &[u8], dest_ora: &[u8], step_name: &str| {
        // Assert oracle equality within the console viewport
        assert_eq!(
            dest_part, dest_ora,
            "{step_name}: Incremental blit diverged from oracle!"
        );

        // Assert top margin sentinels intact
        for y in 0..vp.offset_y {
            let row_start = y * stride * 4;
            for x in 0..width {
                let idx = row_start + x * 4;
                for b in 0..4 {
                    assert_eq!(
                        dest_part[idx + b],
                        SENTINEL,
                        "{step_name}: Top margin corrupted at ({x},{y})"
                    );
                }
            }
        }
        // Assert bottom margin sentinels intact
        for y in (vp.offset_y + vp.pix_h)..height {
            let row_start = y * stride * 4;
            for x in 0..width {
                let idx = row_start + x * 4;
                for b in 0..4 {
                    assert_eq!(
                        dest_part[idx + b],
                        SENTINEL,
                        "{step_name}: Bottom margin corrupted at ({x},{y})"
                    );
                }
            }
        }
        // Assert stride padding sentinels intact
        for y in 0..height {
            let pad_start = (y * stride + width) * 4;
            let pad_end = (y * stride + stride) * 4;
            for byte in dest_part[pad_start..pad_end].iter() {
                assert_eq!(
                    *byte, SENTINEL,
                    "{step_name}: Stride padding corrupted on row {y}"
                );
            }
        }
    };

    // Transition 1: Initialization & banner
    term.reset();
    edit.clear();
    term.set_colors(11, 0);
    term.write_str("AIOS Transition Test Suite\n");
    let init_dmg = Damage::full(COLS, ROWS);
    apply_partial(&term, init_dmg, &mut off_partial, &mut dest_partial);
    apply_oracle(&term, &mut off_oracle, &mut dest_oracle);
    assert_sentinels_and_oracle(&dest_partial, &dest_oracle, "Transition 1 (Banner)");

    // Transition 2: Prompt restoration
    term.set_colors(10, 0);
    let mut prompt_dmg = Damage::none();
    for byte in b"aios> " {
        prompt_dmg = prompt_dmg.union(edit.write_output(&mut term, *byte));
    }
    term.set_colors(7, 0);
    apply_partial(&term, prompt_dmg, &mut off_partial, &mut dest_partial);
    apply_oracle(&term, &mut off_oracle, &mut dest_oracle);
    assert_sentinels_and_oracle(&dest_partial, &dest_oracle, "Transition 2 (Prompt)");

    // Transition 3: Standard single character insert ('echo')
    for ch in "echo".chars() {
        let d = edit.insert_char(&mut term, ch);
        assert_eq!(d.cells, 1);
        apply_partial(&term, d, &mut off_partial, &mut dest_partial);
        apply_oracle(&term, &mut off_oracle, &mut dest_oracle);
        assert_sentinels_and_oracle(&dest_partial, &dest_oracle, "Transition 3 (Insert)");
    }

    // Transition 4: Rejected insert (past 128 mark cap)
    // First fill to 128 characters
    for _ in 0..(128 - 4) {
        let d = edit.insert_char(&mut term, 'x');
        apply_partial(&term, d, &mut off_partial, &mut dest_partial);
        apply_oracle(&term, &mut off_oracle, &mut dest_oracle);
    }
    // 129th insert must be rejected with Damage::none()
    let d_rejected = edit.insert_char(&mut term, '!');
    assert!(d_rejected.is_empty());
    let blitted = apply_partial(&term, d_rejected, &mut off_partial, &mut dest_partial);
    assert!(
        !blitted,
        "Clean frame must not issue any blit on rejected insert!"
    );

    // Transition 5: Backspace of inserted characters
    for _ in 0..10 {
        let d = edit.backspace(&mut term);
        apply_partial(&term, d, &mut off_partial, &mut dest_partial);
        apply_oracle(&term, &mut off_oracle, &mut dest_oracle);
        assert_sentinels_and_oracle(&dest_partial, &dest_oracle, "Transition 5 (Backspace)");
    }

    // Transition 6: Tab insertion (deferred cursor mark)
    // Clear line back to prompt
    for _ in 0..114 {
        let d = edit.backspace(&mut term);
        apply_partial(&term, d, &mut off_partial, &mut dest_partial);
        apply_oracle(&term, &mut off_oracle, &mut dest_oracle);
    }
    let d_tab = edit.insert_tab(&mut term);
    apply_partial(&term, d_tab, &mut off_partial, &mut dest_partial);
    apply_oracle(&term, &mut off_oracle, &mut dest_oracle);
    assert_sentinels_and_oracle(&dest_partial, &dest_oracle, "Transition 6 (Tab)");

    // Transition 7: Wrapped line insert (74 characters to reach column 80 and wrap onto row 2)
    for _ in 0..74 {
        let d = edit.insert_char(&mut term, 'w');
        apply_partial(&term, d, &mut off_partial, &mut dest_partial);
        apply_oracle(&term, &mut off_oracle, &mut dest_oracle);
    }
    assert_sentinels_and_oracle(&dest_partial, &dest_oracle, "Transition 7 (Wrap)");

    // Transition 8: Wrapped backspace erasing across row boundary
    for _ in 0..15 {
        let d = edit.backspace(&mut term);
        apply_partial(&term, d, &mut off_partial, &mut dest_partial);
        apply_oracle(&term, &mut off_oracle, &mut dest_oracle);
    }
    assert_sentinels_and_oracle(
        &dest_partial,
        &dest_oracle,
        "Transition 8 (Wrapped Backspace)",
    );

    // Transition 9: Newline WITHOUT scroll (cursor on row 1 < 23)
    let d_nl = edit.break_line(&mut term);
    assert!(
        d_nl.is_empty(),
        "Newline without scroll must produce empty damage!"
    );
    let blitted_nl = apply_partial(&term, d_nl, &mut off_partial, &mut dest_partial);
    assert!(!blitted_nl, "Newline without scroll must issue ZERO blits!");

    // Transition 10: Newline with prompt restoration
    term.set_colors(10, 0);
    let mut prompt2_dmg = Damage::none();
    for byte in b"aios> " {
        prompt2_dmg = prompt2_dmg.union(edit.write_output(&mut term, *byte));
    }
    term.set_colors(7, 0);
    apply_partial(&term, prompt2_dmg, &mut off_partial, &mut dest_partial);
    apply_oracle(&term, &mut off_oracle, &mut dest_oracle);
    assert_sentinels_and_oracle(
        &dest_partial,
        &dest_oracle,
        "Transition 10 (Prompt after newline)",
    );

    // Transition 11: Output text filling down to row 23
    for row in 0..22 {
        term.set_colors(15, 0);
        let mut row_dmg = Damage::none();
        for b in format!("Log row {row}\n").bytes() {
            row_dmg = row_dmg.union(edit.write_output(&mut term, b));
        }
        apply_partial(&term, row_dmg, &mut off_partial, &mut dest_partial);
        apply_oracle(&term, &mut off_oracle, &mut dest_oracle);
    }
    assert_sentinels_and_oracle(&dest_partial, &dest_oracle, "Transition 11 (Fill rows)");

    // Transition 12: Last-row scroll
    let d_scroll = edit.break_line(&mut term);
    assert!(d_scroll.full, "Last-row newline must produce full damage!");
    apply_partial(&term, d_scroll, &mut off_partial, &mut dest_partial);
    apply_oracle(&term, &mut off_oracle, &mut dest_oracle);
    assert_sentinels_and_oracle(
        &dest_partial,
        &dest_oracle,
        "Transition 12 (Last-row scroll)",
    );

    // Transition 13: Post-submit prompt restoration on row 23
    term.set_colors(10, 0);
    let mut prompt_last_dmg = Damage::none();
    for byte in b"aios> " {
        prompt_last_dmg = prompt_last_dmg.union(edit.write_output(&mut term, *byte));
    }
    term.set_colors(7, 0);
    apply_partial(&term, prompt_last_dmg, &mut off_partial, &mut dest_partial);
    apply_oracle(&term, &mut off_oracle, &mut dest_oracle);
    assert_sentinels_and_oracle(&dest_partial, &dest_oracle, "Transition 13 (Bottom prompt)");

    // Transition 14: Terminal reset & clear
    term.reset();
    edit.clear();
    let clear_dmg = Damage::full(COLS, ROWS);
    apply_partial(&term, clear_dmg, &mut off_partial, &mut dest_partial);
    apply_oracle(&term, &mut off_oracle, &mut dest_oracle);
    assert_sentinels_and_oracle(&dest_partial, &dest_oracle, "Transition 14 (Clear & Reset)");
}

#[test]
fn test_stage_timing_and_responsiveness_distributions() {
    use std::time::Instant;

    let width = 1280;
    let height = 800;
    let stride = 1280;
    let size = stride * height * 4;

    let desc = FramebufferDescriptor::new(width, height, stride, PixelFormat::Bgr, 0x1000, size);
    let mut mem = vec![0u8; size];
    let mut surf = unsafe { FramebufferSurface::new(&desc, mem.as_mut_ptr()) };

    let off = vec![0xAABBCCDDu32; width * 384];

    // Collect 50 samples for each operation
    const SAMPLES: usize = 50;

    let mut samples_cell = Vec::with_capacity(SAMPLES);
    for _ in 0..SAMPLES {
        let t0 = Instant::now();
        let _ = surf.blit_subrect(&off, width, SubRect::new(0, 0, 16, 16), 0, 208);
        samples_cell.push(t0.elapsed().as_nanos());
    }

    let mut samples_row = Vec::with_capacity(SAMPLES);
    for _ in 0..SAMPLES {
        let t0 = Instant::now();
        let _ = surf.blit_subrect(&off, width, SubRect::new(0, 0, width, 16), 0, 208);
        samples_row.push(t0.elapsed().as_nanos());
    }

    let mut samples_full = Vec::with_capacity(SAMPLES);
    for _ in 0..SAMPLES {
        let t0 = Instant::now();
        let _ = surf.blit_subrect(&off, width, SubRect::new(0, 0, width, 384), 0, 208);
        samples_full.push(t0.elapsed().as_nanos());
    }

    let compute_stats = |mut arr: Vec<u128>| -> (f64, f64, f64, f64) {
        arr.sort_unstable();
        let n = arr.len();
        let min = arr[0] as f64 / 1000.0;
        let p50 = arr[n / 2] as f64 / 1000.0;
        let p95 = arr[(n * 95) / 100] as f64 / 1000.0;
        let max = arr[n - 1] as f64 / 1000.0;
        (min, p50, p95, max)
    };

    let (c_min, c_p50, c_p95, c_max) = compute_stats(samples_cell);
    let (r_min, r_p50, r_p95, r_max) = compute_stats(samples_row);
    let (f_min, f_p50, f_p95, f_max) = compute_stats(samples_full);

    println!(
        "\n================ STAGE TIMING & RESPONSIVENESS DISTRIBUTIONS ================\n\
         Workload          | Bytes (B)   | min (µs)   | p50 (µs)   | p95 (µs)   | max (µs)   | Speedup (p50)\n\
         Single Cell (16x) | {:>11} | {:>10.2} | {:>10.2} | {:>10.2} | {:>10.2} | {:>12.1}x\n\
         Single Row (1280) | {:>11} | {:>10.2} | {:>10.2} | {:>10.2} | {:>10.2} | {:>12.1}x\n\
         Full Screen (384) | {:>11} | {:>10.2} | {:>10.2} | {:>10.2} | {:>10.2} |         1.0x\n\
         ============================================================================",
        1024, c_min, c_p50, c_p95, c_max, f_p50 / c_p50.max(0.001),
        81920, r_min, r_p50, r_p95, r_max, f_p50 / r_p50.max(0.001),
        1966080, f_min, f_p50, f_p95, f_max,
    );

    // Assert that single cell is strictly faster than single row, and row faster than full
    assert!(c_p50 < r_p50, "Single cell p50 must be faster than row p50");
    assert!(r_p50 < f_p50, "Single row p50 must be faster than full p50");
}

#[test]
fn acquire_miss_names_set_failure_apart_from_an_empty_list_and_a_bad_format() {
    use fallback::{
        descriptor_visible, fallback_reason, miss_for, state_after_map_failure, state_for_miss,
        AcquireMiss, LiveReject, ModeSet, STATE_ABOVE_CAP, STATE_ABSENT, STATE_ADDRESS_OVERFLOW,
        STATE_BUFFER_TOO_SMALL, STATE_LAYOUT_NONE, STATE_NULL_BASE, STATE_READY,
        STATE_SET_MODE_FAILED, STATE_SIZE_OVERFLOW, STATE_STRIDE_TOO_SMALL,
        STATE_UNSUPPORTED_FORMAT, STATE_ZERO_SIZE, REASON_ABOVE_CAP, REASON_ADDRESS_OVERFLOW,
        REASON_BUFFER_TOO_SMALL, REASON_LAYOUT_NONE, REASON_LEFT_UNUSABLE, REASON_MAP_FAILED,
        REASON_NULL_BASE, REASON_SET_MODE_FAILED, REASON_SIZE_OVERFLOW, REASON_STRIDE_TOO_SMALL,
        REASON_UNSUPPORTED_FORMAT, REASON_ZERO_SIZE,
    };

    // A fitting mode was offered, set_mode failed, and the mode left current
    // is above the cap. That is not the cap sentence.
    let set_failed = miss_for(LiveReject::AboveCap, true, ModeSet::Failed);
    assert_eq!(set_failed, AcquireMiss::SetModeFailed);
    let set_state = state_for_miss(set_failed);
    assert_eq!(set_state, STATE_SET_MODE_FAILED);
    let set_reason = fallback_reason(set_state).expect("a failed set has a sentence");
    assert_eq!(set_reason, REASON_SET_MODE_FAILED);
    assert!(!set_reason.contains(REASON_ABOVE_CAP));
    assert!(!descriptor_visible(set_state));
    // A geometry error on the leftover mode does not relabel the failed set.
    assert_eq!(
        miss_for(
            LiveReject::from_error(FramebufferError::StrideSmallerThanWidth),
            true,
            ModeSet::Failed
        ),
        AcquireMiss::SetModeFailed
    );

    // The leftover format does not relabel a failed set as an empty list.
    assert_eq!(
        miss_for(LiveReject::UnsupportedFormat, true, ModeSet::Failed),
        AcquireMiss::SetModeFailed
    );

    // Current mode is not RGB/BGR and no offered mode fits: not the quiet no-GOP state.
    let unsupported = miss_for(LiveReject::UnsupportedFormat, false, ModeSet::NotCalled);
    assert_eq!(unsupported, AcquireMiss::UnsupportedFormat);
    let unsupported_state = state_for_miss(unsupported);
    assert_eq!(unsupported_state, STATE_UNSUPPORTED_FORMAT);
    assert_ne!(unsupported_state, STATE_ABSENT);
    assert_eq!(
        fallback_reason(unsupported_state),
        Some(REASON_UNSUPPORTED_FORMAT)
    );
    assert!(!descriptor_visible(unsupported_state));

    // Each geometry check has its own sentence. These used to share one.
    for (error, miss, state, reason) in [
        (
            FramebufferError::ZeroDimension,
            AcquireMiss::ZeroSize,
            STATE_ZERO_SIZE,
            REASON_ZERO_SIZE,
        ),
        (
            FramebufferError::AboveDesktopCap,
            AcquireMiss::AboveCap,
            STATE_ABOVE_CAP,
            REASON_ABOVE_CAP,
        ),
        (
            FramebufferError::StrideSmallerThanWidth,
            AcquireMiss::StrideTooSmall,
            STATE_STRIDE_TOO_SMALL,
            REASON_STRIDE_TOO_SMALL,
        ),
        (
            FramebufferError::ArithmeticOverflow,
            AcquireMiss::SizeOverflow,
            STATE_SIZE_OVERFLOW,
            REASON_SIZE_OVERFLOW,
        ),
        (
            FramebufferError::LayoutNone,
            AcquireMiss::LayoutNone,
            STATE_LAYOUT_NONE,
            REASON_LAYOUT_NONE,
        ),
    ] {
        let got = miss_for(LiveReject::from_error(error), false, ModeSet::NotCalled);
        assert_eq!(got, miss, "{error:?}");
        assert_eq!(state_for_miss(got), state);
        assert_eq!(fallback_reason(state), Some(reason));
        assert!(!descriptor_visible(state));
        assert_ne!(state, STATE_ABSENT);
        assert_ne!(reason, REASON_SET_MODE_FAILED);
    }

    let left = miss_for(LiveReject::AboveCap, true, ModeSet::ReportedOk);
    assert_eq!(left, AcquireMiss::LeftUnusable);
    let left_reason = fallback_reason(state_for_miss(left)).expect("a bad read-back has a sentence");
    assert_eq!(left_reason, REASON_LEFT_UNUSABLE);
    assert!(!left_reason.contains(REASON_ABOVE_CAP));
    assert!(!left_reason.contains("set mode failed"));
    assert!(!descriptor_visible(state_for_miss(left)));
    assert_eq!(
        miss_for(
            LiveReject::from_error(FramebufferError::ZeroDimension),
            true,
            ModeSet::ReportedOk
        ),
        AcquireMiss::LeftUnusable
    );

    // A fitting offer still wins when the leftover error is a buffer check.
    for error in [
        FramebufferError::BufferSizeTooSmall {
            required: 4,
            actual: 0,
        },
        FramebufferError::NullAddress,
        FramebufferError::AddressOverflow,
    ] {
        assert_eq!(
            miss_for(LiveReject::from_error(error), true, ModeSet::Failed),
            AcquireMiss::SetModeFailed,
            "{error:?}"
        );
        assert_eq!(
            miss_for(LiveReject::from_error(error), true, ModeSet::ReportedOk),
            AcquireMiss::LeftUnusable,
            "{error:?}"
        );
    }

    for (error, miss, state, reason) in [
        (
            FramebufferError::BufferSizeTooSmall {
                required: 4,
                actual: 0,
            },
            AcquireMiss::BufferTooSmall,
            STATE_BUFFER_TOO_SMALL,
            REASON_BUFFER_TOO_SMALL,
        ),
        (
            FramebufferError::NullAddress,
            AcquireMiss::NullBase,
            STATE_NULL_BASE,
            REASON_NULL_BASE,
        ),
        (
            FramebufferError::AddressOverflow,
            AcquireMiss::AddressOverflow,
            STATE_ADDRESS_OVERFLOW,
            REASON_ADDRESS_OVERFLOW,
        ),
    ] {
        let got = miss_for(LiveReject::from_error(error), false, ModeSet::NotCalled);
        assert_eq!(got, miss, "{error:?}");
        assert_eq!(state_for_miss(got), state);
        assert_eq!(fallback_reason(state), Some(reason));
        assert!(!reason.contains(REASON_ABOVE_CAP));
        assert!(!reason.contains("set mode failed"));
        assert!(!descriptor_visible(state));
        assert_ne!(state, STATE_ABSENT);
    }

    for error in [
        FramebufferError::DeviceNotFound,
        FramebufferError::ProtocolOpenFailed,
    ] {
        let miss = miss_for(LiveReject::from_error(error), false, ModeSet::NotCalled);
        assert_eq!(
            miss,
            AcquireMiss::Quiet,
            "{error:?} stays quiet when no mode was selected"
        );
        assert_eq!(state_for_miss(miss), STATE_ABSENT);
        assert!(fallback_reason(STATE_ABSENT).is_none());
    }

    assert!(descriptor_visible(STATE_READY));
    assert!(fallback_reason(STATE_READY).is_none());
    let mapped = state_after_map_failure();
    assert_eq!(fallback_reason(mapped), Some(REASON_MAP_FAILED));
    assert!(!descriptor_visible(mapped));
    assert_ne!(mapped, STATE_ABSENT);
    assert_ne!(mapped, STATE_ZERO_SIZE);
    assert_ne!(mapped, STATE_ABOVE_CAP);
    assert_ne!(mapped, STATE_STRIDE_TOO_SMALL);
    assert_ne!(mapped, STATE_SIZE_OVERFLOW);
    assert_ne!(mapped, STATE_LAYOUT_NONE);
    assert_ne!(mapped, STATE_SET_MODE_FAILED);
    assert_ne!(mapped, STATE_UNSUPPORTED_FORMAT);
    assert_ne!(mapped, STATE_BUFFER_TOO_SMALL);
    assert_ne!(mapped, STATE_NULL_BASE);
    assert_ne!(mapped, STATE_ADDRESS_OVERFLOW);
}

#[test]
fn kernel_stores_the_classified_miss_and_prints_that_sentence() {
    fn compact(src: &str) -> String {
        src.chars().filter(|c| !c.is_whitespace()).collect()
    }
    let graphics = compact(include_str!("../../kernel/src/graphics/mod.rs"));
    let boot = compact(include_str!("../../kernel/src/graphics/boot.rs"));
    let main = include_str!("../../kernel/src/main.rs");
    let vmm = compact(include_str!("../../kernel/src/mm/vmm.rs"));

    assert_eq!(boot.matches("fallback::miss_for(").count(), 1);
    assert!(boot.contains("quiet(FramebufferError::DeviceNotFound)"));
    assert!(boot.contains("quiet(FramebufferError::ProtocolOpenFailed)"));
    assert!(!boot.contains("returnErr(rejected)"));
    assert!(graphics.contains("letstate=fallback::state_for_miss(failure.miss);"));
    assert!(graphics.contains("ifletSome(reason)=fallback::fallback_reason(state){"));
    assert!(graphics.contains(
        "info!(\"[GRAPHICS]{};serialconsoleonly({:?})\",reason,failure.error);"
    ));
    assert!(graphics.contains(
        "*FRAMEBUFFER.inner.get()=Some(desc);}STATE.store(fallback::STATE_READY,Ordering::Release);"
    ));
    assert!(graphics.contains(
        "STATE.store(fallback::state_after_map_failure(),Ordering::Release);"
    ));
    assert_eq!(graphics.matches("fallback::descriptor_visible(").count(), 2);
    assert!(graphics.contains("pubfnfallback_reason()->Option<&'staticstr>"));
    for literal in [
        "STATE.store(2",
        "STATE.store(3",
        "STATE.store(4",
        "STATE.store(5",
        "STATE.store(6",
        "STATE.store(7",
        "STATE.store(8",
    ] {
        assert!(!graphics.contains(literal), "{literal}");
    }
    assert!(graphics.contains("continuingheadless"));

    let boot_call = main
        .find("!desktop::session::boot()")
        .expect("the boot asks the session to start");
    let summary = main
        .find("no desktop session this boot")
        .expect("the neutral summary is in place");
    let span = &main[boot_call..summary];
    assert!(span.contains("logs its own cause"));
    assert!(!span.contains("rolls back without its own line"));
    assert!(span.contains("graphics::fallback_reason()"));
    assert!(span.contains("[DESKTOP] {}; serial console only"));
    assert!(span.find("graphics::fallback_reason()").unwrap() < span.find("logs its own cause").unwrap());

    assert!(vmm.contains("ifletErr(e)=crate::graphics::map_framebuffer(frame.start){"));
    assert!(vmm.contains("crate::graphics::disable_after_mapping_failure();"));
    assert!(!vmm.contains("map_framebuffer(frame.start)?;"));
}
