// Generated into a separate CI integration target beside boot_frame.rs.
// The runner appends init_from_graphics and present directly from the kernel.
// Only the device, firmware, and allocator are simulated.
include!("boot_frame.rs");
#[path = "../../kernel/src/graphics/surface.rs"]
mod surface;

mod graphics {
    use super::{framebuffer::FramebufferDescriptor, surface::FramebufferSurface};
    use std::cell::{Cell, RefCell};
    pub struct Display {
        pub desc: FramebufferDescriptor,
        pub pixels: Vec<u32>,
        pub available: bool,
    }
    thread_local! {
        pub static DISPLAY: RefCell<Option<Display>> = const { RefCell::new(None) };
        pub static SURFACE_CALLS: Cell<usize> = const { Cell::new(0) };
    }
    pub fn descriptor() -> Option<FramebufferDescriptor> {
        DISPLAY.with(|d| d.borrow().as_ref().map(|d| d.desc))
    }
    pub fn with_surface<R>(f: impl FnOnce(&mut FramebufferSurface<'_>) -> R) -> Option<R> {
        SURFACE_CALLS.with(|n| n.set(n.get() + 1));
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

/// A `PixelAllocator` that refuses every buffer: the frame allocator on a
/// machine that cannot serve the compositor's back buffer. The refusal has to
/// reach the boot log as what it is.
struct NoPixels;
impl wm::PixelAllocator for NoPixels {
    fn alloc(&self, _words: usize) -> Option<wm::PixelBuf> {
        None
    }

    unsafe fn free(&self, _buf: wm::PixelBuf) {}
}

/// The same extracted transfer path, bound to an allocator that refuses, so
/// every refusal `init_from_graphics` reports is the real one the boot log
/// prints.
mod refused_transfer {
    use super::{framebuffer::PixelFormat as GopFormat, graphics, surface::SubRect, wm, NoPixels};
    use aios_text_render::PixelFormat as CrateFormat;
    use wm::ScreenInfo;

    static PMM_PIXELS: NoPixels = NoPixels;

    include!(env!("AIOS_TRANSFER_SOURCE"));
}

/// Every refusal the compositor install can answer is reported with its real
/// cause, through the extracted `init_from_graphics` itself: a machine that
/// cannot serve the back buffer says so instead of blaming the screen, an
/// installed compositor names the other screen, and a refused borrow stays
/// honest. Only a machine with no framebuffer at all is silent, which is what
/// the desktop boot's own headless path is.
#[test]
fn the_compositor_refusal_names_the_real_cause() {
    use aios_text_render::PixelFormat as Format;
    use framebuffer::{FramebufferDescriptor, PixelFormat as FbFormat};
    use graphics::DISPLAY;
    use wm::ScreenInfo;
    const W: usize = 1024;
    const H: usize = 768;

    // Stage `width x height` as this machine's GOP framebuffer.
    let stage = |width: usize, height: usize| {
        let pixels = vec![0u32; width * height + 31];
        let desc = FramebufferDescriptor::new(
            width,
            height,
            width,
            FbFormat::Bgr,
            4096,
            width * height * 4,
        );
        DISPLAY.with(|d| {
            d.replace(Some(graphics::Display {
                desc,
                pixels,
                available: false,
            }))
        });
    };

    // No GOP framebuffer at all: the reason names the machine, not the screen.
    DISPLAY.with(|d| d.replace(None));
    assert_eq!(
        refused_transfer::init_from_graphics().unwrap_err(),
        "no GOP framebuffer"
    );

    // A screen past the window manager's ceiling: memory is not the problem.
    stage(wm::MAX_SCREEN_W + 1, H);
    assert_eq!(
        refused_transfer::init_from_graphics().unwrap_err(),
        "compositor refused this screen (size)"
    );

    // The case the boot log used to blame on the screen: the back buffer comes
    // from the frame allocator, so a refusal there is the machine's memory.
    stage(W, H);
    assert_eq!(
        refused_transfer::init_from_graphics().unwrap_err(),
        "compositor could not allocate the back buffer"
    );

    // A compositor for another screen is already installed: adopting it is
    // refused, and the reason says whose it is.
    assert!(matches!(
        wm::init_with_ownership(ScreenInfo::new(800, 600, Format::GOP_RGB), &wm::HEAP_PIXELS),
        Ok(wm::Startup::New)
    ));
    assert_eq!(
        refused_transfer::init_from_graphics().unwrap_err(),
        "a compositor for another screen is installed"
    );
    wm::dispose_owned().unwrap();

    // A live borrow refuses the install outright; the reason is the refusal,
    // not a guess about why.
    assert!(matches!(
        wm::init_with_ownership(ScreenInfo::new(W, H, Format::GOP_BGR), &wm::HEAP_PIXELS),
        Ok(wm::Startup::New)
    ));
    wm::with_back_buffer(|_, _| {
        assert_eq!(
            refused_transfer::init_from_graphics().unwrap_err(),
            "compositor refused to start"
        );
    })
    .unwrap();
    wm::dispose_owned().unwrap();
    DISPLAY.with(|d| d.take());
}

/// For the `init_from_graphics` refusals that leave no compositor installed
/// (missing GOP descriptor, screen past the WM ceiling, back-buffer OOM) and
/// for a refusal while an active borrow holds the compositor (`Busy`), calling
/// the real extracted `refused_transfer::present` reports zero transferred
/// pixels, never enters `graphics::with_surface`, and modifies zero rows and
/// zero bytes of an available in-memory framebuffer.
///
/// By contrast, `AlreadyInitialised` for a different screen preserves the
/// existing owner and its pending damage (`wm::init_with_ownership`), so a
/// later standalone `present()` may still draw for that existing owner and is
/// intentionally outside this zero-transfer contract.
#[test]
fn present_transfers_zero_bytes_and_rows_after_no_compositor_or_busy_init_refusals() {
    use aios_text_render::PixelFormat as Format;
    use framebuffer::{FramebufferDescriptor, PixelFormat as FbFormat};
    use graphics::{DISPLAY, SURFACE_CALLS};
    use std::cell::Cell;
    use wm::ScreenInfo;
    const W: usize = 1024;
    const H: usize = 768;
    const PAD: usize = 9;
    const TAIL: usize = 31;
    const GUARD: u32 = 0xdead_beef;

    let stage_available = |width: usize, height: usize, format: FbFormat| {
        let stride = width + PAD;
        let mut pixels = vec![GUARD; stride * height + TAIL];
        let desc = FramebufferDescriptor::new(
            width,
            height,
            stride,
            format,
            pixels.as_mut_ptr() as u64,
            stride * height * 4,
        );
        desc.validate().unwrap();
        DISPLAY.with(|d| {
            d.replace(Some(graphics::Display {
                desc,
                pixels,
                available: true,
            }));
        });
        SURFACE_CALLS.with(|n| n.set(0));
    };

    let assert_zero_transfer = |width: usize, height: usize| {
        let stride = width + PAD;
        assert_eq!(refused_transfer::present(), 0);
        assert_eq!(SURFACE_CALLS.with(Cell::get), 0);
        DISPLAY.with(|d| {
            let state = d.borrow();
            let dev = state.as_ref().expect("staged framebuffer remains mounted");
            assert!(dev.available);
            let dirty_rows = (0..height)
                .filter(|row| {
                    dev.pixels[*row * stride..(*row + 1) * stride]
                        .iter()
                        .any(|word| *word != GUARD)
                })
                .count();
            assert_eq!(dirty_rows, 0, "no scanline row or stride pad may change");
            let dirty_bytes = dev
                .pixels
                .iter()
                .flat_map(|word| (*word ^ GUARD).to_le_bytes())
                .filter(|byte| *byte != 0)
                .count();
            assert_eq!(dirty_bytes, 0, "zero bytes may transfer after no-compositor or busy init refusal");
        });
    };

    // 1. Headless machine (no GOP descriptor): no compositor installed, refusal reported, zero transfer.
    assert!(!wm::compositor_installed());
    DISPLAY.with(|d| d.replace(None));
    SURFACE_CALLS.with(|n| n.set(0));
    assert_eq!(
        refused_transfer::init_from_graphics(),
        Err("no GOP framebuffer")
    );
    assert!(!wm::compositor_installed());
    assert_eq!(refused_transfer::present(), 0);
    assert_eq!(SURFACE_CALLS.with(Cell::get), 0);

    // 2. Oversized screen (width or height past WM ceiling) with available GOP surface: no compositor installed.
    for (bad_w, bad_h) in [(wm::MAX_SCREEN_W + 1, H), (W, wm::MAX_SCREEN_H + 1)] {
        stage_available(bad_w, bad_h, FbFormat::Bgr);
        assert_eq!(
            refused_transfer::init_from_graphics(),
            Err("compositor refused this screen (size)")
        );
        assert!(!wm::compositor_installed());
        wm::damage_all();
        assert_zero_transfer(bad_w, bad_h);
    }

    // 3. Frame-allocator back-buffer OOM across both GOP formats with available surface: no compositor installed.
    for format in [FbFormat::Bgr, FbFormat::Rgb] {
        stage_available(W, H, format);
        assert_eq!(
            refused_transfer::init_from_graphics(),
            Err("compositor could not allocate the back buffer")
        );
        assert!(!wm::compositor_installed());
        wm::damage_all();
        assert_zero_transfer(W, H);
    }

    // 4. Active compositor borrow (Busy): refused init and present transfer nothing while the borrow is held.
    stage_available(W, H, FbFormat::Bgr);
    assert!(matches!(
        wm::init_with_ownership(ScreenInfo::new(W, H, Format::GOP_BGR), &wm::HEAP_PIXELS),
        Ok(wm::Startup::New)
    ));
    wm::with_back_buffer(|_, _| {
        assert_eq!(
            refused_transfer::init_from_graphics(),
            Err("compositor refused to start")
        );
        assert_zero_transfer(W, H);
    })
    .unwrap();
    wm::dispose_owned().unwrap();
    DISPLAY.with(|d| d.take());
    SURFACE_CALLS.with(|n| n.set(0));
}
