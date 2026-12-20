//! Test the kernel's actual root validation/publication and pre-exit span policy.
#[path = "../../kernel/src/acpi/root.rs"]
mod root;
use root::{Root, RootSnapshot, MAX_RSDP_BYTES, RSDP_V1_BYTES, RSDP_V2_BYTES};

fn balance(bytes: &mut [u8]) {
    bytes[8] = 0;
    bytes[32] = 0;
    bytes[8] = 0u8.wrapping_sub(bytes[..20].iter().fold(0u8, |a, b| a.wrapping_add(*b)));
    bytes[32] = 0u8.wrapping_sub(bytes.iter().fold(0u8, |a, b| a.wrapping_add(*b)));
}

fn valid_root(len: usize) -> Vec<u8> {
    let mut bytes = vec![0; len];
    bytes[..8].copy_from_slice(b"RSD PTR ");
    bytes[15] = 2;
    bytes[20..24].copy_from_slice(&(len as u32).to_le_bytes());
    bytes[24..32].copy_from_slice(&0x8000u64.to_le_bytes());
    balance(&mut bytes);
    bytes
}

fn valid_rsdt_root(rsdt: u32) -> Vec<u8> {
    let mut bytes = vec![0; RSDP_V1_BYTES];
    bytes[..8].copy_from_slice(b"RSD PTR ");
    bytes[15] = 0;
    bytes[16..20].copy_from_slice(&rsdt.to_le_bytes());
    // ACPI 1.0 publishes no extended checksum; only the 20-byte prefix balances.
    bytes[8] = 0u8.wrapping_sub(bytes[..20].iter().fold(0u8, |a, b| a.wrapping_add(*b)));
    bytes
}

#[test]
fn root_checksums_are_validated_before_publication() {
    let bytes = valid_root(RSDP_V2_BYTES);
    for corrupt in [8, 32] {
        let mut bad = bytes.clone();
        bad[corrupt] ^= 1;
        let snapshot = RootSnapshot::new();
        assert!(snapshot.capture(0x1000, &bad).is_err());
        assert_eq!(snapshot.get(), None);
        assert_eq!(snapshot.bytes(), None);
    }
    let snapshot = RootSnapshot::new();
    assert_eq!(snapshot.capture(0x1000, &bytes), Ok(()));
    assert_eq!(snapshot.get(), Some(Root { rsdp: 0x1000, xsdt: 0x8000 }));
}

#[test]
fn missing_truncated_or_unsupported_roots_are_refused() {
    let valid = valid_root(RSDP_V2_BYTES);
    for bytes in [&[][..], &valid[..20], &valid[..35]] {
        let snapshot = RootSnapshot::new();
        assert!(snapshot.capture(0x1000, bytes).is_err());
        assert_eq!(snapshot.get(), None);
        assert_eq!(snapshot.bytes(), None);
    }
    assert!(RootSnapshot::new().capture(0, &valid).is_err());
    assert!(RootSnapshot::new().capture(u64::MAX - 16, &valid).is_err());
    for fault in 0..5 {
        let mut bad = valid.clone();
        match fault {
            0 => bad[0] = b'X',
            1 => bad[15] = 0,
            2 => bad[20..24].copy_from_slice(&35u32.to_le_bytes()),
            3 => bad[20..24].copy_from_slice(&((MAX_RSDP_BYTES + 1) as u32).to_le_bytes()),
            _ => bad[24..32].fill(0),
        }
        balance(&mut bad);
        let snapshot = RootSnapshot::new();
        assert!(snapshot.capture(0x1000, &bad).is_err());
        assert_eq!(snapshot.get(), None);
        assert_eq!(snapshot.bytes(), None);
    }
}

#[test]
fn root_snapshot_is_owned_and_immutable_after_capture() {
    let mut bytes = valid_root(RSDP_V2_BYTES);
    let snapshot = RootSnapshot::new();
    assert_eq!(snapshot.get(), None);
    snapshot.capture(0x1000, &bytes).unwrap();
    let captured = bytes.clone();
    bytes[24..32].copy_from_slice(&0x9000u64.to_le_bytes());
    balance(&mut bytes);
    assert_eq!(root::check_rsdp(&bytes), Ok(0x9000));
    assert_eq!(snapshot.get(), Some(Root { rsdp: 0x1000, xsdt: 0x8000 }));
    assert!(snapshot.capture(0x2000, &bytes).is_err());
    bytes.fill(0);
    drop(bytes);
    assert_eq!(snapshot.bytes(), Some(captured.as_slice()));
    assert_eq!(snapshot.get(), Some(Root { rsdp: 0x1000, xsdt: 0x8000 }));
}

#[test]
fn extended_root_checksum_covers_its_declared_length() {
    let mut bytes = valid_root(64);
    assert_eq!(root::root_length(&bytes[..RSDP_V2_BYTES]), Ok(64));
    assert_eq!(root::check_rsdp(&bytes), Ok(0x8000));
    let snapshot = RootSnapshot::new();
    snapshot.capture(0x1000, &bytes).unwrap();
    assert_eq!(snapshot.bytes(), Some(bytes.as_slice()));
    assert!(root::check_rsdp(&bytes[..RSDP_V2_BYTES]).is_err());
    bytes[63] ^= 1;
    assert!(root::check_rsdp(&bytes).is_err());
    bytes[63] ^= 1;
    bytes.push(7); // The checksum covers the declared 64 bytes, not trailing memory.
    assert_eq!(root::check_rsdp(&bytes), Ok(0x8000));
}

#[test]
fn root_reads_require_complete_checked_ram_coverage() {
    let covers = |addr, len, ranges: &[(u64, u64)]| {
        root::span_covered(addr, len, ranges.iter().copied())
    };
    assert!(!covers(0x1000, 36, &[]));
    assert!(!covers(0, 36, &[(0, 1)]));
    assert!(!covers(0x1000, 0, &[(0x1000, 1)]));
    assert!(covers(0x1ff0, 36, &[(0x2000, 1), (0x1000, 1)]));
    assert!(!covers(0x1ff0, 36, &[(0x1000, 1), (0x3000, 1)]));
    assert!(covers(0x1fd0, 36, &[(0x1000, 1)]));
    assert!(!covers(0x1fd0, 64, &[(0x1000, 1)]));
    assert!(covers(0x1_0000_1ff0, 36, &[(0x1_0000_2000, 1), (0x1_0000_1000, 1)]));
    assert!(!covers(u64::MAX - 16, 36, &[(u64::MAX - 4095, 1)]));
    assert!(!covers(0x1000, 36, &[(0x1000, u64::MAX)]));
}

#[test]
fn xsdt_header_address_overflow_is_refused() {
    let mut bytes = valid_root(RSDP_V2_BYTES);
    bytes[24..32].copy_from_slice(&(u64::MAX - 16).to_le_bytes());
    balance(&mut bytes);
    let snapshot = RootSnapshot::new();
    assert!(snapshot.capture(0x1000, &bytes).is_err());
    assert_eq!(snapshot.get(), None);
}

#[test]
fn revision_zero_rsdp_publishes_the_rsdt_address() {
    let bytes = valid_rsdt_root(0x9000);
    assert_eq!(root::root_length(&bytes), Ok(RSDP_V1_BYTES));
    assert_eq!(root::check_rsdp(&bytes), Ok(0x9000));
    let snapshot = RootSnapshot::new();
    assert_eq!(snapshot.capture(0x1000, &bytes), Ok(()));
    assert_eq!(snapshot.get(), Some(Root { rsdp: 0x1000, xsdt: 0x9000 }));
    assert_eq!(snapshot.bytes(), Some(bytes.as_slice()));

    // The published root is owned: later edits to the caller's bytes and to a
    // second valid RSDP cannot change what the post-exit parsers will see.
    let mut changed = bytes.clone();
    changed[16..20].copy_from_slice(&0xa000u32.to_le_bytes());
    changed[8] = 0;
    changed[8] = 0u8.wrapping_sub(changed[..20].iter().fold(0u8, |a, b| a.wrapping_add(*b)));
    assert_eq!(root::check_rsdp(&changed), Ok(0xa000));
    assert_eq!(snapshot.get(), Some(Root { rsdp: 0x1000, xsdt: 0x9000 }));
}

#[test]
fn revision_zero_rsdt_requires_a_present_address_and_a_balanced_checksum() {
    let mut bytes = valid_rsdt_root(0);
    assert!(root::check_rsdp(&bytes).is_err());
    let snapshot = RootSnapshot::new();
    assert!(snapshot.capture(0x1000, &bytes).is_err());
    assert_eq!(snapshot.get(), None);
    assert_eq!(snapshot.bytes(), None);

    let mut bytes = valid_rsdt_root(0x9000);
    bytes[8] ^= 1;
    assert!(root::check_rsdp(&bytes).is_err());
    let snapshot = RootSnapshot::new();
    assert!(snapshot.capture(0x1000, &bytes).is_err());
    assert_eq!(snapshot.get(), None);
    assert_eq!(snapshot.bytes(), None);
}

#[test]
fn revision_one_is_still_refused() {
    let mut bytes = valid_root(RSDP_V2_BYTES);
    bytes[15] = 1;
    balance(&mut bytes);
    assert!(root::check_rsdp(&bytes).is_err());
    let snapshot = RootSnapshot::new();
    assert!(snapshot.capture(0x1000, &bytes).is_err());
    assert_eq!(snapshot.get(), None);
    assert_eq!(snapshot.bytes(), None);
}

/// Place the root at the end of an actual page-sized firmware-data range.
/// Every attempted read is recorded and must fit; no raw memory is involved.
fn staged_at_range_end(
    bytes: &[u8],
    available: usize,
) -> (Result<usize, &'static str>, Vec<(&'static str, usize)>) {
    let events = std::cell::RefCell::new(Vec::new());
    let addr = 0x2000 - available as u64;
    let ranges = [(0x1000, 1)];
    let result = root::capture_length(
        |len| {
            events.borrow_mut().push(("cover", len));
            root::span_covered(addr, len, ranges.iter().copied())
        },
        |len| {
            events.borrow_mut().push(("read", len));
            assert!(len <= available, "read exceeds covered firmware data");
            &bytes[..len]
        },
    );
    (result, events.into_inner())
}

#[test]
fn staged_revision_zero_fits_exactly_twenty_bytes_at_range_end() {
    let bytes = valid_rsdt_root(0x9000);
    let (result, events) = staged_at_range_end(&bytes, RSDP_V1_BYTES);
    assert_eq!(result, Ok(RSDP_V1_BYTES));
    assert_eq!(events, [("cover", 20), ("read", 20), ("cover", 20)]);
    let snapshot = RootSnapshot::new();
    snapshot.capture(0x2000 - 20, &bytes[..result.unwrap()]).unwrap();
    assert_eq!(snapshot.get(), Some(Root { rsdp: 0x2000 - 20, xsdt: 0x9000 }));
    assert_eq!(snapshot.bytes(), Some(bytes.as_slice()));
}

#[test]
fn staged_nineteen_byte_coverage_refuses_before_any_read() {
    let bytes = valid_rsdt_root(0x9000);
    let (result, events) = staged_at_range_end(&bytes, 19);
    assert_eq!(result, Err("RSDP: header is outside readable firmware data RAM"));
    assert_eq!(events, [("cover", 20)]);
}

#[test]
fn staged_revision_two_with_short_extension_reads_only_twenty_bytes() {
    let bytes = valid_root(RSDP_V2_BYTES);
    for available in [20, 35] {
        let (result, events) = staged_at_range_end(&bytes, available);
        assert_eq!(result, Err("RSDP: header is outside readable firmware data RAM"));
        assert_eq!(events, [("cover", 20), ("read", 20), ("cover", 36)]);
    }
}

#[test]
fn staged_revision_two_fits_a_covered_thirty_six_byte_header() {
    let bytes = valid_root(RSDP_V2_BYTES);
    let (result, events) = staged_at_range_end(&bytes, RSDP_V2_BYTES);
    assert_eq!(result, Ok(RSDP_V2_BYTES));
    assert_eq!(events, [
        ("cover", 20), ("read", 20), ("cover", 36), ("read", 36), ("cover", 36),
    ]);
    let snapshot = RootSnapshot::new();
    snapshot.capture(0x2000 - 36, &bytes[..result.unwrap()]).unwrap();
    assert_eq!(snapshot.get(), Some(Root { rsdp: 0x2000 - 36, xsdt: 0x8000 }));
}

#[test]
fn staged_declared_body_requires_coverage_beyond_the_extension() {
    let bytes = valid_root(64);
    let expected_events = [
        ("cover", 20), ("read", 20), ("cover", 36), ("read", 36), ("cover", 64),
    ];
    let (result, events) = staged_at_range_end(&bytes, 36);
    assert_eq!(result, Err("RSDP: declared body is outside readable firmware data RAM"));
    assert_eq!(events, expected_events);
    let (result, events) = staged_at_range_end(&bytes, 64);
    assert_eq!(result, Ok(64));
    assert_eq!(events, expected_events);
    let snapshot = RootSnapshot::new();
    snapshot.capture(0x2000 - 64, &bytes[..result.unwrap()]).unwrap();
    assert_eq!(snapshot.bytes(), Some(bytes.as_slice()));
}

// Exercise the shipped staging and span helpers together. Reads are borrowed
// from owned test data, recorded, and independently required to fit coverage.
fn staged_with_ranges(
    bytes: &[u8],
    addr: u64,
    ranges: &[(u64, u64)],
) -> (Result<usize, &'static str>, Vec<(&'static str, usize)>) {
    let events = std::cell::RefCell::new(Vec::new());
    let result = root::capture_length(
        |len| {
            events.borrow_mut().push(("cover", len));
            root::span_covered(addr, len, ranges.iter().copied())
        },
        |len| {
            events.borrow_mut().push(("read", len));
            assert!(root::span_covered(addr, len, ranges.iter().copied()));
            &bytes[..len]
        },
    );
    (result, events.into_inner())
}

#[test]
fn staged_no_admitted_ranges_refuses_without_reading() {
    for bytes in [valid_rsdt_root(0x9000), valid_root(64)] {
        let (result, events) = staged_with_ranges(&bytes, 0x1000, &[]);
        assert_eq!(result, Err("RSDP: header is outside readable firmware data RAM"));
        assert_eq!(events, [("cover", 20)]);
    }
}

#[test]
fn staged_boundary_matrix_stops_at_the_first_failed_stage() {
    // Each count is the exact bytes remaining in the single admitted range.
    for (bytes, available, expected, reads) in [
        (valid_rsdt_root(0x9000), 19, Err("RSDP: header is outside readable firmware data RAM"), vec![]),
        (valid_rsdt_root(0x9000), 20, Ok(20), vec![20]),
        (valid_root(36), 19, Err("RSDP: header is outside readable firmware data RAM"), vec![]),
        (valid_root(36), 20, Err("RSDP: header is outside readable firmware data RAM"), vec![20]),
        (valid_root(36), 35, Err("RSDP: header is outside readable firmware data RAM"), vec![20]),
        (valid_root(36), 36, Ok(36), vec![20, 36]),
        (valid_root(64), 35, Err("RSDP: header is outside readable firmware data RAM"), vec![20]),
        (valid_root(64), 36, Err("RSDP: declared body is outside readable firmware data RAM"), vec![20, 36]),
        (valid_root(64), 63, Err("RSDP: declared body is outside readable firmware data RAM"), vec![20, 36]),
        (valid_root(64), 64, Ok(64), vec![20, 36]),
    ] {
        let (result, events) = staged_at_range_end(&bytes, available);
        assert_eq!(result, expected, "revision {}, available {available}", bytes[15]);
        assert_eq!(events.iter().filter_map(|&(kind, len)| (kind == "read").then_some(len))
            .collect::<Vec<_>>(), reads);
        let failed_len = match (available, bytes[15]) {
            (0..=19, _) => Some(20),
            (20..=35, 2) => Some(36),
            (36..=63, 2) if bytes.len() == 64 => Some(64),
            _ => None,
        };
        if let Some(len) = failed_len {
            assert_eq!(events.last(), Some(&("cover", len)));
        }
    }
}

#[test]
fn staged_each_read_stage_can_cross_abutting_ranges_in_either_order() {
    let bytes = valid_root(64);
    for ranges in [vec![(0x1000, 1), (0x2000, 1)],
                   vec![(0x2000, 1), (0x1000, 1)],
                   vec![(0x1000, 2), (0x2000, 1)]] {
        // Respectively cross the range end in the 20-, 36-, or 64-byte span.
        for available in [19, 35, 63] {
            let addr = 0x2000 - available;
            let (result, events) = staged_with_ranges(&bytes, addr, &ranges);
            assert_eq!(result, Ok(64));
            assert_eq!(events, [("cover", 20), ("read", 20), ("cover", 36),
                ("read", 36), ("cover", 64)]);
            let snapshot = RootSnapshot::new();
            snapshot.capture(addr, &bytes[..result.unwrap()]).unwrap();
            assert_eq!(snapshot.bytes(), Some(bytes.as_slice()));
        }
    }
}

#[test]
fn staged_a_gap_at_each_stage_refuses_despite_a_later_range() {
    let bytes = valid_root(64);
    for ranges in [vec![(0x1000, 1), (0x3000, 1)],
                   vec![(0x3000, 1), (0x1000, 1)]] {
        for (available, expected, events) in [
            (19, Err("RSDP: header is outside readable firmware data RAM"),
                vec![("cover", 20)]),
            (35, Err("RSDP: header is outside readable firmware data RAM"),
                vec![("cover", 20), ("read", 20), ("cover", 36)]),
            (63, Err("RSDP: declared body is outside readable firmware data RAM"),
                vec![("cover", 20), ("read", 20), ("cover", 36), ("read", 36), ("cover", 64)]),
        ] {
            let actual = staged_with_ranges(&bytes, 0x2000 - available, &ranges);
            assert_eq!(actual, (expected, events));
        }
    }
}

#[test]
fn staged_address_overflow_at_each_stage_prevents_the_next_read() {
    let bytes = valid_root(64);
    // This synthetic interval has a representable exclusive end of u64::MAX.
    // It tests checked arithmetic, not firmware descriptor alignment admission.
    let ranges = [(u64::MAX - 4096, 1)];
    for (available, expected, events) in [
        (19, Err("RSDP: header is outside readable firmware data RAM"),
            vec![("cover", 20)]),
        (35, Err("RSDP: header is outside readable firmware data RAM"),
            vec![("cover", 20), ("read", 20), ("cover", 36)]),
        (63, Err("RSDP: declared body is outside readable firmware data RAM"),
            vec![("cover", 20), ("read", 20), ("cover", 36), ("read", 36), ("cover", 64)]),
    ] {
        let actual = staged_with_ranges(&bytes, u64::MAX - available, &ranges);
        assert_eq!(actual, (expected, events));
    }
    for ranges in [vec![(0x1000, u64::MAX)], vec![(u64::MAX - 4095, 1)]] {
        let (result, events) = staged_with_ranges(&bytes, 0x1000, &ranges);
        assert_eq!(result, Err("RSDP: header is outside readable firmware data RAM"));
        assert_eq!(events, [("cover", 20)]);
    }
}

#[test]
fn staged_short_reader_stops_before_any_later_stage() {
    let bytes = valid_root(64);
    for short_at in [20, 36] {
        let events = std::cell::RefCell::new(Vec::new());
        let result = root::capture_length(
            |len| {
                events.borrow_mut().push(("cover", len));
                root::span_covered(0x1000, len, [(0x1000, 1)].into_iter())
            },
            |len| {
                events.borrow_mut().push(("read", len));
                &bytes[..if len == short_at { len - 1 } else { len }]
            },
        );
        let expected = if short_at == 20 {
            (Err("RSDP: ACPI 1.0 header is truncated"), vec![("cover", 20), ("read", 20)])
        } else {
            (Err("RSDP: ACPI 2.0 header is truncated"),
                vec![("cover", 20), ("read", 20), ("cover", 36), ("read", 36)])
        };
        assert_eq!((result, events.into_inner()), expected);
    }
}

#[test]
fn staged_maximum_declared_length_requires_its_last_byte() {
    let bytes = valid_root(MAX_RSDP_BYTES);
    let expected_events = [("cover", 20), ("read", 20), ("cover", 36),
        ("read", 36), ("cover", MAX_RSDP_BYTES)];
    let (result, events) = staged_at_range_end(&bytes, MAX_RSDP_BYTES - 1);
    assert_eq!(result, Err("RSDP: declared body is outside readable firmware data RAM"));
    assert_eq!(events, expected_events);
    let (result, events) = staged_at_range_end(&bytes, MAX_RSDP_BYTES);
    assert_eq!(result, Ok(MAX_RSDP_BYTES));
    assert_eq!(events, expected_events);
    let snapshot = RootSnapshot::new();
    snapshot.capture(0x1000, &bytes[..result.unwrap()]).unwrap();
    assert_eq!(snapshot.bytes(), Some(bytes.as_slice()));
}

// Execute the kernel's actual descriptor admission policy. These tests call
// the pure helper the kernel calls (`root::readable_ranges`), so the five-type
// allowlist is checked by behaviour instead of a source-text pin. No raw
// firmware pointer, MemoryDb or UEFI service is involved.
#[test]
fn root_descriptor_filter_admits_each_of_the_five_firmware_types() {
    use root::readable_type as ty;
    for raw in [
        ty::LOADER_DATA,
        ty::BOOT_SERVICES_DATA,
        ty::RUNTIME_SERVICES_DATA,
        ty::ACPI_RECLAIM,
        ty::ACPI_NON_VOLATILE,
    ] {
        assert!(ty::is_admitted(raw), "raw type {raw} must be admitted");
        let descriptors = [(raw, 0x1000u64, 1u64)];
        assert!(
            root::span_covered(0x1000, 36, root::readable_ranges(descriptors.into_iter())),
            "raw type {raw} must cover the root"
        );
    }
}

#[test]
fn root_descriptor_filter_refuses_every_other_type() {
    // 0 reserved, 1 loader code, 3 boot-services code, 5 runtime code,
    // 7 conventional, 8 unusable, 11 MMIO, 12 MMIO port, 13 PAL, 14
    // persistent, 15 unaccepted, 16 MAX, then OEM / OS-loader / custom space.
    for raw in [
        0u32, 1, 3, 5, 7, 8, 11, 12, 13, 14, 15, 16,
        0x1234, 0x7000_0000, 0x8000_0000, u32::MAX,
    ] {
        assert!(!root::readable_type::is_admitted(raw), "raw type {raw:#x} must be refused");
        let descriptors = [(raw, 0x1000u64, 1u64)];
        assert!(
            !root::span_covered(0x1000, 36, root::readable_ranges(descriptors.into_iter())),
            "raw type {raw:#x} must not cover the root"
        );
    }
}

#[test]
fn root_descriptor_filter_respects_abutting_and_boundary_descriptors() {
    use root::readable_type as ty;
    // A 36-byte root at 0x1ff0 crosses the 0x1000 -> 0x2000 page boundary:
    // both pages must be admitted, in either descriptor order.
    let crossing = [(ty::LOADER_DATA, 0x1000u64, 1u64),
                    (ty::ACPI_RECLAIM, 0x2000u64, 1u64)];
    for pair in [crossing, [crossing[1], crossing[0]],
                 [(ty::BOOT_SERVICES_DATA, 0x1000u64, 1u64),
                  (ty::ACPI_NON_VOLATILE, 0x2000u64, 1u64)]] {
        assert!(root::span_covered(
            0x1ff0, 36, root::readable_ranges(pair.into_iter()),
        ));
    }
    // A refused neighbour on either side of the crossing breaks coverage.
    for pair in [
        [(ty::LOADER_DATA, 0x1000u64, 1u64), (0u32, 0x2000u64, 1u64)],
        [(8u32, 0x1000u64, 1u64), (ty::ACPI_RECLAIM, 0x2000u64, 1u64)],
        [(11u32, 0x1000u64, 1u64), (ty::LOADER_DATA, 0x2000u64, 1u64)],
    ] {
        assert!(!root::span_covered(
            0x1ff0, 36, root::readable_ranges(pair.into_iter()),
        ));
    }
    // A single admitted page covers a read ending exactly at the page edge,
    // but not one byte past it.
    let one_page = [(ty::RUNTIME_SERVICES_DATA, 0x1000u64, 1u64)];
    assert!(root::span_covered(
        0x1fec, 20, root::readable_ranges(one_page.into_iter()),
    ));
    assert!(!root::span_covered(
        0x1fec, 21, root::readable_ranges(one_page.into_iter()),
    ));
    // Classification is per descriptor: a refused descriptor for a page does
    // not cancel an admitted descriptor for the same page.
    let mixed = [(1u32, 0x1000u64, 1u64), (ty::BOOT_SERVICES_DATA, 0x1000u64, 1u64)];
    assert!(root::span_covered(
        0x1000, 36, root::readable_ranges(mixed.into_iter()),
    ));
}

#[test]
fn root_descriptor_filter_admits_exactly_the_literal_five_values() {
    // Independent pin of the numeric identities: the other tests feed the
    // production constants back into the policy, so a wrong constant could
    // pass there. This uses only raw literals, never readable_type constants.
    let mut sample: Vec<u32> = (0..=20).collect();
    sample.extend([0x7000_0000, 0x8000_0000, u32::MAX]);
    let admitted: Vec<u32> = sample
        .into_iter()
        .filter(|raw| root::readable_type::is_admitted(*raw))
        .collect();
    assert_eq!(admitted, [2u32, 4, 6, 9, 10]);
}
