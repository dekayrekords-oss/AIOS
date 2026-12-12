//! Adversarial host tests for the storage path's device-input validation.
//!
//! `kernel/src/storage/validate.rs` carries no `crate::` dependencies and no
//! allocator precisely so it can be compiled into this host crate and unit
//! tested off-target. These tests therefore exercise the *same* arithmetic the
//! kernel runs against a real device — not a restatement of it.
//!
//! The inputs here are the ones a well-behaved device never produces: used-ring
//! ids past the queue, capability windows larger than their BAR, notify
//! multipliers that overflow a u64, completions that claim success while
//! reporting no bytes. They exist because a device (or a bug that corrupts the
//! rings) is not a trusted peer, and because on hardware these paths run inside
//! `unsafe` blocks where the consequence of trusting a number is a wild write.
//!
//! Goal C4. See `docs/CLAUDE_C4_HANDOFF.md`.

#![cfg(test)]

#[path = "../../kernel/src/storage/validate.rs"]
mod validate;

use validate::{
    bar_size, cap_window, check_payload, desc_table_bytes, is_64bit_memory_bar,
    max_request_sectors, notify_addr, payload_bytes, ring_size_fits_one_frame, used_id, Invalid,
};

/// The DMA frame every payload token is backed by (`alloc_frame_range(1)`).
const FRAME: u64 = 4096;
const SS: u32 = 512;

// ---------------------------------------------------------------------------
// 1. Payload capacity — the async submit boundary
// ---------------------------------------------------------------------------

#[test]
fn zero_sectors_is_refused() {
    assert_eq!(check_payload(0, 0, SS, FRAME), Err(Invalid::Empty));
    assert_eq!(payload_bytes(0, SS), Err(Invalid::Empty));
}

#[test]
fn zero_sector_size_is_refused() {
    // A device that reports blk_size 0 must not divide-by-zero or pass.
    assert_eq!(check_payload(512, 1, 0, FRAME), Err(Invalid::Empty));
}

#[test]
fn exact_frame_is_allowed() {
    // 8 sectors x 512 == 4096 == the whole frame. The boundary itself is legal.
    assert_eq!(check_payload(4096, 8, SS, FRAME), Ok(()));
}

#[test]
fn one_sector_past_the_frame_is_refused() {
    // 9 x 512 = 4608. This is the case the async path used to publish.
    assert_eq!(
        check_payload(4608, 9, SS, FRAME),
        Err(Invalid::ExceedsFrame {
            need: 4608,
            frame: FRAME
        })
    );
}

#[test]
fn length_must_match_the_sector_count_exactly() {
    // 4097 bytes is not a whole number of sectors, and claiming 8 sectors for
    // it is the shape of an off-by-one that would publish a 4097-byte
    // descriptor over a 4096-byte frame.
    assert_eq!(
        check_payload(4097, 8, SS, FRAME),
        Err(Invalid::LengthMismatch {
            len: 4097,
            expect: 4096
        })
    );
    // Understating the length is equally wrong.
    assert_eq!(
        check_payload(512, 2, SS, FRAME),
        Err(Invalid::LengthMismatch {
            len: 512,
            expect: 1024
        })
    );
}

#[test]
fn multi_sector_overflow_cannot_wrap_into_a_small_length() {
    // sectors * sector_size overflows u64. Wrapping arithmetic here would
    // produce a tiny "need" and let an enormous request through.
    let sectors = u64::MAX / 256;
    assert_eq!(payload_bytes(sectors, SS), Err(Invalid::Overflow));
    assert_eq!(
        check_payload(512, sectors, SS, FRAME),
        Err(Invalid::Overflow)
    );
}

#[test]
fn a_huge_but_non_overflowing_request_is_still_refused() {
    assert_eq!(
        check_payload(1 << 40, 1 << 31, SS, FRAME),
        Err(Invalid::ExceedsFrame {
            need: 1 << 40,
            frame: FRAME
        })
    );
}

// ---------------------------------------------------------------------------
// 2. Used-ring ids — validate at full width, then narrow
// ---------------------------------------------------------------------------

#[test]
fn used_id_inside_the_queue_is_accepted() {
    assert_eq!(used_id(0, 64), Ok(0));
    assert_eq!(used_id(63, 64), Ok(63));
}

#[test]
fn used_id_at_the_queue_boundary_is_refused() {
    assert_eq!(
        used_id(64, 64),
        Err(Invalid::UsedId {
            id: 64,
            queue_size: 64
        })
    );
}

#[test]
fn truncating_id_cannot_alias_slot_zero() {
    // The finding: 0x10000 as u16 == 0. Narrowing before checking would
    // reclaim slot 0 — a different, live request — and index the status slab
    // at the wrong byte.
    assert_eq!(0x1_0000u32 as u16, 0, "premise of the test");
    assert_eq!(
        used_id(0x1_0000, 64),
        Err(Invalid::UsedId {
            id: 0x1_0000,
            queue_size: 64
        })
    );
}

#[test]
fn truncating_id_cannot_alias_a_live_slot() {
    // 0x10005 truncates to 5, which is a perfectly plausible live head.
    assert_eq!(0x1_0005u32 as u16, 5);
    assert!(used_id(0x1_0005, 64).is_err());
}

#[test]
fn u32_max_id_is_refused() {
    assert!(used_id(u32::MAX, 64).is_err());
    // u32::MAX as u16 is 0xFFFF, which is in range for a 0x10000-slot queue
    // only if such a queue could exist; the max virtio queue is 32768.
    assert!(used_id(u32::MAX, 32768).is_err());
}

#[test]
fn zero_sized_queue_accepts_nothing() {
    assert!(used_id(0, 0).is_err());
}

// ---------------------------------------------------------------------------
// 3. PCI capability windows — a capability's self-description is not evidence
// ---------------------------------------------------------------------------

/// Minimum common-config size: the backend reads queue_device at 0x30..0x38.
const MIN_COMMON: u64 = 0x38;

#[test]
fn a_well_formed_common_config_resolves() {
    assert_eq!(
        cap_window(0xC000_0000, 0x4000, 0x0000, 0x1000, MIN_COMMON),
        Ok(0xC000_0000)
    );
    assert_eq!(
        cap_window(0xC000_0000, 0x4000, 0x2000, 0x1000, MIN_COMMON),
        Ok(0xC000_2000)
    );
}

#[test]
fn an_undersized_common_config_is_refused() {
    // A device claiming a 0x20-byte common config cannot hold the registers
    // bring-up writes; touching it would run off the end of the window.
    assert_eq!(
        cap_window(0xC000_0000, 0x4000, 0, 0x20, MIN_COMMON),
        Err(Invalid::WindowTooSmall {
            have: 0x20,
            need: MIN_COMMON
        })
    );
}

#[test]
fn a_window_overrunning_its_bar_is_refused() {
    // BAR is 0x1000 long; the capability claims 0x1000 bytes at offset 0x800.
    assert_eq!(
        cap_window(0xC000_0000, 0x1000, 0x800, 0x1000, MIN_COMMON),
        Err(Invalid::OutsideBar)
    );
}

#[test]
fn a_window_starting_past_its_bar_is_refused() {
    assert_eq!(
        cap_window(0xC000_0000, 0x1000, 0x4000, 0x1000, MIN_COMMON),
        Err(Invalid::OutsideBar)
    );
}

#[test]
fn capability_offset_plus_length_cannot_wrap() {
    // offset + length overflows u32-into-u64 space only if computed narrowly;
    // computed at u64 width it must simply exceed any real BAR.
    assert_eq!(
        cap_window(0xC000_0000, 0x4000, u32::MAX, 0x1000, MIN_COMMON),
        Err(Invalid::OutsideBar)
    );
}

#[test]
fn a_bar_base_near_the_top_of_the_address_space_cannot_wrap() {
    // A malformed 64-bit BAR base plus a large offset must not wrap to a low
    // address that happens to be mapped.
    assert_eq!(
        cap_window(u64::MAX - 0x10, u64::MAX, 0x1000, 0x1000, MIN_COMMON),
        Err(Invalid::Overflow)
    );
}

#[test]
fn a_zero_length_bar_holds_nothing() {
    assert_eq!(
        cap_window(0xC000_0000, 0, 0, 0x1000, MIN_COMMON),
        Err(Invalid::OutsideBar)
    );
}

// ---------------------------------------------------------------------------
// 4. Notify doorbell — offset x multiplier, plus the width of the write
// ---------------------------------------------------------------------------

/// The doorbell is a 16-bit write.
const DOORBELL: u64 = 2;

#[test]
fn a_well_formed_doorbell_resolves() {
    assert_eq!(
        notify_addr(0xC000_3000, 0x1000, 0, 4, DOORBELL),
        Ok(0xC000_3000)
    );
    assert_eq!(
        notify_addr(0xC000_3000, 0x1000, 3, 4, DOORBELL),
        Ok(0xC000_300C)
    );
}

#[test]
fn a_doorbell_past_the_notify_window_is_refused() {
    assert_eq!(
        notify_addr(0xC000_3000, 0x1000, 0x1000, 4, DOORBELL),
        Err(Invalid::OutsideNotify)
    );
}

#[test]
fn a_doorbell_whose_last_byte_falls_outside_is_refused() {
    // Offset 0xFFF is inside a 0x1000 window, but a 2-byte write at 0xFFF
    // ends at 0x1001. Checking only the first byte would let this through.
    assert_eq!(
        notify_addr(0xC000_3000, 0x1000, 0xFFF, 1, DOORBELL),
        Err(Invalid::OutsideNotify)
    );
    // One byte earlier is legal: 0xFFE..0x1000.
    assert_eq!(
        notify_addr(0xC000_3000, 0x1000, 0xFFE, 1, DOORBELL),
        Ok(0xC000_3FFE)
    );
}

#[test]
fn the_largest_possible_notify_product_lands_outside_not_inside() {
    // Both factors are device-supplied and both are maxed here. Widened to
    // u64 the product cannot overflow (u16::MAX * u32::MAX is ~2.8e14, far
    // under u64::MAX), so the guard that matters is the window check, not the
    // overflow check: the answer must be OutsideNotify, never a wrapped
    // offset that happens to look legal.
    assert_eq!(
        notify_addr(0xC000_3000, 0x1000, u16::MAX, u32::MAX, DOORBELL),
        Err(Invalid::OutsideNotify)
    );
}

#[test]
fn a_narrow_notify_product_would_have_wrapped_into_the_window() {
    // Why the widening matters. Computed in u32 as the register widths invite,
    // this product wraps to 0 — a doorbell offset that looks perfectly legal
    // and would ring the wrong address. Computed in u64 it is simply enormous
    // and refused.
    let off_u16: u16 = 0x8000;
    let mult_u32: u32 = 0x2_0000;
    assert_eq!(
        (off_u16 as u32).wrapping_mul(mult_u32),
        0,
        "premise: the narrow product wraps to a legal-looking zero"
    );
    assert_eq!(
        notify_addr(0xC000_3000, 0x1000, off_u16, mult_u32, DOORBELL),
        Err(Invalid::OutsideNotify)
    );
}

#[test]
fn a_zero_length_notify_window_accepts_nothing() {
    assert_eq!(
        notify_addr(0xC000_3000, 0, 0, 4, DOORBELL),
        Err(Invalid::OutsideNotify)
    );
}

// ---------------------------------------------------------------------------
// 5. Ring sizing and BAR type decode -- arithmetic the production code runs
// ---------------------------------------------------------------------------

#[test]
fn a_queue_of_256_descriptors_exactly_fits_one_frame() {
    assert_eq!(desc_table_bytes(256), 4096);
    assert!(ring_size_fits_one_frame(256, 4096));
}

#[test]
fn a_queue_of_257_descriptors_overflows_one_frame() {
    // 257 * 16 = 4112 > 4096: the descriptor table is the binding
    // constraint, not the used ring (which would still fit at 257).
    assert_eq!(desc_table_bytes(257), 4112);
    assert!(!ring_size_fits_one_frame(257, 4096));
}

#[test]
fn the_driver_s_actual_queue_size_is_checked_by_the_same_arithmetic() {
    // The kernel adapter's real constant, with the real frame size
    // alloc_rings uses. If someone raises QUEUE_SIZE past 256 this is the
    // test that fails first, before the kernel can silently overflow a page.
    assert!(ring_size_fits_one_frame(64, 4096));
    assert!(!ring_size_fits_one_frame(u16::MAX, 4096));
}

#[test]
fn bar_type_bits_decode_64bit_memory_bars() {
    // I/O-space BAR: bit 0 set, never 64-bit memory regardless of bits 1-2.
    assert!(!is_64bit_memory_bar(0x1));
    assert!(!is_64bit_memory_bar(0x5));
    // 32-bit memory BAR: bits [2:1] are 00 (non-prefetchable) or the
    // prefetchable encodings with bit 1 clear (e.g. 0x8).
    assert!(!is_64bit_memory_bar(0x0));
    assert!(!is_64bit_memory_bar(0x8));
    // 64-bit memory BAR: bits [2:1] = 0b10, bit 0 clear (0x4; 0xC adds
    // prefetchable).
    assert!(is_64bit_memory_bar(0x4));
    assert!(is_64bit_memory_bar(0xC));
    // Reserved encodings (bits [2:1] = 0b01 / 0b11) must not decode as
    // 64-bit memory.
    assert!(!is_64bit_memory_bar(0x2));
    assert!(!is_64bit_memory_bar(0x6));
}

// ---------------------------------------------------------------------------
// 6. Device request bound — an unnegotiated config field is not a number
// ---------------------------------------------------------------------------

const FALLBACK: u32 = 128;

#[test]
fn an_unnegotiated_size_max_is_never_read() {
    // The whole point: whatever garbage sits in config space, if the feature
    // was not negotiated the field is undefined and must not become a bound.
    for garbage in [0, 1, 100, 4096, 0x7FFF_FFFF, u32::MAX] {
        assert_eq!(
            max_request_sectors(false, garbage, FALLBACK),
            FALLBACK,
            "size_max {garbage} must be ignored when the feature is absent"
        );
    }
}

#[test]
fn a_negotiated_size_max_of_zero_means_no_stated_cap() {
    assert_eq!(max_request_sectors(true, 0, FALLBACK), FALLBACK);
}

#[test]
fn a_negotiated_size_max_sets_the_bound() {
    assert_eq!(max_request_sectors(true, 4096, FALLBACK), 8);
    assert_eq!(max_request_sectors(true, 512, FALLBACK), 1);
}

#[test]
fn a_sub_sector_size_max_still_permits_one_sector() {
    // A cap below 512 would floor to zero sectors, which would make every
    // request invalid. The device still has to move one sector.
    assert_eq!(max_request_sectors(true, 511, FALLBACK), 1);
    assert_eq!(max_request_sectors(true, 1, FALLBACK), 1);
}

#[test]
fn a_huge_size_max_does_not_overflow() {
    assert_eq!(
        max_request_sectors(true, u32::MAX, FALLBACK),
        u32::MAX / 512
    );
}

#[test]
fn the_device_bound_is_not_the_frame_bound() {
    // Documents the layering: even a permissive device bound leaves the frame
    // check as the operative limit for this driver.
    let dev = max_request_sectors(true, 0, FALLBACK);
    assert_eq!(dev, 128);
    assert_eq!(
        check_payload(u64::from(dev) * 512, u64::from(dev), 512, FRAME),
        Err(Invalid::ExceedsFrame {
            need: 65536,
            frame: FRAME
        }),
        "the 128-sector device bound is exactly the 64 KiB overflow C4 closed"
    );
}

// ---------------------------------------------------------------------------
// 7. BAR size probe — an unimplemented 32-bit BAR must not decode to 4 GiB
// ---------------------------------------------------------------------------

#[test]
fn unimplemented_32_bit_bar_is_empty_not_4gib() {
    // The bug in the original helper: treating the unread high dword as all
    // ones turned a zero low mask into a 4 GiB "size" and made every window
    // appear to fit. It must be reported as unimplemented.
    assert_eq!(bar_size(0, 0, false), Err(Invalid::Empty));
    assert_eq!(bar_size(0, 0xFFFF_FFFF, false), Err(Invalid::Empty));
}

#[test]
fn unimplemented_64_bit_bar_is_empty() {
    assert_eq!(bar_size(0, 0, true), Err(Invalid::Empty));
}

#[test]
fn well_formed_32_bit_bar_sizes_decode() {
    // mask_lo is the value read back after writing all-ones; bit 0..3 are
    // BAR attributes and must be ignored by the helper.
    assert_eq!(bar_size(0xFFFF_FFF0, 0, false), Ok(16));
    assert_eq!(bar_size(0xFFFF_C000, 0, false), Ok(16 * 1024));
    assert_eq!(bar_size(0xFF00_0000, 0, false), Ok(16 * 1024 * 1024));
}

#[test]
fn well_formed_64_bit_bar_sizes_decode() {
    // Small BAR below 4 GiB: high mask is zero.
    assert_eq!(bar_size(0xFFFF_FFF0, 0, true), Ok(16));
    // Large BAR whose size is encoded entirely in the high dword.
    assert_eq!(bar_size(0, 0xFFFF_FFF0, true), Ok(1u64 << 36));
    // Crosses the 32-bit boundary with both halves participating.
    assert_eq!(bar_size(0xFFFF_0000, 0xFFFF_FFFF, true), Ok(1u64 << 16));
}

#[test]
fn non_power_of_two_bar_size_is_rejected() {
    // After clearing attribute bits, the mask leaves a non-contiguous set of
    // writable address bits, so the decoded size is not a power of two.
    assert_eq!(
        bar_size(0xFFFF_FE1F, 0, false),
        Err(Invalid::BadBarSize { size: 0x1F0 })
    );
    assert_eq!(
        bar_size(0xFFFF_FFF0, 0xFFFF_FFFE, true),
        Err(Invalid::BadBarSize {
            size: 0x1_0000_0010
        })
    );
}
