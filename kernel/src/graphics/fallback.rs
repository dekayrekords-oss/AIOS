//! Serial owner when the desktop cannot paint.
//!
//! `boot` asks `miss_for` which acquisition miss happened. The graphics
//! state stores that answer. `fallback_reason` is the sentence for it.
//! A quiet miss (no GOP device, or a device error that is not a named buffer
//! check) has no sentence, so it stays distinct from a mode the desktop
//! refused and from an exclusive open the firmware refused.

use super::framebuffer::FramebufferError;

/// `STATE` value once a descriptor is stored and may be painted.
pub const STATE_READY: u8 = 2;
/// No GOP, or an error that is not one of the named desktop misses.
pub const STATE_ABSENT: u8 = 3;
/// The kernel could not map a descriptor it had stored.
pub const STATE_MAP_FAILED: u8 = 5;
/// A fitting mode was selected, `set_mode` failed, and the mode left current is not a keeper.
pub const STATE_SET_MODE_FAILED: u8 = 6;
/// The current mode is not RGB or BGR, and no listed mode fits.
pub const STATE_UNSUPPORTED_FORMAT: u8 = 7;
/// `set_mode` reported success and the mode read back is still not a keeper.
pub const STATE_LEFT_UNUSABLE: u8 = 8;
/// Exclusive open of a GOP handle was refused. No descriptor was stored.
pub const STATE_OPEN_REFUSED: u8 = 9;
// State 4 was one sentence for every geometry miss. It is not stored.
/// The RGB/BGR mode has a zero width or height. Nothing was stored.
pub const STATE_ZERO_SIZE: u8 = 10;
/// The RGB/BGR mode is wider than 1280 or taller than 800. Nothing was stored.
pub const STATE_ABOVE_CAP: u8 = 11;
/// The RGB/BGR mode's stride is smaller than its width. Nothing was stored.
pub const STATE_STRIDE_TOO_SMALL: u8 = 12;
/// `stride * 4 * height` does not fit in `usize`. Nothing was stored.
pub const STATE_SIZE_OVERFLOW: u8 = 13;
/// The RGB/BGR mode is inside the ceiling, but `layout::compute` returned none.
pub const STATE_LAYOUT_NONE: u8 = 14;
/// The RGB/BGR mode fits, but the firmware byte size is below the mode. Nothing was stored.
pub const STATE_BUFFER_TOO_SMALL: u8 = 15;
/// The RGB/BGR mode fits, but the firmware base is null. Nothing was stored.
pub const STATE_NULL_BASE: u8 = 16;
/// The RGB/BGR mode fits, but the firmware base plus size overflows. Nothing was stored.
pub const STATE_ADDRESS_OVERFLOW: u8 = 17;

pub const REASON_ZERO_SIZE: &str = "mode width or height is zero";
pub const REASON_ABOVE_CAP: &str = "mode is above the 1280x800 desktop cap";
pub const REASON_STRIDE_TOO_SMALL: &str = "mode stride is smaller than its width";
pub const REASON_SIZE_OVERFLOW: &str = "mode stride times 4 times height overflows";
pub const REASON_LAYOUT_NONE: &str = "mode has no desktop layout";
pub const REASON_BUFFER_TOO_SMALL: &str = "framebuffer byte size is below the mode";
pub const REASON_NULL_BASE: &str = "framebuffer base is null";
pub const REASON_ADDRESS_OVERFLOW: &str = "framebuffer base plus size overflows";
pub const REASON_MAP_FAILED: &str = "framebuffer map failed";
pub const REASON_SET_MODE_FAILED: &str =
    "set mode failed; firmware left a mode the desktop cannot use";
pub const REASON_UNSUPPORTED_FORMAT: &str =
    "the current mode is not RGB/BGR and no offered mode fits the desktop";
pub const REASON_LEFT_UNUSABLE: &str = "the mode firmware left current is not a desktop mode";
pub const REASON_OPEN_REFUSED: &str = "the GOP exclusive open was refused";

/// Why a live mode was not stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LiveReject {
    UnsupportedFormat,
    ZeroSize,
    AboveCap,
    StrideTooSmall,
    SizeOverflow,
    LayoutNone,
    /// Firmware byte size is below the mode. Geometry already passed.
    BufferTooSmall,
    /// Firmware base is null. Geometry already passed.
    NullBase,
    /// Firmware base plus size overflows `u64`. Geometry already passed.
    AddressOverflow,
    /// A device error that is not a named buffer check.
    Other,
}

impl LiveReject {
    /// Classify the firmware error `read_keeper` returned.
    pub fn from_error(error: FramebufferError) -> Self {
        match error {
            FramebufferError::UnsupportedFormat => Self::UnsupportedFormat,
            FramebufferError::ZeroDimension => Self::ZeroSize,
            FramebufferError::AboveDesktopCap => Self::AboveCap,
            FramebufferError::StrideSmallerThanWidth => Self::StrideTooSmall,
            FramebufferError::ArithmeticOverflow => Self::SizeOverflow,
            FramebufferError::LayoutNone => Self::LayoutNone,
            FramebufferError::BufferSizeTooSmall { .. } => Self::BufferTooSmall,
            FramebufferError::NullAddress => Self::NullBase,
            FramebufferError::AddressOverflow => Self::AddressOverflow,
            FramebufferError::DeviceNotFound | FramebufferError::ProtocolOpenFailed => Self::Other,
        }
    }
}

/// What happened to the selected mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModeSet {
    /// No listed mode fit, so `set_mode` was not called.
    NotCalled,
    Failed,
    ReportedOk,
}

/// The acquisition outcome the graphics state records.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AcquireMiss {
    Quiet,
    ZeroSize,
    AboveCap,
    StrideTooSmall,
    SizeOverflow,
    LayoutNone,
    BufferTooSmall,
    NullBase,
    AddressOverflow,
    UnsupportedFormat,
    SetModeFailed,
    LeftUnusable,
    /// `open_protocol_exclusive` failed. Not a missing device and not a mode miss.
    OpenRefused,
}

/// A refused acquire: the miss the desktop names, plus the firmware error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AcquireFailure {
    pub miss: AcquireMiss,
    pub error: FramebufferError,
}

/// Classify a refused acquire.
///
/// A fitting advertised mode whose `set_mode` fails is `SetModeFailed` even
/// when the mode left current fails a geometry check. Each geometry check has
/// its own miss, and that miss is used only when no listed mode fits. An
/// unsupported current mode with no fitting offer is `UnsupportedFormat`, not
/// a quiet absence. A buffer check is named the same way, and only then: a
/// fitting offer whose set fails or reports ok stays `SetModeFailed` or
/// `LeftUnusable`.
pub fn miss_for(current: LiveReject, offered_fit: bool, set: ModeSet) -> AcquireMiss {
    match (offered_fit, set) {
        (true, ModeSet::Failed) => AcquireMiss::SetModeFailed,
        (true, ModeSet::ReportedOk) => AcquireMiss::LeftUnusable,
        (true, ModeSet::NotCalled) | (false, _) => match current {
            LiveReject::ZeroSize => AcquireMiss::ZeroSize,
            LiveReject::AboveCap => AcquireMiss::AboveCap,
            LiveReject::StrideTooSmall => AcquireMiss::StrideTooSmall,
            LiveReject::SizeOverflow => AcquireMiss::SizeOverflow,
            LiveReject::LayoutNone => AcquireMiss::LayoutNone,
            LiveReject::BufferTooSmall => AcquireMiss::BufferTooSmall,
            LiveReject::NullBase => AcquireMiss::NullBase,
            LiveReject::AddressOverflow => AcquireMiss::AddressOverflow,
            LiveReject::UnsupportedFormat => AcquireMiss::UnsupportedFormat,
            LiveReject::Other => AcquireMiss::Quiet,
        },
    }
}

/// Graphics state for a classified miss. Ready is not a miss.
pub fn state_for_miss(miss: AcquireMiss) -> u8 {
    match miss {
        AcquireMiss::Quiet => STATE_ABSENT,
        AcquireMiss::ZeroSize => STATE_ZERO_SIZE,
        AcquireMiss::AboveCap => STATE_ABOVE_CAP,
        AcquireMiss::StrideTooSmall => STATE_STRIDE_TOO_SMALL,
        AcquireMiss::SizeOverflow => STATE_SIZE_OVERFLOW,
        AcquireMiss::LayoutNone => STATE_LAYOUT_NONE,
        AcquireMiss::BufferTooSmall => STATE_BUFFER_TOO_SMALL,
        AcquireMiss::NullBase => STATE_NULL_BASE,
        AcquireMiss::AddressOverflow => STATE_ADDRESS_OVERFLOW,
        AcquireMiss::UnsupportedFormat => STATE_UNSUPPORTED_FORMAT,
        AcquireMiss::SetModeFailed => STATE_SET_MODE_FAILED,
        AcquireMiss::LeftUnusable => STATE_LEFT_UNUSABLE,
        AcquireMiss::OpenRefused => STATE_OPEN_REFUSED,
    }
}

/// Graphics state after the kernel mapping of a stored descriptor fails.
pub fn state_after_map_failure() -> u8 {
    STATE_MAP_FAILED
}

/// The serial sentence for `state`, or `None` when that state stays quiet.
pub fn fallback_reason(state: u8) -> Option<&'static str> {
    match state {
        STATE_ZERO_SIZE => Some(REASON_ZERO_SIZE),
        STATE_ABOVE_CAP => Some(REASON_ABOVE_CAP),
        STATE_STRIDE_TOO_SMALL => Some(REASON_STRIDE_TOO_SMALL),
        STATE_SIZE_OVERFLOW => Some(REASON_SIZE_OVERFLOW),
        STATE_LAYOUT_NONE => Some(REASON_LAYOUT_NONE),
        STATE_BUFFER_TOO_SMALL => Some(REASON_BUFFER_TOO_SMALL),
        STATE_NULL_BASE => Some(REASON_NULL_BASE),
        STATE_ADDRESS_OVERFLOW => Some(REASON_ADDRESS_OVERFLOW),
        STATE_MAP_FAILED => Some(REASON_MAP_FAILED),
        STATE_SET_MODE_FAILED => Some(REASON_SET_MODE_FAILED),
        STATE_UNSUPPORTED_FORMAT => Some(REASON_UNSUPPORTED_FORMAT),
        STATE_LEFT_UNUSABLE => Some(REASON_LEFT_UNUSABLE),
        STATE_OPEN_REFUSED => Some(REASON_OPEN_REFUSED),
        _ => None,
    }
}

/// A stored descriptor may be painted only while acquisition succeeded.
pub fn descriptor_visible(state: u8) -> bool {
    state == STATE_READY
}
