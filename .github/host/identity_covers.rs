// Each module includes the real kernel items with independent statics. This
// keeps the unpublished case isolated and lets the test harness run in parallel.
// Addresses are numeric inputs only; no fabricated pointer is dereferenced.

mod unpublished {
    include!(env!("AIOS_IDENTITY_COVERS_PATH"));

    #[test]
    fn nothing_published_is_refused() {
        assert!(!identity_covers(0x1000, 1));
        // The same reader sees the first publication. A rejected second
        // publisher must not replace the table or disturb existing coverage.
        assert!(set_phys_ranges(&[PhysRange { start: 0x1000, end: 0x2000 }]));
        assert!(identity_covers(0x1000, 1));
        assert!(!set_phys_ranges(&[PhysRange { start: 0x3000, end: 0x4000 }]));
        assert!(identity_covers(0x1000, 0x1000));
        assert!(!identity_covers(0x3000, 1));
    }
}

mod inside {
    include!(env!("AIOS_IDENTITY_COVERS_PATH"));

    #[test]
    fn one_range_interior_is_covered() {
        assert!(set_phys_ranges(&[PhysRange {
            start: 0x1000,
            end: 0x2000,
        }]));
        assert!(identity_covers(0x1100, 0x100));
    }
}

mod exact_end {
    include!(env!("AIOS_IDENTITY_COVERS_PATH"));

    #[test]
    fn exact_range_end_is_covered() {
        assert!(set_phys_ranges(&[PhysRange {
            start: 0x1000,
            end: 0x2000,
        }]));
        assert!(identity_covers(0x1000, 0x1000));
    }
}

mod past_end {
    include!(env!("AIOS_IDENTITY_COVERS_PATH"));

    #[test]
    fn one_byte_past_range_end_is_refused() {
        assert!(set_phys_ranges(&[PhysRange {
            start: 0x1000,
            end: 0x2000,
        }]));
        assert!(!identity_covers(0x1000, 0x1001));
    }
}

mod gap {
    include!(env!("AIOS_IDENTITY_COVERS_PATH"));

    #[test]
    fn spanning_two_ranges_with_gap_is_refused() {
        assert!(set_phys_ranges(&[
            PhysRange {
                start: 0x1000,
                end: 0x2000,
            },
            PhysRange {
                start: 0x3000,
                end: 0x4000,
            },
        ]));
        // The request touches both ranges and every byte of the gap.
        assert!(!identity_covers(0x1fff, 0x1002));
    }
}

mod overflow {
    include!(env!("AIOS_IDENTITY_COVERS_PATH"));

    #[test]
    fn address_plus_length_overflow_is_refused() {
        let start = u64::MAX - 0x0fff;
        assert!(set_phys_ranges(&[PhysRange {
            start,
            end: u64::MAX,
        }]));
        // start + 0x1000 is 2^64. A wrapping implementation would produce
        // end = 0 and wrongly accept this high range.
        assert!(!identity_covers(start, 0x1000));
    }
}
