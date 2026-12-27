//! Kernel glue: the pure window manager ([`crate::desktop::wm`]) on one side,
//! the GOP framebuffer ([`crate::graphics`]) on the other.
//!
//! This is the **only** place the desktop enters `graphics::with_surface`, and
//! it exists so that the window manager itself can stay device-free and
//! host-testable. It obeys the framebuffer rules:
//!
//! * **G1** — nothing logs while the device lock is held. `present` prints
//!   nothing at all.
//! * **G2** — nothing allocates while the lock is held. `wm::compose` renders
//!   into ordinary memory and returns rectangles *before* the lock is taken;
//!   inside the closure the glue only blits words that already exist.
//! * **G3** — `with_surface` disables interrupts around the lock itself.

use aios_text_render::PixelFormat as CrateFormat;

use crate::desktop::wm::{self, PixelAllocator, PixelBuf, ScreenInfo};
use crate::graphics::{self, surface::SubRect, PixelFormat as GopFormat};

#[cfg(all(target_os = "uefi", target_arch = "x86_64"))]
#[path = "scanout.rs"]
mod scanout;
#[cfg(all(target_os = "uefi", target_arch = "x86_64"))]
#[path = "scanout_device.rs"]
pub(super) mod scanout_device;

// Shared with host desktop tests so they exercise the exact PMM pixel allocator.
include!("pmm_pixels.rs");

// The guest check lives beside this file rather than under `desktop::mod`,
// which another agent is editing on this branch; it can move to
// `pub mod guest_test;` there once the session lands.
#[path = "guest_test.rs"]
pub mod guest_test;

/// Bring up the compositor from the framebuffer the kernel already acquired.
///
/// Maps the GOP descriptor to [`wm::ScreenInfo`] (`Bgr` → `PixelFormat::GOP_BGR`,
/// `Rgb` → `PixelFormat::GOP_RGB`), allocates the back buffer and marks the
/// whole screen damaged. Returns `Err` with a static reason when there is no
/// framebuffer or when the compositor refuses the screen.
/// Bring the compositor up from the stored GOP descriptor, reporting whether
/// it was installed by this call.
///
/// The ownership answer is what makes a failed session boot transactional:
/// only the attempt that installed the compositor may dispose it (the
/// first-present rollback design, item 1).
pub fn init_from_graphics() -> Result<wm::Startup, &'static str> {
    let Some(desc) = graphics::descriptor() else {
        return Err("no GOP framebuffer");
    };
    let format = match desc.format {
        GopFormat::Bgr => CrateFormat::GOP_BGR,
        GopFormat::Rgb => CrateFormat::GOP_RGB,
    };
    wm::init_with_ownership(
        ScreenInfo::new(desc.width, desc.height, format),
        &PMM_PIXELS,
    )
    .map_err(|e| match e {
        // The back buffer and every client surface come from the frame
        // allocator, so a refusal here is the machine's memory, not the
        // screen the firmware chose: saying "size or format" would send the
        // next reader hunting a mode problem that does not exist.
        wm::WmError::OutOfMemory => "compositor could not allocate the back buffer",
        wm::WmError::ScreenTooLarge => "compositor refused this screen (size)",
        wm::WmError::AlreadyInitialised => "a compositor for another screen is installed",
        _ => "compositor refused to start",
    })
}

/// Recomposite the damaged regions and blit them to the framebuffer.
///
/// Returns the logical damage pixels presented, excluding any hidden page
/// repair. Returns `0` when nothing
/// was damaged or the compositor is not up. Safe to call as often as the
/// caller likes — an empty damage list costs one comparison and no lock.
pub fn present() -> usize {
    let presented = wm::compose_and_present(|report, back, screen| {
        graphics::with_surface(|hw| {
            #[cfg(all(target_os = "uefi", target_arch = "x86_64"))]
            if let Some(logical) = scanout_device::present(report, back, screen) {
                return logical;
            }
            let mut total = 0usize;
            for rect in report.rects() {
                total += hw.blit_subrect(
                    back,
                    screen.width,
                    SubRect::new(rect.x, rect.y, rect.w, rect.h),
                    rect.x,
                    rect.y,
                );
            }
            total
        })
        .unwrap_or(0)
    });
    #[cfg(all(target_os = "uefi", target_arch = "x86_64"))]
    scanout_device::report();
    presented
}
