//! Pure validation rules for the real-device storage path.
//!
//! Written with no `crate::` dependencies, no allocator and no `unsafe`, so
//! `xtask/src/storage_validate_tests.rs` compiles *this same file* on the host
//! and unit-tests it off-target — the arrangement `kernel/src/sched_model.rs`
//! and `kernel/src/sync_diag.rs` already use. The rules the kernel enforces on
//! hardware and the rules the host tests exercise are therefore the same code,
//! not a paraphrase.
//!
//! Every rule here guards a boundary where the numbers come from somewhere
//! untrustworthy — a PCI capability, a device-written used ring, or a caller
//! who may be wrong about how big a DMA frame is. So they are all total: no
//! panics, no wrapping arithmetic, no assumption that the device is
//! well-behaved. Where a value must be narrowed, it is validated at full
//! width *first*: truncating before checking is how `0x10000` becomes slot 0.

#![allow(dead_code)]

/// Why a caller- or device-supplied value was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Invalid {
    /// Zero sectors, or a zero-byte sector size.
    Empty,
    /// `len` is not exactly `sectors * sector_size`.
    LengthMismatch { len: u64, expect: u64 },
    /// The transfer needs more bytes than the DMA frame backing its token.
    ExceedsFrame { need: u64, frame: u64 },
    /// Arithmetic on untrusted values overflowed.
    Overflow,
    /// A used-ring id that is not a descriptor slot in this queue.
    UsedId { id: u32, queue_size: u16 },
    /// A capability window smaller than the registers it must contain.
    WindowTooSmall { have: u64, need: u64 },
    /// A capability window that does not lie wholly inside its BAR.
    OutsideBar,
    /// A doorbell address outside the notify window.
    OutsideNotify,
    /// A BAR whose size probe did not read back as a power of two.
    BadBarSize { size: u64 },
}

/// Bytes a single split-virtqueue descriptor table needs for `size` entries.
/// Each descriptor is 16 bytes (`addr: u64, len: u32, flags: u16, next: u16`).
pub fn desc_table_bytes(size: u16) -> u64 {
    u64::from(size) * 16
}

/// Whether a queue of `size` descriptors fits every ring structure this
/// driver allocates -- one dedicated frame per ring -- inside `frame_bytes`.
///
/// The descriptor table is always the binding constraint: at 16 bytes per
/// entry it exceeds a single 4 KiB frame's capacity (256 entries) well before
/// the used ring (8 bytes per entry plus a small fixed header) or the avail
/// ring (2 bytes per entry) would. Checking only the used ring, as a comment
/// alone once did here, would pass a size that silently overflows the
/// descriptor table's frame during ring setup or reset.
pub fn ring_size_fits_one_frame(size: u16, frame_bytes: u64) -> bool {
    desc_table_bytes(size) <= frame_bytes
}

/// Whether a BAR header dword describes a 64-bit memory BAR.
///
/// PCI enumeration must know this *before* deciding whether register
/// `bar + 1` is a real, independent BAR or just the upper half of this one's
/// address -- probing it as if it were independent risks a destructive
/// size-probe write landing on a register that is still part of a real,
/// in-use BAR. Pure decode of bits already in hand: bit 0 set means an
/// I/O-space BAR (never memory), bits 1-2 encode the memory type, `0b10`
/// being 64-bit.
pub fn is_64bit_memory_bar(low: u32) -> bool {
    low & 1 == 0 && (low >> 1) & 0x3 == 0x2
}

/// Bytes a request of `sectors` moves, or [`Invalid::Empty`] / overflow.
pub fn payload_bytes(sectors: u64, sector_size: u32) -> Result<u64, Invalid> {
    if sectors == 0 || sector_size == 0 {
        return Err(Invalid::Empty);
    }
    sectors
        .checked_mul(u64::from(sector_size))
        .ok_or(Invalid::Overflow)
}

/// Refuse a transfer before any descriptor is published.
///
/// The DMA frame is the hard limit: the session checks that `len` matches the
/// sector count, but nothing there knows how big the buffer behind the token
/// actually is. Publishing a descriptor whose length exceeds the frame hands
/// the device permission to write past it.
pub fn check_payload(
    len: u64,
    sectors: u64,
    sector_size: u32,
    frame_bytes: u64,
) -> Result<(), Invalid> {
    let need = payload_bytes(sectors, sector_size)?;
    if len != need {
        return Err(Invalid::LengthMismatch { len, expect: need });
    }
    if need > frame_bytes {
        return Err(Invalid::ExceedsFrame {
            need,
            frame: frame_bytes,
        });
    }
    Ok(())
}

/// Validate a used-ring id at full width, then narrow.
///
/// The id is written by the device. Narrowing first is unsound: with a 64-slot
/// queue, `0x1_0000` truncates to 0 and would reclaim slot 0 — a *different*,
/// live request — and index the status slab at the wrong byte.
pub fn used_id(raw: u32, queue_size: u16) -> Result<u16, Invalid> {
    if queue_size == 0 || raw >= u32::from(queue_size) {
        return Err(Invalid::UsedId {
            id: raw,
            queue_size,
        });
    }
    Ok(raw as u16)
}

/// Resolve a virtio capability window to an address, proving it lies inside
/// its BAR and is big enough for the registers that will be read from it.
///
/// `bar_len` must come from actually sizing the BAR. A capability's own
/// `length` field is the device's claim about itself and is not evidence of
/// anything: a malformed device can describe a 4 KiB window in a 256-byte BAR.
pub fn cap_window(
    bar_base: u64,
    bar_len: u64,
    cap_off: u32,
    cap_len: u32,
    min_len: u64,
) -> Result<u64, Invalid> {
    let cap_len64 = u64::from(cap_len);
    if cap_len64 < min_len {
        return Err(Invalid::WindowTooSmall {
            have: cap_len64,
            need: min_len,
        });
    }
    let end = u64::from(cap_off)
        .checked_add(cap_len64)
        .ok_or(Invalid::Overflow)?;
    if end > bar_len {
        return Err(Invalid::OutsideBar);
    }
    let addr = bar_base
        .checked_add(u64::from(cap_off))
        .ok_or(Invalid::Overflow)?;
    // The last addressable byte must still be representable.
    addr.checked_add(cap_len64).ok_or(Invalid::Overflow)?;
    Ok(addr)
}

/// Resolve a queue's doorbell address inside the notify window.
///
/// Both `queue_notify_off` and `multiplier` are device-supplied, so their
/// product can overflow; and the write is `access_bytes` wide, so the *end* of
/// the access has to be inside the window, not just its first byte.
pub fn notify_addr(
    notify_base: u64,
    notify_len: u32,
    queue_notify_off: u16,
    multiplier: u32,
    access_bytes: u64,
) -> Result<u64, Invalid> {
    let off = u64::from(queue_notify_off)
        .checked_mul(u64::from(multiplier))
        .ok_or(Invalid::Overflow)?;
    let end = off.checked_add(access_bytes).ok_or(Invalid::Overflow)?;
    if end > u64::from(notify_len) {
        return Err(Invalid::OutsideNotify);
    }
    notify_base.checked_add(off).ok_or(Invalid::Overflow)
}

/// Sectors the device permits in one request.
///
/// `size_max` is a per-descriptor byte cap, and virtio 1.x leaves the config
/// field **undefined** unless `VIRTIO_BLK_F_SIZE_MAX` was negotiated. Reading
/// it regardless derives a request bound from whatever happened to be in
/// config space -- which can come back astronomically large (no real bound) or
/// small enough to reject legitimate work. When the field is not available,
/// say so and fall back rather than guessing from noise.
///
/// This is the *device's* limit only. The frame behind a DMA token is a
/// separate and usually smaller bound; see [`check_payload`].
pub fn max_request_sectors(size_max_negotiated: bool, size_max: u32, fallback: u32) -> u32 {
    if !size_max_negotiated || size_max == 0 {
        return fallback;
    }
    // A device may legally state a cap below one sector; it still has to move
    // at least one, so clamp rather than reporting zero.
    let sectors = size_max / 512;
    if sectors == 0 {
        1
    } else {
        sectors
    }
}

/// BAR size, decoded from the value read back after writing all-ones.
///
/// PCI encodes size as the set of address bits the BAR leaves writable, so the
/// size is `!mask + 1`. A real BAR is **always a power of two**; anything else
/// means the read-back was not a BAR size at all -- a device that failed to
/// restore, a window that decoded elsewhere, or a malformed function. That
/// matters more than it looks: an over-large size is silent, because every
/// capability window still "fits" inside it, so the containment check in
/// [`cap_window`] would pass while checking nothing. Reject it here instead.
///
/// A 32-bit BAR only decodes the low 32 address bits, so the high half is
/// treated as all ones when computing the size. An unimplemented 32-bit BAR
/// reads back zero writable address bits and must be reported as empty, not
/// as a 4 GiB window that accepts every capability. A 64-bit BAR whose size
/// fits entirely below 4 GiB also decodes like a 32-bit BAR; once any high
/// address bit is writable the full 64-bit mask is used.
pub fn bar_size(mask_lo: u32, mask_hi: u32, is_64: bool) -> Result<u64, Invalid> {
    // The low four bits are BAR attribute bits, not address bits.
    let lo = u64::from(mask_lo & 0xFFFF_FFF0);

    // If this is a 32-bit BAR, or a 64-bit BAR whose high address bits are
    // all fixed, the size is governed only by the low dword.
    if !is_64 || mask_hi == 0 {
        if lo == 0 {
            // Nothing writable: the BAR is unimplemented.
            return Err(Invalid::Empty);
        }
        // Treat the non-decoded high address bits as fixed ones; otherwise
        // an all-zero high half would fake a size larger than the BAR can
        // actually decode.
        let mask = 0xFFFF_FFFF_0000_0000 | lo;
        let size = (!mask).wrapping_add(1);
        if !size.is_power_of_two() {
            return Err(Invalid::BadBarSize { size });
        }
        return Ok(size);
    }

    let hi = u64::from(mask_hi);
    if lo == 0 && hi == 0 {
        return Err(Invalid::Empty);
    }
    let mask = lo | (hi << 32);
    let size = (!mask).wrapping_add(1);
    if !size.is_power_of_two() {
        return Err(Invalid::BadBarSize { size });
    }
    Ok(size)
}
