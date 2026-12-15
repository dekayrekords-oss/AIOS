// Generated into a separate CI integration target beside boot_frame.rs.
// The runner appends init_from_graphics and present directly from the kernel.
// Only the device, firmware, and allocator are simulated.
include!("boot_frame.rs");
#[path = "../../kernel/src/graphics/surface.rs"]
mod surface;

mod graphics {
    use super::{framebuffer::FramebufferDescriptor, surface::FramebufferSurface};
    use std::cell::RefCell;
    pub struct Display {
        pub desc: FramebufferDescriptor,
        pub pixels: Vec<u32>,
        pub available: bool,
    }
    thread_local! { pub static DISPLAY: RefCell<Option<Display>> = const { RefCell::new(None) }; }
    pub fn descriptor() -> Option<FramebufferDescriptor> {
        DISPLAY.with(|d| d.borrow().as_ref().map(|d| d.desc))
    }
    pub fn with_surface<R>(f: impl FnOnce(&mut FramebufferSurface<'_>) -> R) -> Option<R> {
        DISPLAY.with(|d| {
            let mut slot = d.borrow_mut();
            let dev = slot.as_mut()?;
            if !dev.available { return None; }
            assert!(dev.desc.size_bytes <= dev.pixels.len() * 4);
            // SAFETY: exclusively borrowed aligned u32 storage covers the validated descriptor.
            let mut surface = unsafe { FramebufferSurface::new(&dev.desc, dev.pixels.as_mut_ptr().cast()) };
            Some(f(&mut surface))
        })
    }
}

#[test]
fn padded_first_frame_retry_and_client_damage() {
    use aios_text_render::PixelFormat as Format;
    use graphics::DISPLAY;
    const W: usize = 1024;
    const H: usize = 768;
    const S: usize = W + 9;
    const GUARD: u32 = 0xdead_beef;
    assert_surface_drawing_helpers_keep_format_and_stride_padding();
    assert!(transfer::init_from_graphics().is_err());
    for (gop, expected) in [(PixelFormat::Bgr, Format::GOP_BGR), (PixelFormat::Rgb, Format::GOP_RGB)] {
        let mut pixels = vec![GUARD; S * H + 31];
        let m = Mode(ModeInfo(W, H, S, gop), pixels.as_mut_ptr() as usize, S * H * 4);
        let desc = run(m, vec![], false, 0).unwrap();
        DISPLAY.with(|d| d.replace(Some(graphics::Display { desc, pixels, available: false })));
        assert!(matches!(transfer::init_from_graphics(), Ok(wm::Startup::New)));
        wm::set_cursor_visible(false);
        let win = wm::create_window("Frame", wm::Rect::new(37, 59, 240, 160)).unwrap();
        let client = wm::window_client_rect(win).unwrap();
        assert_eq!(transfer::present(), 0);
        DISPLAY.with(|d| {
            let mut state = d.borrow_mut();
            let dev = state.as_mut().unwrap();
            assert!(dev.pixels.iter().all(|p| *p == GUARD));
            dev.available = true;
        });
        for pass in 0..2 {
            if pass == 1 {
                wm::with_window_surface(win, |s| s.fill_rect(0, 0, 4, 4, 0x0012_3456)).unwrap();
                assert!(wm::damage_window(win));
            }
            let count = transfer::present();
            if pass == 0 { assert_eq!(count, W * H); } else { assert!(count > 0 && count < W * H); }
            assert_eq!(transfer::present(), 0);
            DISPLAY.with(|d| {
                let state = d.borrow();
                let output = &state.as_ref().unwrap().pixels;
                wm::with_back_buffer(|back, screen| {
                    assert!(screen.format == expected);
                    for row in 0..H {
                        assert_eq!(&output[row*S..row*S+W], &back[row*W..(row+1)*W]);
                        assert!(output[row*S+W..(row+1)*S].iter().all(|v| *v == GUARD));
                    }
                }).unwrap();
                assert!(output[S*H..].iter().all(|v| *v == GUARD));
                if pass == 1 { assert_eq!(output[client.y as usize*S+client.x as usize], 0x0012_3456); }
            });
        }
        wm::dispose_owned().unwrap();
        DISPLAY.with(|d| d.take());
    }
}

fn assert_surface_drawing_helpers_keep_format_and_stride_padding() {
    use framebuffer::{FramebufferDescriptor, PixelFormat as FbFormat};
    use surface::{Color, FramebufferSurface, SubRect};
    const W: usize = 100;
    const H: usize = 100;
    const S: usize = W + 4;
    const GUARD: u32 = 0xdead_beef;
    let mut pixels = vec![GUARD; S * H];
    let desc = FramebufferDescriptor::new(
        W, H, S, FbFormat::Bgr, pixels.as_mut_ptr() as u64, pixels.len() * 4,
    );
    desc.validate().unwrap();
    // SAFETY: the aligned u32 allocation covers the validated descriptor for this borrow.
    let mut surface = unsafe { FramebufferSurface::new(&desc, pixels.as_mut_ptr().cast()) };
    surface.draw_diagnostic_pattern();
    assert_eq!(surface.get_pixel(0, 0), Some(Color::WHITE));
    assert_eq!(surface.get_pixel(W, 0), None);
    surface.put_pixel(0, 0, Color::RED);
    surface.put_pixel(W, 0, Color::BLUE);
    assert_eq!(surface.get_pixel(0, 0), Some(Color::RED));

    let source = [
        Color::BLACK.to_pixel_val(FbFormat::Bgr),
        Color::WHITE.to_pixel_val(FbFormat::Bgr),
        Color::CYAN.to_pixel_val(FbFormat::Bgr),
        Color::MAGENTA.to_pixel_val(FbFormat::Bgr),
    ];
    assert_eq!(surface.blit_rows(&source, 2, SubRect::new(0, 1, 2, 1), 0, 0), 2);
    assert_eq!(surface.get_pixel(0, 1), Some(Color::CYAN));
    assert_eq!(surface.get_pixel(1, 1), Some(Color::MAGENTA));
    assert_eq!(surface.blit_rect(&source, 2, 2, 2, 2, 2), 4);
    for (x, y, color) in [
        (2, 2, Color::BLACK),
        (3, 2, Color::WHITE),
        (2, 3, Color::CYAN),
        (3, 3, Color::MAGENTA),
    ] {
        assert_eq!(surface.get_pixel(x, y), Some(color));
    }
    drop(surface);
    for row in 0..H {
        assert!(pixels[row*S+W..(row+1)*S].iter().all(|pixel| *pixel == GUARD));
    }
}

mod transfer {
    use super::{graphics, surface::SubRect, framebuffer::PixelFormat as GopFormat, wm};
    use aios_text_render::PixelFormat as CrateFormat;
    use wm::{ScreenInfo, HEAP_PIXELS as PMM_PIXELS};
    include!(env!("AIOS_TRANSFER_SOURCE"));
}
