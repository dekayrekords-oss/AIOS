//! Pure, host-testable BAR0 register-window and BAR1 sub-range mapping rules
//! for GPU-9 step 2.
//!
//! The VA-window guard `alloc_mmio_va` enforces, reproduced exactly so a caller
//! can ask "will this mapping fit, and if not, what is the exact byte limit?"
//! before touching a device. No `crate::` dependencies and no allocator, so
//! `xtask/src/gpu_tests.rs` compiles this exact file.
//!
//! Every constant cites `kernel/src/hardware/pci.rs` (the `alloc_mmio_va` /
//! `map_bar` / `unmap_bar` family) or the MIT `open-gpu-kernel-modules` tree at
//! pin `a4b95f6a2db0bba10ccaccef79190a3c18dcf14a`. Nothing is derived from a
//! firmware blob, which `LICENCE.nvidia` forbids (`GPU_LICENCES.md` §7.1).

use super::identify::BarLayout;
#[cfg(test)]
use super::identify::{FB_WINDOW_BYTES, REG_WINDOW_BYTES};

// ── The kernel's MMIO VA window ─────────────────────────────────────────────
//
// `kernel/src/hardware/pci.rs:328-331`.

/// `MMIO_VA_BASE` — where the dedicated MMIO VA range starts (`pci.rs:328`).
pub const MMIO_VA_BASE: u64 = 0xFFFF_D000_0000_0000;
/// `MMIO_VA_LIMIT` — one past the end, "1 GiB window" (`pci.rs:329`).
pub const MMIO_VA_LIMIT: u64 = 0xFFFF_D000_4000_0000;
/// The whole window: `MMIO_VA_LIMIT - MMIO_VA_BASE` = 1 GiB. This is the
/// *total*, not what a new mapping may take — see [`remaining_window_bytes`].
#[cfg(test)]
pub const MMIO_VA_WINDOW_BYTES: u64 = MMIO_VA_LIMIT - MMIO_VA_BASE;
/// `crate::mm::PAGE_SIZE`, the granularity `map_bar` rounds to (`pci.rs:429`).
pub const PAGE_SIZE: u64 = 4096;
/// The rounding mask `map_bar` and `alloc_mmio_va` apply: `(size + 0xFFF) &
/// !0xFFF` (`pci.rs:429`, `:383`).
pub const PAGE_ROUND_MASK: u64 = 0xFFF;
/// `MMIO_FREE_SLOTS` — how many freed windows the reuse list holds
/// (`pci.rs:337`).
#[cfg(test)]
pub const MMIO_FREE_SLOTS: usize = 8;

/// Why a BAR mapping was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MapError {
    /// A zero-byte request is not a mapping: `alloc_mmio_va` returns `None` for
    /// it (`pci.rs:384-386`).
    ZeroSize,
    /// The page-rounded request does not fit the remaining bump window. The
    /// exact limit is in [`MapVerdict::limit_bytes`].
    ExceedsWindow,
    /// The request runs past the end of the BAR it names, so the physical range
    /// is not inside the device's window.
    PastBarEnd,
    /// The offset into the BAR is not page aligned, so the rounded mapping would
    /// cover a different physical range than the caller asked for.
    MisalignedOffset,
    /// An arithmetic overflowed `u64`.
    Overflow,
}

impl MapError {
    /// A short static reason, so a caller can print without allocating.
    pub const fn reason(self) -> &'static str {
        match self {
            MapError::ZeroSize => "zero-byte request is not a mapping",
            MapError::ExceedsWindow => "page-rounded request exceeds the remaining VA window",
            MapError::PastBarEnd => "request runs past the end of the BAR",
            MapError::MisalignedOffset => "BAR offset is not page aligned",
            MapError::Overflow => "mapping arithmetic overflowed u64",
        }
    }
}

/// The answer to "will this mapping fit?": either it does, or the exact byte
/// limit that would have fitted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MapVerdict {
    /// True when the request may proceed.
    pub allowed: bool,
    /// The request after page rounding, which is what `alloc_mmio_va` actually
    /// accounts for.
    pub rounded_bytes: u64,
    /// The exact number of bytes the remaining bump window could still take,
    /// page-rounded down. **This is the figure the caller should print when it
    /// refuses**: on a 1 GiB window with a fresh bump pointer it is 1 GiB; after
    /// a 16 MiB BAR0 map it is 1 GiB - 16 MiB.
    pub limit_bytes: u64,
    /// The reason, when `allowed` is false.
    pub error: Option<MapError>,
}

impl MapVerdict {
    /// True when the request fits.
    pub const fn is_allowed(&self) -> bool {
        self.allowed
    }

    /// The exact byte limit as a human figure, so a refusal message can name it.
    pub const fn limit_mib(&self) -> u64 {
        self.limit_bytes >> 20
    }
}

/// Page-round a size the way `map_bar` and `alloc_mmio_va` do:
/// `(size + 0xFFF) & !0xFFF` (`pci.rs:383`, `:429`).
pub const fn round_to_page(size: u64) -> u64 {
    (size + PAGE_ROUND_MASK) & !PAGE_ROUND_MASK
}

/// Page-round *down*, for reporting a limit: the largest page-aligned size that
/// is still `<= bytes`.
pub const fn round_down_to_page(bytes: u64) -> u64 {
    bytes & !PAGE_ROUND_MASK
}

/// Bytes of the bump window still available at `va_next`.
///
/// `alloc_mmio_va` refuses when `cur + size > MMIO_VA_LIMIT` (`pci.rs:391-393`),
/// so the available figure is `MMIO_VA_LIMIT - va_next`, page-rounded down. A
/// `va_next` outside the window has nothing available.
pub const fn remaining_window_bytes(va_next: u64) -> u64 {
    if va_next < MMIO_VA_BASE || va_next >= MMIO_VA_LIMIT {
        0
    } else {
        round_down_to_page(MMIO_VA_LIMIT - va_next)
    }
}

/// Decide whether a mapping of `bytes` fits the bump window at `va_next`.
///
/// This is `alloc_mmio_va`'s arithmetic with no side effects, so a caller can
/// refuse a request *before* it maps anything and report the exact limit.
///
/// The free list is deliberately not consulted: `alloc_mmio_va` tries
/// `reuse_mmio_va` first (`pci.rs:387-389`), so a request this verdict refuses
/// may still succeed from a freed window. That is the safe direction — the guard
/// never lets a mapping through that the bump window could not back — but a
/// caller that wants the precise answer must add up the free-list ranges itself.
pub const fn check_window(bytes: u64, va_next: u64) -> MapVerdict {
    let rounded = round_to_page(bytes);
    let limit = remaining_window_bytes(va_next);
    if bytes == 0 {
        return MapVerdict {
            allowed: false,
            rounded_bytes: 0,
            limit_bytes: limit,
            error: Some(MapError::ZeroSize),
        };
    }
    if rounded == 0 {
        // Rounding overflowed to zero, which only happens at the very top of
        // u64; the request cannot be page rounded at all.
        return MapVerdict {
            allowed: false,
            rounded_bytes: 0,
            limit_bytes: limit,
            error: Some(MapError::Overflow),
        };
    }
    let end = match va_next.checked_add(rounded) {
        Some(end) => end,
        None => {
            return MapVerdict {
                allowed: false,
                rounded_bytes: rounded,
                limit_bytes: limit,
                error: Some(MapError::Overflow),
            }
        }
    };
    if end > MMIO_VA_LIMIT {
        return MapVerdict {
            allowed: false,
            rounded_bytes: rounded,
            limit_bytes: limit,
            error: Some(MapError::ExceedsWindow),
        };
    }
    MapVerdict {
        allowed: true,
        rounded_bytes: rounded,
        limit_bytes: limit,
        error: None,
    }
}

/// Build a refusal verdict that keeps `allowed` and `error` in agreement.
///
/// Every early return in [`check_bar_subrange`] goes through this, so a verdict
/// can never say "allowed" while carrying an error. The window figures are still
/// reported, because the caller wants the exact limit even when the BAR is what
/// refused.
const fn refuse(bytes: u64, va_next: u64, error: MapError) -> MapVerdict {
    let window = check_window(bytes, va_next);
    MapVerdict {
        allowed: false,
        rounded_bytes: window.rounded_bytes,
        limit_bytes: window.limit_bytes,
        error: Some(error),
    }
}

/// Decide whether a sub-range of a BAR is mappable: page-aligned offset, inside
/// the BAR, and inside the remaining VA window.
///
/// This is the guard GPU-9 step 2 exists for. BAR1 is 32 GiB
/// (`FB_WINDOW_BYTES`) against a 1 GiB VA window, so the driver must ask for a
/// sub-range — the WPR2 region plus the pages the message queues need — and this
/// is the check that refuses anything else with an exact byte limit.
pub const fn check_bar_subrange(
    layout: &BarLayout,
    bar_is_fb: bool,
    offset: u64,
    bytes: u64,
    va_next: u64,
) -> MapVerdict {
    let bar_bytes = if bar_is_fb {
        layout.fb_bytes
    } else {
        layout.regs_bytes
    };
    if bytes == 0 {
        return refuse(bytes, va_next, MapError::ZeroSize);
    }
    if offset % PAGE_SIZE != 0 {
        return refuse(bytes, va_next, MapError::MisalignedOffset);
    }
    let end = match offset.checked_add(bytes) {
        Some(end) => end,
        None => return refuse(bytes, va_next, MapError::Overflow),
    };
    if end > bar_bytes {
        return refuse(bytes, va_next, MapError::PastBarEnd);
    }
    check_window(bytes, va_next)
}

/// The BAR0 register window as a mapping request: 16 MiB, UC.
///
/// `map_bar(phys, size, wc=false)` maps it with PAT index 3 (UC,
/// `pci.rs:410-415`), which is what every GSP register access in
/// `identify::regs` needs: MMIO must not be cached or reordered.
#[cfg(test)]
pub const fn reg_window_request() -> u64 {
    REG_WINDOW_BYTES
}

/// The largest BAR1 sub-range the driver may map in one go, given the VA
/// window: the whole window if the framebuffer were smaller, otherwise capped
/// at the window. On a 32 GiB BAR1 against a 1 GiB window this is 1 GiB, which
/// is why the driver maps the WPR2 sub-range rather than the framebuffer.
#[cfg(test)]
pub const fn max_fb_subrange_bytes(va_next: u64) -> u64 {
    let remaining = remaining_window_bytes(va_next);
    if remaining > FB_WINDOW_BYTES {
        FB_WINDOW_BYTES
    } else {
        remaining
    }
}

/// A `BarLayout`'s BAR0 map is always inside the VA window: 16 MiB against 1 GiB.
/// This is the assertion the guest test makes, so a future BAR0 size change that
/// would not fit is caught rather than silently failing at map time.
#[cfg(test)]
pub const fn reg_window_fits_fresh(layout: &BarLayout) -> bool {
    check_window(layout.regs_bytes, MMIO_VA_BASE).allowed
}

/// True when a full-framebuffer map is refused, which is the regression the
/// guard exists to prevent.
#[cfg(test)]
pub const fn full_fb_map_refused(layout: &BarLayout) -> bool {
    !check_window(layout.fb_bytes, MMIO_VA_BASE).allowed
}
