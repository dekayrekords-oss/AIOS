//! UEFI GOP discovery and framebuffer acquisition before ExitBootServices.
//!
//! The first handle is opened exclusively. When that open is refused, or the
//! handle has no usable mode, the remaining handles are tried in locate order
//! with the same checks. A refused exclusive open is not retried with
//! `GetProtocol`. When the current mode is already a keeper, it is stored as
//! read. Otherwise one listed mode is selected and set, and the descriptor is
//! built from a fresh `current_mode_info` and `frame_buffer` after that call.
//! A base or a size taken before `set_mode` is not stored. The exclusive
//! handle drops when the attempt returns, before the caller stores the
//! descriptor.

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

/// Open GOP, maybe change mode, and return the descriptor to store.
///
/// A handle that opens and yields a keeper does not locate the others. The
/// handle is a local. It is closed on every return path.
pub fn acquire_gop() -> Result<AcquiredGop, AcquireFailure> {
    let handle = boot::get_handle_for_protocol::<GraphicsOutput>()
        .map_err(|_| quiet(FramebufferError::DeviceNotFound))?;

    // The handle type is the firmware's in the kernel and the model's in the
    // host test. Expansion keeps `open_protocol_exclusive` on that type.
    macro_rules! open_one {
        ($candidate:expr) => {{
            match boot::open_protocol_exclusive::<GraphicsOutput>($candidate) {
                Ok(mut gop) => acquire_opened(&mut gop),
                Err(_) => Err(quiet(FramebufferError::ProtocolOpenFailed)),
            }
        }};
    }

    match open_one!(handle) {
        Ok(got) => Ok(got),
        Err(failure) => {
            let Ok(found) =
                boot::locate_handle_buffer(boot::SearchType::from_proto::<GraphicsOutput>())
            else {
                return Err(failure);
            };
            let mut last = failure;
            for candidate in found.iter().copied() {
                if candidate == handle {
                    continue;
                }
                // The sentence is the one `fallback_reason` already owns.
                report_refusal(&last);
                match open_one!(candidate) {
                    Ok(got) => return Ok(got),
                    Err(next) => last = next,
                }
            }
            Err(last)
        }
    }
}

/// The mode checks for one open protocol. Same body for every handle.
fn acquire_opened(gop: &mut GraphicsOutput) -> Result<AcquiredGop, AcquireFailure> {
    let rejected = match read_keeper(gop) {
        Ok(desc) => {
            return Ok(AcquiredGop {
                desc,
                reason: "current mode fits",
            });
        }
        Err(e) => e,
    };

    let Some(pick) = pick_mode(gop) else {
        // Nothing to set. The live mode is not a keeper, so store nothing.
        // The miss follows the live error: an unsupported format is not the
        // same sentence as a geometry miss, and each geometry check is named.
        return Err(reject(rejected, false, ModeSet::NotCalled));
    };

    if gop.set_mode(&pick).is_err() {
        // Do not assume the mode from before the call is still current.
        // A fitting mode was advertised, so a leftover geometry error
        // is a failed set, not an empty mode list.
        return accept_current(
            gop,
            "set mode failed; stored the mode firmware left current",
            ModeSet::Failed,
        );
    }

    match read_keeper(gop) {
        Ok(desc) => Ok(AcquiredGop {
            desc,
            reason: "set the largest fitting mode",
        }),
        Err(_) => accept_current(
            gop,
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

/// No GOP device stays quiet. An exclusive open the firmware refused is named.
fn quiet(error: FramebufferError) -> AcquireFailure {
    let miss = if error == FramebufferError::ProtocolOpenFailed {
        fallback::AcquireMiss::OpenRefused
    } else {
        fallback::AcquireMiss::Quiet
    };
    AcquireFailure { miss, error }
}

/// The serial sentence for a handle this boot is leaving behind.
fn report_refusal(failure: &AcquireFailure) {
    let state = fallback::state_for_miss(failure.miss);
    let Some(reason) = fallback::fallback_reason(state) else {
        return;
    };
    report_named(reason, failure.error);
}

#[cfg(not(test))]
fn report_named(reason: &'static str, error: FramebufferError) {
    log::info!(
        "[GRAPHICS] {} ({:?}); trying the next GOP handle",
        reason, error
    );
}

#[cfg(test)]
fn report_named(_reason: &'static str, _error: FramebufferError) {}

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
    supported_format(info).is_some() && geometry_fits(width, height, stride)
}

/// Accept only byte layouts the 32-bit framebuffer renderer already supports.
fn supported_format(info: &ModeInfo) -> Option<PixelFormat> {
    use uefi::proto::console::gop::PixelFormat as GopFormat;

    match info.pixel_format() {
        GopFormat::Rgb => Some(PixelFormat::Rgb),
        GopFormat::Bgr => Some(PixelFormat::Bgr),
        GopFormat::Bitmask => {
            let mask = info.pixel_bitmask()?;
            // The full reserved high byte also establishes a 32-bit element.
            // A zero or partial reserved mask is not an equivalent layout.
            match (mask.red, mask.green, mask.blue, mask.reserved) {
                (0x000000ff, 0x0000ff00, 0x00ff0000, 0xff000000) => Some(PixelFormat::Rgb),
                (0x00ff0000, 0x0000ff00, 0x000000ff, 0xff000000) => Some(PixelFormat::Bgr),
                _ => None,
            }
        }
        _ => None,
    }
}

/// First failing check: zero, then the 1280x800 cap, then stride, then
/// `stride * 4 * height`, then layout. A later check is not reported.
fn geometry_error(width: usize, height: usize, stride: usize) -> Option<FramebufferError> {
    if width == 0 || height == 0 {
        return Some(FramebufferError::ZeroDimension);
    }
    if width > MAX_SCREEN_W || height > MAX_SCREEN_H {
        return Some(FramebufferError::AboveDesktopCap);
    }
    if stride < width {
        return Some(FramebufferError::StrideSmallerThanWidth);
    }
    if stride
        .checked_mul(4)
        .and_then(|row| row.checked_mul(height))
        .is_none()
    {
        return Some(FramebufferError::ArithmeticOverflow);
    }
    if layout::compute(width, height).is_none() {
        return Some(FramebufferError::LayoutNone);
    }
    None
}

/// Resolution, stride, and desktop fit. The framebuffer base is not known yet.
fn geometry_fits(width: usize, height: usize, stride: usize) -> bool {
    geometry_error(width, height, stride).is_none()
}

/// Read the mode that is current now and accept it only when it is a keeper.
///
/// Pixel format is checked before `frame_buffer`, which refuses a blit-only
/// mode. The pointer and the size come from this call, not from an earlier one.
fn read_keeper(gop: &mut GraphicsOutput) -> Result<FramebufferDescriptor, FramebufferError> {
    let info = gop.current_mode_info();
    let (width, height) = info.resolution();
    let stride = info.stride();
    let format = supported_format(&info).ok_or(FramebufferError::UnsupportedFormat)?;
    if let Some(error) = geometry_error(width, height, stride) {
        return Err(error);
    }
    let mut fb = gop.frame_buffer();
    let phys_addr = fb.as_mut_ptr() as u64;
    let size_bytes = fb.size();
    let desc = FramebufferDescriptor::new(width, height, stride, format, phys_addr, size_bytes);
    desc.validate()?;
    Ok(desc)
}
