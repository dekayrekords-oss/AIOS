//! Serial owner when the desktop cannot paint.
//!
//! `boot` asks `miss_for` which acquisition miss happened. The graphics
//! state stores that answer. `fallback_reason` is the sentence for it.
//! A quiet miss (no GOP device, or an unclassified descriptor error) has no
//! sentence, so it stays distinct from a mode the desktop refused and from an
//! exclusive open the firmware refused.

use super::framebuffer::FramebufferError;

/// `STATE` value once a descriptor is stored and may be painted.
pub const STATE_READY: u8 = 2;
/// No GOP, or an error that is not one of the named desktop misses.
pub const STATE_ABSENT: u8 = 3;
/// No listed RGB or BGR mode fits, and the current mode is RGB or BGR.
pub const STATE_NOTHING_FITS: u8 = 4;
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

pub const REASON_NOTHING_FITS: &str = "no RGB/BGR mode fits the desktop";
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
    DoesNotFitDesktop,
    /// A validation error, or any other framebuffer error.
    Other,
}

impl LiveReject {
    /// Classify the firmware error `read_keeper` returned.
    pub fn from_error(error: FramebufferError) -> Self {
        match error {
            FramebufferError::UnsupportedFormat => Self::UnsupportedFormat,
            FramebufferError::DoesNotFitDesktop => Self::DoesNotFitDesktop,
            FramebufferError::ZeroDimension
            | FramebufferError::StrideSmallerThanWidth
            | FramebufferError::ArithmeticOverflow
            | FramebufferError::BufferSizeTooSmall { .. }
            | FramebufferError::NullAddress
            | FramebufferError::AddressOverflow
            | FramebufferError::DeviceNotFound
            | FramebufferError::ProtocolOpenFailed => Self::Other,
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
    NothingFits,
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
/// when the mode left current is `DoesNotFitDesktop`. `NothingFits` is only
/// the path where no listed mode fits. An unsupported current mode with no
/// fitting offer is `UnsupportedFormat`, not a quiet absence.
pub fn miss_for(current: LiveReject, offered_fit: bool, set: ModeSet) -> AcquireMiss {
    match (offered_fit, set) {
        (true, ModeSet::Failed) => AcquireMiss::SetModeFailed,
        (true, ModeSet::ReportedOk) => AcquireMiss::LeftUnusable,
        (true, ModeSet::NotCalled) | (false, _) => match current {
            LiveReject::DoesNotFitDesktop => AcquireMiss::NothingFits,
            LiveReject::UnsupportedFormat => AcquireMiss::UnsupportedFormat,
            LiveReject::Other => AcquireMiss::Quiet,
        },
    }
}

/// Graphics state for a classified miss. Ready is not a miss.
pub fn state_for_miss(miss: AcquireMiss) -> u8 {
    match miss {
        AcquireMiss::Quiet => STATE_ABSENT,
        AcquireMiss::NothingFits => STATE_NOTHING_FITS,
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
        STATE_NOTHING_FITS => Some(REASON_NOTHING_FITS),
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
