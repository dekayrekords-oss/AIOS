//! Host tests for the kernel's pure memory rules.
//!
//! `kernel/src/mm/audit.rs` is written with no `crate::` dependencies and no
//! allocator precisely so it can be compiled into this host crate and unit
//! tested off-target. That makes these tests cover the *same* page-range
//! arithmetic, permission conversion, user-range validation and audit
//! classification the kernel runs on real hardware — not a paraphrase of
//! them.

#![cfg(test)]
#![allow(dead_code)]

#[path = "../../kernel/src/mm/audit.rs"]
mod audit;

use audit::{
    align_up, cache_policy, check, check_user_copy, check_user_range, classify, guard_slot,
    pages_in, perms, perms_to_attrs, ranges_disjoint, ranges_inside, scn, section_kind,
    stable_attrs, stack_layout, stack_owns, Attrs, CachePolicy, Layout, Range, RegionClass,
    SectionKind, UserRangeError, ViolationKind, Violations, PAGE_SIZE, USER_MIN, USER_TOP,
};

// ---------------------------------------------------------------------------
// Page-range arithmetic and overflow
// ---------------------------------------------------------------------------

#[test]
fn range_end_and_contains() {
    let r = Range::new(0x1000, 3);
    assert_eq!(r.end(), Some(0x4000));
    assert!(r.contains(0x1000));
    assert!(r.contains(0x3fff));
    assert!(!r.contains(0x4000));
    assert!(!r.contains(0x0fff));
    // An empty range contains nothing.
    assert!(!Range::new(0x1000, 0).contains(0x1000));
    assert!(Range::new(0x1000, 0).is_empty());
}

#[test]
fn range_end_overflow_is_rejected() {
    // A range whose end would wrap must report None rather than wrap around.
    let r = Range::new(u64::MAX - 0x1000, 0xFFFF_FFFF_FFFF_FFFF);
    assert_eq!(r.end(), None);
    assert!(!r.contains(u64::MAX));
    // ... and saturating helpers stay usable for reporting.
    assert_eq!(r.end_saturating(), u64::MAX);
}

#[test]
fn range_from_bounds_validates_alignment_and_order() {
    assert_eq!(
        Range::from_bounds(0x2000, 0x5000),
        Some(Range::new(0x2000, 3))
    );
    // Unaligned start, unaligned end and inverted ranges are all rejected.
    assert_eq!(Range::from_bounds(0x2001, 0x5000), None);
    assert_eq!(Range::from_bounds(0x2000, 0x5001), None);
    assert_eq!(Range::from_bounds(0x5000, 0x2000), None);
    // Empty but well-formed.
    assert_eq!(
        Range::from_bounds(0x2000, 0x2000),
        Some(Range::new(0x2000, 0))
    );
}

#[test]
fn range_from_bytes_rounds_out_to_whole_pages() {
    // One byte in the middle of a page still covers that page.
    assert_eq!(Range::from_bytes(0x1234, 1), Some(Range::new(0x1000, 1)));
    // A span touching three pages covers three pages.
    assert_eq!(
        Range::from_bytes(0x1000, 0x1001),
        Some(Range::new(0x1000, 2))
    );
    // Zero length is an empty range, not "one page".
    assert_eq!(Range::from_bytes(0x1000, 0), Some(Range::new(0x1000, 0)));
    // A span that runs off the top of the address space is rejected.
    assert_eq!(Range::from_bytes(u64::MAX - 1, 8), None);
}

#[test]
fn range_contains_range_and_overlaps() {
    let outer = Range::new(0x1_0000, 4);
    let inner = Range::new(0x1_1000, 1);
    assert!(outer.contains_range(inner));
    assert!(!inner.contains_range(outer));
    assert!(outer.overlaps(inner));
    assert!(inner.overlaps(outer));

    // Touching ranges share a border but no page.
    let left = Range::new(0x1000, 1);
    let right = Range::new(0x2000, 1);
    assert!(!left.overlaps(right));
    assert!(!right.overlaps(left));
    // Empty ranges overlap nothing.
    assert!(!left.overlaps(Range::new(0x1000, 0)));
}

#[test]
fn page_helpers_saturate_instead_of_wrapping() {
    assert_eq!(Range::page_of(0x1abc), Range::new(0x1000, 1));
    assert_eq!(Range::new(0x2000, 1).page_below(), 0x1000);
    // The page below page 0 would wrap: clamp to 0 (never a valid guard slot).
    assert_eq!(Range::new(0, 1).page_below(), 0);
    assert_eq!(audit::bytes_for_pages(u64::MAX), u64::MAX);
    assert_eq!(audit::pages_for_bytes(1), 1);
    assert_eq!(audit::pages_for_bytes(PAGE_SIZE), 1);
    assert_eq!(audit::pages_for_bytes(PAGE_SIZE + 1), 2);
}

#[test]
fn guard_slot_sits_directly_below_the_stack() {
    let stack = Range::new(0x60_0000, 4);
    assert_eq!(guard_slot(stack), Range::new(0x5f_f000, 1));
    // The guard slot is not part of the stack.
    assert!(!stack.contains(guard_slot(stack).start));
}

// ---------------------------------------------------------------------------
// Permission conversion (W^X at map time)
// ---------------------------------------------------------------------------

fn attrs_of(p: u8) -> Attrs {
    Attrs::new(perms_to_attrs(p))
}

#[test]
fn perms_convert_to_the_expected_page_attributes() {
    // Data: user, writable, not executable.
    let rw = attrs_of(perms::RW);
    assert!(rw.present() && rw.user() && rw.writable() && !rw.executable());

    // Code: user, executable, not writable.
    let rx = attrs_of(perms::RX);
    assert!(rx.present() && rx.user() && rx.executable() && !rx.writable());

    // Read-only: user, neither writable nor executable.
    let ro = attrs_of(perms::RO);
    assert!(ro.present() && ro.user() && !ro.writable() && !ro.executable());
}

#[test]
fn perms_never_produce_a_writable_executable_page() {
    // Exhaustive over every permission combination: W^X must hold for all of
    // them, including the nonsensical ones a hostile caller could pass.
    for bits in 0u8..8 {
        let a = attrs_of(bits);
        assert!(
            !(a.writable() && a.executable()),
            "perms {bits:#05b} produced a writable+executable page"
        );
        assert!(a.present(), "user pages must always be present");
        assert!(a.user(), "user pages must always be user-accessible");
    }
}

#[test]
fn perms_degrade_rwx_to_rw() {
    // Asking for read+write+execute must not yield execute.
    let rwx = attrs_of(perms::READ | perms::WRITE | perms::EXECUTE);
    assert_eq!(rwx.entry, perms_to_attrs(perms::RW));
    assert!(!rwx.executable());
    assert!(rwx.writable());
    // No permissions at all degrades to read-only.
    assert_eq!(attrs_of(0).entry, perms_to_attrs(perms::RO));
}

#[test]
fn user_perms_never_leak_supervisor_pages() {
    // The conversion is for *user* mappings only: every result carries USER,
    // so it can never be used to describe a supervisor mapping.
    for bits in 0u8..8 {
        assert!(attrs_of(bits).user());
    }
}

// ---------------------------------------------------------------------------
// Kernel image section split (PE section table -> text/rodata/data/bss)
// ---------------------------------------------------------------------------

#[test]
fn section_kind_decodes_the_pe_characteristics() {
    let exec_read = scn::MEM_EXECUTE | scn::MEM_READ | scn::CNT_CODE;
    let ro = scn::MEM_READ | scn::CNT_INITIALIZED_DATA;
    let rw = scn::MEM_READ | scn::MEM_WRITE | scn::CNT_INITIALIZED_DATA;
    let bss = scn::MEM_READ | scn::MEM_WRITE | scn::CNT_UNINITIALIZED_DATA;
    let reloc = scn::MEM_READ | scn::CNT_INITIALIZED_DATA | scn::MEM_DISCARDABLE;

    assert_eq!(section_kind(exec_read), SectionKind::Text);
    assert_eq!(section_kind(ro), SectionKind::Rodata);
    assert_eq!(section_kind(rw), SectionKind::Data);
    assert_eq!(section_kind(bss), SectionKind::Bss);
    // `.reloc` carries CNT_INITIALIZED_DATA but is discardable: it must not be
    // classified as rodata, or Stage B2 would try to map it read-only.
    assert_eq!(section_kind(reloc), SectionKind::Discarded);
    // A section with no recognised characteristic is not mapped either.
    assert_eq!(section_kind(0), SectionKind::Discarded);

    // The five sections a real AIOS kernel image contains (see
    // docs/MEMORY_LAYOUT.md): .text .rdata .data .eh_fram .reloc.
    assert_eq!(section_kind(0x6000_0020), SectionKind::Text);
    assert_eq!(section_kind(0x4000_0040), SectionKind::Rodata);
    assert_eq!(section_kind(0xC000_0040), SectionKind::Data);
    assert_eq!(section_kind(0x4200_0040), SectionKind::Discarded);
}

#[test]
fn section_attrs_enforce_wx_and_are_checkable() {
    for kind in SectionKind::ALL {
        let attrs = kind.attrs();
        if !kind.is_mappable() {
            // A discarded section must have no attributes at all, so it can
            // never be mapped by mistake.
            assert_eq!(attrs, 0, "{} must not be mappable", kind.name());
            assert!(!kind.attrs_satisfied(attrs));
            continue;
        }
        assert!(
            kind.attrs_satisfied(attrs),
            "{}: attrs {:#x} do not satisfy its own rule",
            kind.name(),
            attrs
        );
        // No mappable kind may end up writable *and* executable.
        let a = Attrs::new(attrs);
        assert!(
            !(a.writable() && a.executable()),
            "{} produced a writable+executable mapping",
            kind.name()
        );
        assert!(a.present(), "{} must be present", kind.name());
    }

    // Text is read+execute, rodata read-only, data/bss read-write.
    assert!(Attrs::new(SectionKind::Text.attrs()).executable());
    assert!(!Attrs::new(SectionKind::Text.attrs()).writable());
    assert!(!Attrs::new(SectionKind::Rodata.attrs()).writable());
    assert!(Attrs::new(SectionKind::Data.attrs()).writable());
    assert!(Attrs::new(SectionKind::Bss.attrs()).writable());
    assert_eq!(SectionKind::Data.attrs(), SectionKind::Bss.attrs());

    // Today's uniform identity-map attributes (`PRESENT|WRITABLE`, NX clear)
    // satisfy none of the section rules: without NX even a data page is
    // executable. That is exactly the `WX` finding the audit reports.
    let today = audit::flags::PRESENT | audit::flags::WRITABLE;
    assert!(Attrs::new(today).executable());
    for kind in SectionKind::ALL {
        assert!(
            !kind.attrs_satisfied(today),
            "{} must not be satisfied by today's identity-map attributes",
            kind.name()
        );
    }
}

#[test]
fn range_set_helpers_reject_bad_section_tables() {
    let image = Range::new(0x1000, 8);
    let text = [Range::new(0x1000, 2)];
    let rodata = [Range::new(0x3000, 3)];

    assert!(ranges_inside(image, &text));
    assert!(ranges_inside(image, &rodata));
    // The image is [0x1000, 0x9000): a section at 0x9000 is outside it.
    assert!(ranges_inside(image, &[Range::new(0x8000, 1)]));
    assert!(!ranges_inside(
        image,
        &[Range::new(0x1000, 2), Range::new(0x9000, 1)]
    ));

    assert!(ranges_disjoint(&[text[0], rodata[0]]));
    // Overlapping sections are a parse bug, not a layout.
    let two_pages = Range::new(0x1000, 2);
    assert!(!ranges_disjoint(&[two_pages, Range::new(0x2000, 2)]));
    // Containment counts as an overlap too.
    assert!(!ranges_disjoint(&[Range::new(0x1000, 3), two_pages]));
    // Empty ranges conflict with nothing and are ignored by the census.
    assert!(ranges_disjoint(&[Range::new(0x1000, 0); 4]));
    assert_eq!(pages_in(&[Range::new(0x1000, 2), Range::new(0x3000, 3)]), 5);
    assert_eq!(pages_in(&[Range::new(0x1000, 0)]), 0);
}

#[test]
fn align_up_rounds_to_a_power_of_two_and_rejects_bad_inputs() {
    assert_eq!(align_up(0x800, 0x200), Some(0x800));
    assert_eq!(align_up(0x801, 0x200), Some(0xA00));
    assert_eq!(align_up(0, 0x1000), Some(0));
    // Not a power of two, and a value that would overrun the address space.
    assert_eq!(align_up(0x800, 0x300), None);
    assert_eq!(align_up(0x800, 0), None);
    assert_eq!(align_up(u64::MAX, 0x1000), None);
}

// ---------------------------------------------------------------------------
// Guarded user stacks
// ---------------------------------------------------------------------------

#[test]
fn stack_layout_puts_the_guard_below_the_stack() {
    let run = Range::new(0x60_0000, 4);
    let (guard, stack) = stack_layout(run).expect("a 4-page run holds a guard + 3 pages");
    assert_eq!(guard, Range::new(0x60_0000, 1));
    assert_eq!(stack, Range::new(0x60_1000, 3));
    // The guard slot the audit checks is exactly the page the layout reserved.
    assert_eq!(guard_slot(stack), guard);
    // Guard and stack are disjoint and together cover the whole run.
    assert!(!guard.overlaps(stack));
    assert_eq!(guard.pages + stack.pages, run.pages);

    // Too small to hold a guard plus a usable page.
    assert_eq!(stack_layout(Range::new(0x1000, 1)), None);
    assert_eq!(stack_layout(Range::new(0x1000, 0)), None);
    // Two pages is the minimum: one guard, one usable.
    let (g, s) = stack_layout(Range::new(0x1000, 2)).unwrap();
    assert_eq!((g.pages, s.pages), (1, 1));
}

#[test]
fn stack_owns_excludes_the_guard_page() {
    let (_guard, stack) = stack_layout(Range::new(0x60_0000, 4)).unwrap();
    let guard_addr = 0x60_0000;

    // Everything inside the mapped stack is owned.
    assert!(stack_owns(stack, stack.start, PAGE_SIZE));
    assert!(stack_owns(stack, stack.start, 3 * PAGE_SIZE));
    assert!(stack_owns(stack, stack.start + 0x10, 8));
    // The guard page — and anything below the stack — is not, so the kernel
    // refuses the pointer instead of dereferencing an unmapped page.
    assert!(!stack_owns(stack, guard_addr, 1));
    assert!(!stack_owns(stack, guard_addr + 0xFFF, 1));
    assert!(!stack_owns(stack, guard_addr - 0x1000, 1));
    // A range straddling the boundary is refused as a whole.
    assert!(!stack_owns(stack, guard_addr, 2 * PAGE_SIZE));
    // One byte past the top of the stack is not owned.
    assert!(!stack_owns(stack, stack.start, 3 * PAGE_SIZE + 1));
    // A zero-length range is never "owned".
    assert!(!stack_owns(stack, stack.start, 0));
    // A range that overflows the address space is refused, not wrapped.
    assert!(!stack_owns(stack, u64::MAX - 1, 8));
}

// ---------------------------------------------------------------------------
// User-range validation
// ---------------------------------------------------------------------------

#[test]
fn user_range_rejects_null_and_the_low_guard_region() {
    assert_eq!(
        check_user_range(0, 8),
        Err(UserRangeError::InvalidAddress),
        "a NULL pointer must be rejected"
    );
    assert_eq!(
        check_user_range(USER_MIN - 1, 1),
        Err(UserRangeError::InvalidAddress)
    );
    assert_eq!(check_user_range(USER_MIN, 1), Ok(()));
    // A NULL-derived offset (ptr->field) is inside the refused region too.
    assert_eq!(
        check_user_range(0x100, 0x40),
        Err(UserRangeError::InvalidAddress)
    );
}

#[test]
fn user_range_rejects_non_user_addresses() {
    assert_eq!(
        check_user_range(USER_TOP, 1),
        Err(UserRangeError::InvalidAddress)
    );
    assert_eq!(
        check_user_range(0xffff_8000_0000_0000, 1),
        Err(UserRangeError::InvalidAddress)
    );
    assert_eq!(check_user_range(USER_TOP - 0x1000, 0x1000), Ok(()));
}

#[test]
fn user_range_rejects_overflow() {
    // The last byte of user space plus one byte overruns the range.
    assert_eq!(
        check_user_range(USER_TOP - 1, 2),
        Err(UserRangeError::Overflow)
    );
    // A length big enough to wrap the addition must not be accepted either.
    assert_eq!(
        check_user_range(0x10_0000, u64::MAX),
        Err(UserRangeError::Overflow)
    );
    assert_eq!(
        check_user_range(u64::MAX, 1),
        Err(UserRangeError::InvalidAddress)
    );
    // Exactly filling the space is fine.
    assert_eq!(check_user_range(USER_TOP - 0x1000, 0x1000), Ok(()));
}

#[test]
fn user_copy_enforces_the_size_cap() {
    assert_eq!(check_user_copy(0x10_0000, 0), Ok(()));
    assert_eq!(check_user_copy(0x10_0000, audit::MAX_USER_COPY), Ok(()));
    assert_eq!(
        check_user_copy(0x10_0000, audit::MAX_USER_COPY + 1),
        Err(UserRangeError::TooLong)
    );
    // The cap does not replace the bounds check: a bad address is still a bad
    // address, however small the copy.
    assert_eq!(check_user_copy(0, 1), Err(UserRangeError::InvalidAddress));
}

// ---------------------------------------------------------------------------
// Attribute decoding
// ---------------------------------------------------------------------------

#[test]
fn stable_attrs_drops_the_cpu_maintained_bits() {
    let dirty = audit::flags::ACCESSED | audit::flags::DIRTY;
    let entry = audit::flags::PRESENT | audit::flags::WRITABLE | dirty;
    // Two pages that differ only in A/D must compare equal, so the audit can
    // coalesce them into one run.
    assert_eq!(
        stable_attrs(entry),
        audit::flags::PRESENT | audit::flags::WRITABLE
    );
    assert_eq!(stable_attrs(entry), stable_attrs(entry & !dirty));
}

#[test]
fn cache_policy_follows_the_pat_pcd_pwt_triple() {
    // Default PAT MSR: 0=WB 1=WT 2=UC- 3=UC 4=WB 5=WP 6=UC 7=WT, indexed by
    // PAT:PCD:PWT. Only the reachable encodings are asserted here.
    let pcd = audit::flags::CACHE_DISABLE;
    let pwt = audit::flags::WRITE_THROUGH;
    let pat = audit::flags::PAT;
    assert_eq!(cache_policy(0), CachePolicy::WriteBack);
    assert_eq!(cache_policy(pwt), CachePolicy::WriteThrough);
    assert_eq!(cache_policy(pcd), CachePolicy::UncachableMinus);
    assert_eq!(cache_policy(pcd | pwt), CachePolicy::Uncachable);
    assert_eq!(cache_policy(pat | pcd), CachePolicy::WriteCombining);
    assert!(cache_policy(pcd).is_uncached());
    assert!(!cache_policy(0).is_uncached());
}

#[test]
fn attrs_perm_strings_are_stable() {
    let rw = Attrs::new(audit::flags::PRESENT | audit::flags::WRITABLE | audit::flags::NO_EXECUTE);
    assert_eq!(rw.perms(), "RW-");
    let rwx = Attrs::new(audit::flags::PRESENT | audit::flags::WRITABLE);
    assert_eq!(rwx.perms(), "RWX");
    let user_rx = Attrs::new(audit::flags::PRESENT | audit::flags::USER);
    assert_eq!(user_rx.perms(), "R-XU");
    let user_ro = Attrs::new(audit::flags::PRESENT | audit::flags::USER | audit::flags::NO_EXECUTE);
    assert_eq!(user_ro.perms(), "R--U");
}

// ---------------------------------------------------------------------------
// Audit classification
// ---------------------------------------------------------------------------

fn kernel_layout<'a>(
    text: &'a [Range],
    rodata: &'a [Range],
    data: &'a [Range],
    stacks: &'a [Range],
    mmio: &'a [Range],
) -> Layout<'a> {
    Layout {
        mem_top: 0x8000_0000,
        kernel_image: &[],
        kernel_text: text,
        kernel_rodata: rodata,
        kernel_data: data,
        kernel_heap: &[],
        mmio,
        stacks,
        user_text: &[],
        user_rodata: &[],
        user_data: &[],
        user_stack: &[],
        user_heap: &[],
    }
}

/// Supervisor read/write/executable: today's identity-map attributes.
fn sup() -> Attrs {
    Attrs::new(audit::flags::PRESENT | audit::flags::WRITABLE)
}

/// User read/write, non-executable: what `UserPageFlags::RW` maps to.
fn user_rw() -> Attrs {
    Attrs::new(perms_to_attrs(perms::RW))
}

#[test]
fn classify_splits_supervisor_pages_by_region() {
    let text = [Range::new(0x1000, 1)];
    let rodata = [Range::new(0x2000, 1)];
    let data = [Range::new(0x3000, 1)];
    let stacks = [Range::new(0x4000, 2)];
    let layout = kernel_layout(&text, &rodata, &data, &stacks, &[]);

    assert_eq!(
        classify(0x1000, 0x1000, sup(), &layout),
        RegionClass::KernelText
    );
    assert_eq!(
        classify(0x2000, 0x2000, sup(), &layout),
        RegionClass::KernelRodata
    );
    assert_eq!(
        classify(0x3000, 0x3000, sup(), &layout),
        RegionClass::KernelData
    );
    assert_eq!(
        classify(0x4000, 0x4000, sup(), &layout),
        RegionClass::KernelStack
    );
    // A multi-page stack classifies as stack for every page it covers.
    assert_eq!(
        classify(0x5000, 0x5000, sup(), &layout),
        RegionClass::KernelStack
    );
    // Past the end of the declared stack region: ordinary RAM again.
    assert_eq!(
        classify(0x6000, 0x6000, sup(), &layout),
        RegionClass::KernelOther
    );
}

#[test]
fn classify_treats_pages_outside_ram_as_mmio() {
    let layout = kernel_layout(&[], &[], &[], &[], &[]);
    // Above mem_top: not backed by RAM.
    assert_eq!(
        classify(0xFEE0_0000, 0xFEE0_0000, sup(), &layout),
        RegionClass::Mmio
    );
    // Inside a declared window: MMIO even below mem_top.
    let window = [Range::new(0x4000_0000, 16)];
    let layout = kernel_layout(&[], &[], &[], &[], &window);
    assert_eq!(
        classify(0x4000_1000, 0x4000_1000, sup(), &layout),
        RegionClass::Mmio
    );
    // Below mem_top and outside any window: ordinary RAM.
    assert_eq!(
        classify(0x1000, 0x1000, sup(), &layout),
        RegionClass::KernelOther
    );
}

#[test]
fn classify_splits_user_pages_by_region() {
    let text = [Range::new(0x40_0000, 2)];
    let data = [Range::new(0x40_2000, 2)];
    let stack = [Range::new(0x60_0000, 4)];
    let layout = Layout {
        mem_top: 0x8000_0000,
        kernel_image: &[],
        kernel_text: &[],
        kernel_rodata: &[],
        kernel_data: &[],
        kernel_heap: &[],
        mmio: &[],
        stacks: &[],
        user_text: &text,
        user_rodata: &[],
        user_data: &data,
        user_stack: &stack,
        user_heap: &[],
    };

    assert_eq!(
        classify(
            0x40_0000,
            0x1000,
            Attrs::new(perms_to_attrs(perms::RX)),
            &layout
        ),
        RegionClass::UserText
    );
    assert_eq!(
        classify(0x40_2000, 0x2000, user_rw(), &layout),
        RegionClass::UserData
    );
    assert_eq!(
        classify(0x60_0000, 0x3000, user_rw(), &layout),
        RegionClass::UserStack
    );
    // A user page outside every declared user region is still a user page.
    assert_eq!(
        classify(0x70_0000, 0x4000, user_rw(), &layout),
        RegionClass::UserOther
    );
}

#[test]
fn classify_marks_absent_pages_unmapped() {
    let layout = kernel_layout(&[], &[], &[], &[], &[]);
    let absent = Attrs::new(0);
    assert_eq!(
        classify(0x1000, 0x1000, absent, &layout),
        RegionClass::Unmapped
    );
    assert!(!absent.present());
}

#[test]
fn region_class_groups_are_consistent() {
    for class in RegionClass::ALL {
        // A class is either kernel, user, device, or absent — never two.
        let groups = [
            class.is_kernel(),
            class.is_user(),
            matches!(class, RegionClass::Mmio),
            matches!(class, RegionClass::Unmapped),
        ];
        assert_eq!(
            groups.iter().filter(|g| **g).count(),
            1,
            "class {} is in {} groups",
            class.name(),
            groups.iter().filter(|g| **g).count()
        );
    }
    assert!(RegionClass::KernelText.is_text());
    assert!(RegionClass::UserText.is_text());
    assert!(RegionClass::KernelRodata.is_rodata());
    assert!(RegionClass::KernelStack.is_stack());
    assert!(RegionClass::UserStack.is_stack());
    assert!(RegionClass::UserHeap.is_heap());
}

#[test]
fn region_class_all_matches_its_discriminants() {
    // `class_pages` in the kernel indexes an array by `class as usize`, so
    // `ALL` (which feeds COUNT) must stay in discriminant order.
    for (i, class) in RegionClass::ALL.iter().enumerate() {
        assert_eq!(
            *class as usize, i,
            "RegionClass::ALL is out of order at {i}"
        );
    }
    assert_eq!(RegionClass::COUNT, RegionClass::ALL.len());
}

// ---------------------------------------------------------------------------
// Violation policy
// ---------------------------------------------------------------------------

#[test]
fn check_flags_writable_executable_pages() {
    let wx = sup();
    assert!(wx.writable() && wx.executable());
    let v = check(0x1000, wx, RegionClass::KernelOther);
    assert!(v.contains(ViolationKind::WritableExecutable));
    // A properly split page is clean.
    let rx = Attrs::new(audit::flags::PRESENT);
    assert!(!check(0x1000, rx, RegionClass::KernelText).contains(ViolationKind::WritableExecutable));
    let rw = Attrs::new(audit::flags::PRESENT | audit::flags::WRITABLE | audit::flags::NO_EXECUTE);
    assert!(!check(0x1000, rw, RegionClass::KernelData).contains(ViolationKind::WritableExecutable));
}

#[test]
fn check_flags_user_reachable_kernel_pages() {
    // A kernel page mapped with the USER bit is reachable from ring 3.
    let user = Attrs::new(perms_to_attrs(perms::RW));
    let v = check(0x1000, user, RegionClass::KernelOther);
    assert!(v.contains(ViolationKind::UserAccessibleKernel));
    // The same attributes on a user region are correct, not a violation.
    assert!(
        !check(0x1000, user, RegionClass::UserData).contains(ViolationKind::UserAccessibleKernel)
    );
    // A supervisor kernel page is fine.
    assert!(!check(0x1000, sup(), RegionClass::KernelOther)
        .contains(ViolationKind::UserAccessibleKernel));
}

#[test]
fn check_flags_executable_stacks_and_heaps() {
    let exec = Attrs::new(audit::flags::PRESENT | audit::flags::USER);
    assert!(check(0, exec, RegionClass::UserStack).contains(ViolationKind::ExecutableStack));
    assert!(check(0, exec, RegionClass::KernelStack).contains(ViolationKind::ExecutableStack));
    assert!(check(0, exec, RegionClass::UserHeap).contains(ViolationKind::ExecutableHeap));

    let nx = Attrs::new(perms_to_attrs(perms::RW));
    assert!(!check(0, nx, RegionClass::UserStack).contains(ViolationKind::ExecutableStack));
    assert!(!check(0, nx, RegionClass::UserHeap).contains(ViolationKind::ExecutableHeap));
    // A non-stack executable page is ordinary code, not a violation.
    assert!(!check(0, exec, RegionClass::UserText).contains(ViolationKind::ExecutableStack));
}

#[test]
fn check_flags_writable_text_and_rodata() {
    let writable =
        Attrs::new(audit::flags::PRESENT | audit::flags::WRITABLE | audit::flags::NO_EXECUTE);
    assert!(check(0, writable, RegionClass::KernelText).contains(ViolationKind::WritableText));
    assert!(check(0, writable, RegionClass::UserText).contains(ViolationKind::WritableText));
    assert!(check(0, writable, RegionClass::KernelRodata).contains(ViolationKind::WritableRodata));
    assert!(check(0, writable, RegionClass::UserRodata).contains(ViolationKind::WritableRodata));

    let read_only = Attrs::new(audit::flags::PRESENT | audit::flags::NO_EXECUTE);
    assert!(!check(0, read_only, RegionClass::KernelText).contains(ViolationKind::WritableText));
    assert!(!check(0, read_only, RegionClass::KernelRodata).contains(ViolationKind::WritableRodata));
    // Writable *data* is expected, not a violation.
    assert!(!check(0, writable, RegionClass::KernelData).contains(ViolationKind::WritableText));
}

#[test]
fn check_flags_user_reachable_and_cacheable_mmio() {
    let user_rw = Attrs::new(perms_to_attrs(perms::RW));
    let v = check(0xFEE0_0000, user_rw, RegionClass::Mmio);
    assert!(v.contains(ViolationKind::UserAccessibleMmio));
    assert!(
        v.contains(ViolationKind::CacheableMmio),
        "MMIO must not be cacheable"
    );

    // Supervisor + uncached is the target state: no findings at all.
    let uncached = Attrs::new(
        audit::flags::PRESENT
            | audit::flags::WRITABLE
            | audit::flags::NO_EXECUTE
            | audit::flags::CACHE_DISABLE,
    );
    assert!(
        check(0xFEE0_0000, uncached, RegionClass::Mmio).is_empty(),
        "a supervisor, non-executable, uncached device mapping is clean"
    );
}

#[test]
fn check_is_silent_for_unmapped_pages() {
    // A hole in the address space (a real guard page) violates nothing.
    let absent = Attrs::new(0);
    assert!(check(0x1000, absent, RegionClass::Unmapped).is_empty());
}

#[test]
fn violations_bitmask_round_trips() {
    let mut v = Violations::empty();
    assert!(v.is_empty());
    assert_eq!(v.count(), 0);
    v.insert(ViolationKind::WritableExecutable);
    v.insert(ViolationKind::WritableText);
    // Inserting the same kind twice is idempotent.
    v.insert(ViolationKind::WritableText);
    assert_eq!(v.count(), 2);
    assert!(v.contains(ViolationKind::WritableExecutable));
    assert!(v.contains(ViolationKind::WritableText));
    assert!(!v.contains(ViolationKind::UserAccessibleKernel));

    let kinds: Vec<ViolationKind> = v.iter().collect();
    assert_eq!(kinds.len(), 2);
    assert!(kinds.contains(&ViolationKind::WritableExecutable));
    assert!(kinds.contains(&ViolationKind::WritableText));
}

#[test]
fn every_violation_kind_has_a_unique_code_and_bit() {
    let mut codes = std::collections::HashSet::new();
    for kind in ViolationKind::ALL {
        assert!(codes.insert(kind.code()), "duplicate code {}", kind.code());
        assert!(!kind.description().is_empty());
        // Each kind owns exactly one bit in the mask.
        let mut v = Violations::empty();
        v.insert(kind);
        assert_eq!(v.count(), 1);
        assert_eq!(v.iter().collect::<Vec<_>>(), vec![kind]);
    }
    assert_eq!(codes.len(), ViolationKind::ALL.len());
}

#[test]
fn guard_page_semantics_for_a_user_stack() {
    // Reproduce the audit's guard decision without page tables: a stack is
    // guarded only if the page below it is absent.
    let stack = Range::new(0x60_0000, 4);
    let slot = guard_slot(stack);

    // Present and user-accessible: not a guard at all (NO_GUARD).
    let mapped_user = Attrs::new(perms_to_attrs(perms::RW));
    assert_eq!(
        classify(
            slot.start,
            slot.start,
            mapped_user,
            &Layout::empty(0x8000_0000)
        ),
        RegionClass::UserOther
    );
    // Present but supervisor-only: contains ring 3, not the kernel
    // (GUARD_SUPER) — the state the current mirrored layout produces.
    let mapped_sup = sup();
    assert_eq!(
        classify(
            slot.start,
            slot.start,
            mapped_sup,
            &Layout::empty(0x8000_0000)
        ),
        RegionClass::KernelOther
    );
    // Absent: a real guard page, and `check` reports nothing for it.
    let absent = Attrs::new(0);
    assert_eq!(
        classify(slot.start, slot.start, absent, &Layout::empty(0x8000_0000)),
        RegionClass::Unmapped
    );
    assert!(check(slot.start, absent, RegionClass::Unmapped).is_empty());
}
