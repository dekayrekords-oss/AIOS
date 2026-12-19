//! UEFI GOP discovery and framebuffer acquisition before ExitBootServices.
//!
//! One open of the protocol. When the current mode is already a keeper, it
//! is stored as read. Otherwise one listed mode is selected and set, and the
//! descriptor is built from a fresh `current_mode_info` and `frame_buffer`
//! after that call. A base or a size taken before `set_mode` is not stored.
//! The exclusive handle drops when this function returns, before the caller
//! stores the descriptor.

use super::fallback::{self, AcquireFailure, LiveReject, ModeSet};
use super::framebuffer::{FramebufferDescriptor, FramebufferError, PixelFormat};
use crate::desktop::layout;
use crate::desktop::wm::{MAX_SCREEN_H, MAX_SCREEN_W};
use uefi::boot;
use uefi::proto::console::gop::{GraphicsOutput, Mode, ModeInfo};

/// A descriptor safe to store, plus the serial reason it was chosen.
pub struct AcquiredGop {
    pub desc: FramebufferDescriptor,
    pub reason: &'static str,
}

/// Open GOP once, maybe change mode, and return the descriptor to store.
///
/// The handle is a local. It is closed on every return path.
pub fn acquire_gop() -> Result<AcquiredGop, AcquireFailure> {
    let handle = boot::get_handle_for_protocol::<GraphicsOutput>()
        .map_err(|_| quiet(FramebufferError::DeviceNotFound))?;

    let mut gop = boot::open_protocol_exclusive::<GraphicsOutput>(handle)
        .map_err(|_| quiet(FramebufferError::ProtocolOpenFailed))?;

    let rejected = match read_keeper(&mut gop) {
        Ok(desc) => {
            return Ok(AcquiredGop {
                desc,
                reason: "current mode fits",
            });
        }
        Err(e) => e,
    };

    let Some(pick) = pick_mode(&gop) else {
        // Nothing to set. The live mode is not a keeper, so store nothing.
        // The miss follows the live error: an unsupported format is not the
        // same sentence as an RGB/BGR mode that does not fit.
        return Err(reject(rejected, false, ModeSet::NotCalled));
    };

    if gop.set_mode(&pick).is_err() {
        // Do not assume the mode from before the call is still current.
        // A fitting mode was advertised, so a leftover `DoesNotFitDesktop`
        // is a failed set, not an empty mode list.
        return accept_current(
            &mut gop,
            "set mode failed; stored the mode firmware left current",
            ModeSet::Failed,
        );
    }

    match read_keeper(&mut gop) {
        Ok(desc) => Ok(AcquiredGop {
            desc,
            reason: "set the largest fitting mode",
        }),
        Err(_) => accept_current(
            &mut gop,
            "post-set read was not a keeper; stored the next read",
            ModeSet::ReportedOk,
        ),
    }
}

/// Return the live mode when it is a keeper. Otherwise name why it was refused.
fn accept_current(
    gop: &mut GraphicsOutput,
    reason: &'static str,
    set: ModeSet,
) -> Result<AcquiredGop, AcquireFailure> {
    match read_keeper(gop) {
        Ok(desc) => Ok(AcquiredGop { desc, reason }),
        Err(e) => Err(reject(e, true, set)),
    }
}

/// No GOP device, or the protocol would not open. Quiet at the desktop gate.
fn quiet(error: FramebufferError) -> AcquireFailure {
    AcquireFailure {
        miss: fallback::AcquireMiss::Quiet,
        error,
    }
}

/// A mode was not stored. `miss_for` is the only classifier.
fn reject(error: FramebufferError, offered_fit: bool, set: ModeSet) -> AcquireFailure {
    AcquireFailure {
        miss: fallback::miss_for(LiveReject::from_error(error), offered_fit, set),
        error,
    }
}

/// Greatest pixel area, then the lowest mode index.
///
/// `GraphicsOutput::modes` walks indexes in order and skips a query that
/// fails, so the first mode of a given area is the lowest index.
fn pick_mode(gop: &GraphicsOutput) -> Option<Mode> {
    let mut best: Option<(u64, Mode)> = None;
    for mode in gop.modes() {
        let info = mode.info();
        if !mode_info_fits(info) {
            continue;
        }
        let (width, height) = info.resolution();
        let area = (width as u64).saturating_mul(height as u64);
        let replace = match best {
            Some((best_area, _)) => area > best_area,
            None => true,
        };
        if replace {
            best = Some((area, mode));
        }
    }
    best.map(|(_, mode)| mode)
}

fn mode_info_fits(info: &ModeInfo) -> bool {
    let (width, height) = info.resolution();
    let stride = info.stride();
    let rgb_or_bgr = matches!(
        info.pixel_format(),
        uefi::proto::console::gop::PixelFormat::Rgb
            | uefi::proto::console::gop::PixelFormat::Bgr
    );
    rgb_or_bgr && geometry_fits(width, height, stride)
}

/// Resolution, stride, and desktop fit. The framebuffer base is not known yet.
fn geometry_fits(width: usize, height: usize, stride: usize) -> bool {
    width > 0
        && height > 0
        && width <= MAX_SCREEN_W
        && height <= MAX_SCREEN_H
        && stride >= width
        && stride
            .checked_mul(4)
            .and_then(|row| row.checked_mul(height))
            .is_some()
        && layout::compute(width, height).is_some()
}

/// Read the mode that is current now and accept it only when it is a keeper.
///
/// Pixel format is checked before `frame_buffer`, which refuses a blit-only
/// mode. The pointer and the size come from this call, not from an earlier one.
fn read_keeper(gop: &mut GraphicsOutput) -> Result<FramebufferDescriptor, FramebufferError> {
    let info = gop.current_mode_info();
    let (width, height) = info.resolution();
    let stride = info.stride();
    let format = match info.pixel_format() {
        uefi::proto::console::gop::PixelFormat::Rgb => PixelFormat::Rgb,
        uefi::proto::console::gop::PixelFormat::Bgr => PixelFormat::Bgr,
        _ => return Err(FramebufferError::UnsupportedFormat),
    };
    if !geometry_fits(width, height, stride) {
        return Err(FramebufferError::DoesNotFitDesktop);
    }
    let mut fb = gop.frame_buffer();
    let phys_addr = fb.as_mut_ptr() as u64;
    let size_bytes = fb.size();
    let desc = FramebufferDescriptor::new(width, height, stride, format, phys_addr, size_bytes);
    desc.validate()?;
    Ok(desc)
}
