//! Test the kernel's actual root validation/publication and pre-exit span policy.
extern crate alloc;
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
    let bytes = valid_rsdt_root(0);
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

// The included function is extracted verbatim from the kernel at build time.
mod mm {
    use std::cell::Cell;
    thread_local! { static RANGE: Cell<(u64, u64)> = const { Cell::new((0, 0)) }; }
    pub fn cover(bytes: &[u8]) { RANGE.with(|r| r.set((bytes.as_ptr() as u64, bytes.len() as u64))); }
    pub fn identity_covers(addr: u64, len: u64) -> bool {
        RANGE.with(|r| {
            let (start, size) = r.get();
            addr >= start && addr.checked_add(len).is_some_and(|end| end <= start + size)
        })
    }
}
use tables::{parse_head, ACPI_HEADER_LEN, MAX_TABLE_BYTES};
include!(concat!(env!("OUT_DIR"), "/acpi_xsdt.rs"));

#[test]
fn xsdt_oversized_header_refuses_before_reading_or_reserving_body() {
    let mut table = vec![0u8; 1024 * 1024 + 1];
    table[..4].copy_from_slice(b"XSDT");
    table[4..8].copy_from_slice(&((1024u32 * 1024) + 1).to_le_bytes());
    mm::cover(&table);
    assert_eq!(parse_xsdt(table.as_ptr() as u64), None);
    table[4..8].copy_from_slice(&36u32.to_le_bytes());
    assert_eq!(parse_xsdt(table.as_ptr() as u64), Some(Vec::new()));
}


// Build real wire headers rather than treating AcpiHeader as a size marker.
fn root_table(signature: [u8; 4], entries: &[u64], tail: usize) -> Vec<u8> {
    let stride = match &signature { b"XSDT" => 8, b"RSDT" => 4, _ => panic!("root signature") };
    assert!(tail < stride);
    assert_eq!(core::mem::size_of::<AcpiHeader>(), 36);
    let length = 36 + entries.len() * stride + tail;
    let header = AcpiHeader {
        signature,
        length: u32::try_from(length).unwrap(),
        revision: 1,
        checksum: 0,
        oem_id: *b"TESTOS",
        oem_table_id: *b"ROOTTEST",
        oem_revision: 0x0102_0304,
        creator_id: 0x5445_5354,
        creator_revision: 0x0506_0708,
    };
    let mut bytes = vec![0xa5; length];
    bytes[0..4].copy_from_slice(&header.signature);
    bytes[4..8].copy_from_slice(&header.length.to_le_bytes());
    bytes[8] = header.revision;
    bytes[9] = header.checksum;
    bytes[10..16].copy_from_slice(&header.oem_id);
    bytes[16..24].copy_from_slice(&header.oem_table_id);
    bytes[24..28].copy_from_slice(&header.oem_revision.to_le_bytes());
    bytes[28..32].copy_from_slice(&header.creator_id.to_le_bytes());
    bytes[32..36].copy_from_slice(&header.creator_revision.to_le_bytes());
    for (index, entry) in entries.iter().enumerate() {
        let start = 36 + index * stride;
        if stride == 4 {
            bytes[start..start + 4].copy_from_slice(&u32::try_from(*entry).unwrap().to_le_bytes());
        } else {
            bytes[start..start + 8].copy_from_slice(&entry.to_le_bytes());
        }
    }
    bytes[9] = 0u8.wrapping_sub(bytes.iter().fold(0u8, |sum, byte| sum.wrapping_add(*byte)));
    bytes
}

#[test]
fn root_walker_decodes_nonempty_xsdt_and_rsdt_at_every_alignment() {
    for (signature, expected, stride) in [
        (*b"XSDT", vec![0, 0x1122_3344_5566_7788, u64::MAX], 8),
        (*b"RSDT", vec![0, 0x89ab_cdef, u32::MAX as u64], 4),
    ] {
        for tail in 0..stride {
            let table = root_table(signature, &expected, tail);
            assert_eq!(table.iter().fold(0u8, |sum, byte| sum.wrapping_add(*byte)), 0);
            for offset in 0..8 {
                let mut owned = vec![0u8; table.len() + 7];
                owned[offset..offset + table.len()].copy_from_slice(&table);
                let bytes = &owned[offset..offset + table.len()];
                mm::cover(bytes);
                assert_eq!(parse_xsdt(bytes.as_ptr() as u64), Some(expected.clone()),
                    "signature {signature:?}, offset {offset}, tail {tail}");
            }
        }
    }
}

#[test]
fn root_walker_reservation_refusal_returns_no_entries_and_retry_never_grows() {
    use std::cell::Cell;
    for (signature, expected) in [
        (*b"XSDT", vec![0x1122_3344_5566_7788, 0, u64::MAX]),
        (*b"RSDT", vec![0x89ab_cdef, 0, u32::MAX as u64]),
    ] {
        let table = root_table(signature, &expected, 0);
        mm::cover(&table);
        for under_reserve in [false, true] {
            let calls = Cell::new(0);
            assert_eq!(walk_root_with_reserve(table.as_ptr() as u64, |entries, count| {
                calls.set(calls.get() + 1);
                assert!(entries.is_empty());
                assert_eq!(entries.capacity(), 0);
                assert_eq!(count, expected.len());
                if under_reserve { Ok(()) } else { Err(()) }
            }), None);
            assert_eq!(calls.get(), 1);
        }
        let capacity = Cell::new(0);
        let pointer = Cell::new(0);
        let calls = Cell::new(0);
        let entries = walk_root_with_reserve(table.as_ptr() as u64, |entries, count| {
            calls.set(calls.get() + 1);
            assert_eq!(count, expected.len());
            entries.try_reserve_exact(count).map_err(|_| ())?;
            capacity.set(entries.capacity());
            pointer.set(entries.as_ptr() as usize);
            Ok(())
        }).unwrap();
        assert_eq!(calls.get(), 1);
        assert_eq!(entries, expected);
        assert_eq!(entries.capacity(), capacity.get());
        assert_eq!(entries.as_ptr() as usize, pointer.get());
        assert_eq!(parse_xsdt(table.as_ptr() as u64), Some(expected));

        // Full-span admission must precede even the reservation callback.
        for covered in [35, 36] {
            mm::cover(&table[..covered]);
            assert_eq!(walk_root_with_reserve(table.as_ptr() as u64,
                |_, _| panic!("uncovered root must not request storage")), None);
        }
    }
}

#[path = "../../kernel/src/acpi/tables.rs"]
mod tables;

fn sdt_table(signature: [u8; 4], body: &[u8]) -> Vec<u8> {
    let total_len = tables::ACPI_HEADER_LEN + body.len();
    let mut bytes = vec![0u8; total_len];
    bytes[0..4].copy_from_slice(&signature);
    bytes[4..8].copy_from_slice(&u32::try_from(total_len).unwrap().to_le_bytes());
    bytes[8] = 1;
    bytes[10..16].copy_from_slice(b"TESTOS");
    bytes[16..24].copy_from_slice(b"TBLTESTS");
    bytes[tables::ACPI_HEADER_LEN..].copy_from_slice(body);
    bytes[9] = 0u8.wrapping_sub(bytes.iter().fold(0u8, |acc, b| acc.wrapping_add(*b)));
    bytes
}

#[test]
fn firmware_copy_bounds_and_reservation_refusal_never_regrows() {
    use std::cell::Cell;

    assert_eq!(
        tables::copy_bytes_with_reserve(&[], |_, _| panic!("empty copy must not reserve")),
        None
    );
    let oversized = vec![0x5au8; tables::MAX_TABLE_BYTES + 1];
    assert_eq!(
        tables::copy_bytes_with_reserve(&oversized, |_, _| panic!("oversized copy must not reserve")),
        None
    );
    assert_eq!(tables::try_copy_bytes(&oversized), None);

    let payload = [0x11u8, 0x22, 0x33, 0x44, 0x55, 0x66];
    for under_reserve in [false, true] {
        let calls = Cell::new(0);
        assert_eq!(
            tables::copy_bytes_with_reserve(&payload, |_, len| {
                calls.set(calls.get() + 1);
                assert_eq!(len, payload.len());
                if under_reserve { Ok(()) } else { Err(()) }
            }),
            None
        );
        assert_eq!(calls.get(), 1);
    }

    let cap = Cell::new(0);
    let ptr = Cell::new(0);
    let copied = tables::copy_bytes_with_reserve(&payload, |out, len| {
        out.try_reserve_exact(len).map_err(|_| ())?;
        cap.set(out.capacity());
        ptr.set(out.as_ptr() as usize);
        Ok(())
    })
    .unwrap();
    assert_eq!(copied.as_slice(), &payload);
    assert_eq!(copied.capacity(), cap.get());
    assert_eq!(copied.as_ptr() as usize, ptr.get());
    assert_eq!(tables::try_copy_bytes(&payload), Some(payload.to_vec()));
}

#[test]
fn check_sdt_and_check_xsdt_enforce_bounds_checksum_and_fallible_reserve() {
    use std::cell::Cell;
    use tables::TableCheckError;

    assert_eq!(
        tables::check_sdt(&[0u8; 35], b"APIC", "MADT"),
        Err(TableCheckError::HeaderTooShort { name: "MADT" })
    );
    let bad_sig = sdt_table(*b"NOPE", &[1, 2, 3, 4]);
    assert_eq!(
        tables::parse_head(&bad_sig),
        Some(tables::SdtHead { signature: *b"NOPE", length: 40 })
    );
    assert_eq!(
        tables::check_sdt(&bad_sig, b"APIC", "MADT"),
        Err(TableCheckError::BadSignature { name: "MADT", found: *b"NOPE" })
    );

    let mut short_decl = sdt_table(*b"APIC", &[0u8; 8]);
    short_decl[4..8].copy_from_slice(&35u32.to_le_bytes());
    assert_eq!(
        tables::check_sdt(&short_decl, b"APIC", "MADT"),
        Err(TableCheckError::InvalidLength { name: "MADT", declared: 35, available: 44 })
    );
    let mut over_avail = sdt_table(*b"APIC", &[0u8; 8]);
    over_avail[4..8].copy_from_slice(&64u32.to_le_bytes());
    assert_eq!(
        tables::check_sdt(&over_avail, b"APIC", "MADT"),
        Err(TableCheckError::InvalidLength { name: "MADT", declared: 64, available: 44 })
    );

    let big_body = vec![0u8; tables::MAX_TABLE_BYTES - tables::ACPI_HEADER_LEN + 1];
    let oversized_valid = sdt_table(*b"APIC", &big_body);
    assert_eq!(oversized_valid.len(), tables::MAX_TABLE_BYTES + 1);
    assert_eq!(
        tables::check_sdt(&oversized_valid, b"APIC", "MADT"),
        Err(TableCheckError::TableTooLarge { name: "MADT", declared: tables::MAX_TABLE_BYTES + 1 })
    );

    let mut bad_sum = sdt_table(*b"APIC", &[0u8; 8]);
    bad_sum[40] ^= 0x01;
    assert_eq!(
        tables::check_sdt(&bad_sum, b"APIC", "MADT"),
        Err(TableCheckError::BadChecksum { name: "MADT", length: 44 })
    );

    assert_eq!(
        tables::check_xsdt(&[0u8; 20]),
        Err(TableCheckError::HeaderTooShort { name: "root table" })
    );
    assert_eq!(
        tables::check_xsdt(&bad_sig),
        Err(TableCheckError::BadSignature { name: "root table", found: *b"NOPE" })
    );

    for (sig, name, all_zero, mixed, expected) in [
        (*b"XSDT", "XSDT", vec![0u64, 0], vec![0u64, 0x1000_0000_2000, 0, 0x3000], vec![0x1000_0000_2000, 0x3000]),
        (*b"RSDT", "RSDT", vec![0u64], vec![0u64, 0x8000, 0, 0x9000], vec![0x8000, 0x9000]),
    ] {
        let empty_root = root_table(sig, &all_zero, 0);
        assert_eq!(
            tables::check_xsdt_with_reserve(&empty_root, |_, _| panic!("zero usable entries must not reserve")),
            Err(TableCheckError::NoUsableEntries { name })
        );

        let root = root_table(sig, &mixed, 0);
        for under_reserve in [false, true] {
            let calls = Cell::new(0);
            assert_eq!(
                tables::check_xsdt_with_reserve(&root, |_, count| {
                    calls.set(calls.get() + 1);
                    assert_eq!(count, expected.len());
                    if under_reserve { Ok(()) } else { Err(()) }
                }),
                Err(TableCheckError::AllocationRefused { name })
            );
            assert_eq!(calls.get(), 1);
        }

        let cap = Cell::new(0);
        let ptr = Cell::new(0);
        let got = tables::check_xsdt_with_reserve(&root, |out, count| {
            out.try_reserve_exact(count).map_err(|_| ())?;
            cap.set(out.capacity());
            ptr.set(out.as_ptr() as usize);
            Ok(())
        })
        .unwrap();
        assert_eq!(got, expected);
        assert_eq!(got.capacity(), cap.get());
        assert_eq!(got.as_ptr() as usize, ptr.get());
        assert_eq!(tables::check_xsdt(&root), Ok(expected));
    }
}

#[test]
fn check_tables_walk_validates_xsdt_rsdt_madt_and_refuses_oversized_or_unmapped() {
    use tables::{AcpiProof, TableCheckError};

    let facp = sdt_table(*b"FACP", &[0u8; 16]);
    let madt = sdt_table(*b"APIC", &[0u8; 16]);
    let xsdt_addr = 0x2000_0000u64;
    let unmapped_addr = 0x2000_1000u64;
    let facp_addr = 0x2000_2000u64;
    let madt_addr = 0x2000_3000u64;

    let xsdt = root_table(*b"XSDT", &[unmapped_addr, facp_addr, madt_addr], 0);
    let proof = tables::check_tables_with_reader(0x1000, xsdt_addr, |addr, len| {
        if addr == xsdt_addr && len <= xsdt.len() {
            Some(&xsdt[..len])
        } else if addr == facp_addr && len <= facp.len() {
            Some(&facp[..len])
        } else if addr == madt_addr && len <= madt.len() {
            Some(&madt[..len])
        } else {
            None
        }
    })
    .unwrap();
    assert_eq!(
        proof,
        AcpiProof {
            rsdp: 0x1000,
            xsdt: xsdt_addr,
            xsdt_len: xsdt.len(),
            entries: 3,
            madt: madt_addr,
            madt_len: madt.len(),
        }
    );

    // Revision-0 RSDT walk also succeeds.
    let rsdt = root_table(*b"RSDT", &[madt_addr], 0);
    let rsdt_proof = tables::check_tables_with_reader(0x1000, xsdt_addr, |addr, len| {
        if addr == xsdt_addr && len <= rsdt.len() {
            Some(&rsdt[..len])
        } else if addr == madt_addr && len <= madt.len() {
            Some(&madt[..len])
        } else {
            None
        }
    })
    .unwrap();
    assert_eq!(rsdt_proof.rsdp, 0x1000);
    assert_eq!(rsdt_proof.xsdt, xsdt_addr);
    assert_eq!(rsdt_proof.xsdt_len, rsdt.len());
    assert_eq!(rsdt_proof.entries, 1);
    assert_eq!(rsdt_proof.madt, madt_addr);
    assert_eq!(rsdt_proof.madt_len, madt.len());

    // Unmapped XSDT header, bad root signature, oversized XSDT (must not read body), short XSDT, unmapped body.
    assert_eq!(
        tables::check_tables_with_reader(0x1000, xsdt_addr, |_, _| None),
        Err(TableCheckError::TableUnmapped { name: "XSDT", addr: xsdt_addr, length: 36 })
    );
    let bad_root = sdt_table(*b"BAD!", &[0u8; 8]);
    assert_eq!(
        tables::check_tables_with_reader(0x1000, xsdt_addr, |addr, len| {
            assert_eq!(len, 36);
            (addr == xsdt_addr).then(|| &bad_root[..len])
        }),
        Err(TableCheckError::BadSignature { name: "root table", found: *b"BAD!" })
    );
    let mut big_xsdt_hdr = [0u8; 36];
    big_xsdt_hdr[0..4].copy_from_slice(b"XSDT");
    big_xsdt_hdr[4..8].copy_from_slice(&((tables::MAX_TABLE_BYTES as u32) + 1).to_le_bytes());
    assert_eq!(
        tables::check_tables_with_reader(0x1000, xsdt_addr, |addr, len| {
            assert_eq!(len, 36, "oversized XSDT must refuse before body read");
            (addr == xsdt_addr).then(|| &big_xsdt_hdr[..])
        }),
        Err(TableCheckError::TableTooLarge { name: "XSDT", declared: tables::MAX_TABLE_BYTES + 1 })
    );
    let mut short_xsdt_hdr = [0u8; 36];
    short_xsdt_hdr[0..4].copy_from_slice(b"XSDT");
    short_xsdt_hdr[4..8].copy_from_slice(&20u32.to_le_bytes());
    assert_eq!(
        tables::check_tables_with_reader(0x1000, xsdt_addr, |addr, len| {
            assert_eq!(len, 36);
            (addr == xsdt_addr).then(|| &short_xsdt_hdr[..])
        }),
        Err(TableCheckError::InvalidLength { name: "XSDT", declared: 20, available: 36 })
    );
    assert_eq!(
        tables::check_tables_with_reader(0x1000, xsdt_addr, |addr, len| {
            (addr == xsdt_addr && len == 36).then(|| &xsdt[..36])
        }),
        Err(TableCheckError::TableUnmapped { name: "XSDT", addr: xsdt_addr, length: xsdt.len() })
    );

    // XSDT reservation refusal propagates cleanly without panic.
    assert_eq!(
        tables::check_tables_with_reader_and_reserve(
            0x1000,
            xsdt_addr,
            |addr, len| (addr == xsdt_addr && len <= xsdt.len()).then(|| &xsdt[..len]),
            |_, _| Err(()),
        ),
        Err(TableCheckError::AllocationRefused { name: "XSDT" })
    );

    // Missing MADT counts entries and skipped unmapped entries accurately.
    let no_madt_xsdt = root_table(*b"XSDT", &[unmapped_addr, facp_addr], 0);
    assert_eq!(
        tables::check_tables_with_reader(0x1000, xsdt_addr, |addr, len| {
            if addr == xsdt_addr && len <= no_madt_xsdt.len() {
                Some(&no_madt_xsdt[..len])
            } else if addr == facp_addr && len <= facp.len() {
                Some(&facp[..len])
            } else {
                None
            }
        }),
        Err(TableCheckError::MissingMadt { entries: 2, skipped: 1 })
    );

    // Oversized MADT refuses before reading MADT body; short, unmapped, and bad-checksum MADT refuse.
    let mut big_madt_hdr = [0u8; 36];
    big_madt_hdr[0..4].copy_from_slice(b"APIC");
    big_madt_hdr[4..8].copy_from_slice(&((tables::MAX_TABLE_BYTES as u32) + 1).to_le_bytes());
    assert_eq!(
        tables::check_tables_with_reader(0x1000, xsdt_addr, |addr, len| {
            if addr == xsdt_addr && len <= rsdt.len() {
                Some(&rsdt[..len])
            } else if addr == madt_addr {
                assert_eq!(len, 36, "oversized MADT must refuse before body read");
                Some(&big_madt_hdr[..])
            } else {
                None
            }
        }),
        Err(TableCheckError::TableTooLarge { name: "MADT", declared: tables::MAX_TABLE_BYTES + 1 })
    );

    let mut short_madt_hdr = [0u8; 36];
    short_madt_hdr[0..4].copy_from_slice(b"APIC");
    short_madt_hdr[4..8].copy_from_slice(&35u32.to_le_bytes());
    assert_eq!(
        tables::check_tables_with_reader(0x1000, xsdt_addr, |addr, len| {
            if addr == xsdt_addr && len <= rsdt.len() {
                Some(&rsdt[..len])
            } else if addr == madt_addr && len == 36 {
                Some(&short_madt_hdr[..])
            } else {
                None
            }
        }),
        Err(TableCheckError::InvalidLength { name: "MADT", declared: 35, available: 36 })
    );

    assert_eq!(
        tables::check_tables_with_reader(0x1000, xsdt_addr, |addr, len| {
            if addr == xsdt_addr && len <= rsdt.len() {
                Some(&rsdt[..len])
            } else if addr == madt_addr && len == 36 {
                Some(&madt[..36])
            } else {
                None
            }
        }),
        Err(TableCheckError::TableUnmapped { name: "MADT", addr: madt_addr, length: madt.len() })
    );

    let mut bad_madt = madt.clone();
    bad_madt[40] ^= 0xff;
    assert_eq!(
        tables::check_tables_with_reader(0x1000, xsdt_addr, |addr, len| {
            if addr == xsdt_addr && len <= rsdt.len() {
                Some(&rsdt[..len])
            } else if addr == madt_addr && len <= bad_madt.len() {
                Some(&bad_madt[..len])
            } else {
                None
            }
        }),
        Err(TableCheckError::BadChecksum { name: "MADT", length: bad_madt.len() })
    );
}

#[test]
fn table_check_error_display_formats_every_variant_without_heap() {
    use core::fmt::Write as _;
    use tables::TableCheckError;

    struct StackFmt {
        buf: [u8; 160],
        len: usize,
    }
    impl core::fmt::Write for StackFmt {
        fn write_str(&mut self, s: &str) -> core::fmt::Result {
            let bytes = s.as_bytes();
            if self.len + bytes.len() > self.buf.len() {
                return Err(core::fmt::Error);
            }
            self.buf[self.len..self.len + bytes.len()].copy_from_slice(bytes);
            self.len += bytes.len();
            Ok(())
        }
    }

    let cases = [
        (TableCheckError::RootSnapshotUnavailable, "snapshot is unavailable"),
        (TableCheckError::HeaderTooShort { name: "MADT" }, "MADT: shorter than its header"),
        (TableCheckError::BadSignature { name: "MADT", found: *b"NOPE" }, "\"NOPE\""),
        (TableCheckError::BadSignature { name: "MADT", found: [0xff, 0xfe, 0xfd, 0xfc] }, "\"not-ascii\""),
        (TableCheckError::TableTooLarge { name: "XSDT", declared: 2_000_000 }, "exceeds limit"),
        (TableCheckError::InvalidLength { name: "XSDT", declared: 12, available: 36 }, "copy holds 36"),
        (TableCheckError::BadChecksum { name: "MADT", length: 52 }, "checksum over 52 bytes"),
        (TableCheckError::NoUsableEntries { name: "XSDT" }, "XSDT: no usable entries"),
        (TableCheckError::AllocationRefused { name: "XSDT" }, "XSDT: allocation refused"),
        (TableCheckError::TableUnmapped { name: "MADT", addr: 0x1234, length: 52 }, "0x1234"),
        (TableCheckError::MissingMadt { entries: 4, skipped: 2 }, "4 XSDT entries, 2 unreadable"),
    ];
    for (err, needle) in cases {
        let mut out = StackFmt { buf: [0u8; 160], len: 0 };
        write!(&mut out, "{err}").unwrap();
        let text = core::str::from_utf8(&out.buf[..out.len]).unwrap();
        assert!(text.contains(needle), "expected {needle:?} in {text:?}");
    }
}

#[test]
fn parse_mcfg_enforces_bounds_checksum_and_segment_zero_bus_range() {
    let mut body = vec![0u8; 8]; // 8-byte reserved
    let push_entry = |buf: &mut Vec<u8>, base: u64, seg: u16, start: u8, end: u8| {
        buf.extend_from_slice(&base.to_le_bytes());
        buf.extend_from_slice(&seg.to_le_bytes());
        buf.push(start);
        buf.push(end);
        buf.extend_from_slice(&[0u8; 4]);
    };
    push_entry(&mut body, 0, 0, 0, 0xff);                // null base skipped
    push_entry(&mut body, 0xd000_0000, 1, 0, 0xff);      // non-zero segment skipped
    push_entry(&mut body, 0xd800_0000, 0, 8, 4);         // inverted bus range skipped
    push_entry(&mut body, 0xe000_0000, 0, 0, 0x3f);      // valid segment-0 ECAM
    let mcfg = sdt_table(*b"MCFG", &body);

    let region = tables::parse_mcfg_bytes(&mcfg).unwrap();
    assert_eq!(region.base, 0xe000_0000);
    assert_eq!(region.start_bus, 0);
    assert_eq!(region.end_bus, 0x3f);

    let mut bad_sum = mcfg.clone();
    bad_sum[44] ^= 0x01;
    assert_eq!(tables::parse_mcfg_bytes(&bad_sum), None);

    let bad_sig = sdt_table(*b"MCFX", &body);
    assert_eq!(tables::parse_mcfg_bytes(&bad_sig), None);

    let too_short = sdt_table(*b"MCFG", &[0u8; 4]);
    assert_eq!(tables::parse_mcfg_bytes(&too_short), None);

    let no_seg0 = {
        let mut b = vec![0u8; 8];
        push_entry(&mut b, 0xe000_0000, 2, 0, 0xff);
        sdt_table(*b"MCFG", &b)
    };
    assert_eq!(tables::parse_mcfg_bytes(&no_seg0), None);

    let mut oversized_hdr = mcfg.clone();
    oversized_hdr[4..8].copy_from_slice(&((tables::MAX_TABLE_BYTES as u32) + 1).to_le_bytes());
    assert_eq!(tables::parse_mcfg_bytes(&oversized_hdr), None);

    let oversized_body = vec![0u8; tables::MAX_TABLE_BYTES - tables::ACPI_HEADER_LEN + 1];
    let oversized_balanced = sdt_table(*b"MCFG", &oversized_body);
    assert_eq!(tables::parse_mcfg_bytes(&oversized_balanced), None);
}

#[test]
fn parse_dmar_enforces_bounds_checksum_record_integrity_and_reservations() {
    use tables::{DmarDeviceScope, DmarDrhd, DmarReservation};

    let build_dmar = |records: &[u8]| {
        let mut body = vec![0u8; 12]; // HAW, flags, 10B reserved
        body[0] = 38;
        body.extend_from_slice(records);
        sdt_table(*b"DMAR", &body)
    };

    let mut records = Vec::new();
    // Non-DRHD RMRR (type=1, length=24) skipped cleanly.
    records.extend_from_slice(&1u16.to_le_bytes());
    records.extend_from_slice(&24u16.to_le_bytes());
    records.extend_from_slice(&[0u8; 20]);
    // DRHD #1: include_all=true, segment=0, base=0xfed9_0000, 1 PCI scope (type 1) + 1 IOAPIC scope (type 3).
    let drhd1_len = 16u16 + 8 + 8;
    records.extend_from_slice(&0u16.to_le_bytes());
    records.extend_from_slice(&drhd1_len.to_le_bytes());
    records.push(0x01); // flags: INCLUDE_PCI_ALL
    records.push(0x00); // size
    records.extend_from_slice(&0u16.to_le_bytes()); // segment
    records.extend_from_slice(&0xfed9_0000u64.to_le_bytes());
    records.extend_from_slice(&[1, 8, 0, 0, 0, 2, 3, 4]); // PCI endpoint scope
    records.extend_from_slice(&[3, 8, 0, 0, 1, 0, 31, 0]); // IOAPIC scope (ignored)
    // DRHD #2: include_all=false, segment=1, base=0xfed9_1000, 0 scopes.
    records.extend_from_slice(&0u16.to_le_bytes());
    records.extend_from_slice(&16u16.to_le_bytes());
    records.push(0x00);
    records.push(0x00);
    records.extend_from_slice(&1u16.to_le_bytes());
    records.extend_from_slice(&0xfed9_1000u64.to_le_bytes());

    let dmar = build_dmar(&records);
    let parsed = tables::parse_dmar_bytes(&dmar).unwrap();
    assert_eq!(
        (parsed[0].register_base, parsed[0].segment_number, parsed[0].include_all),
        (0xfed9_0000, 0, true)
    );
    let scope0 = &parsed[0].device_scopes[0];
    assert_eq!(
        (scope0.scope_type, scope0.start_bus, scope0.device, scope0.function),
        (1, 2, 3, 4)
    );
    assert_eq!(
        parsed,
        vec![
            DmarDrhd {
                register_base: 0xfed9_0000,
                segment_number: 0,
                include_all: true,
                device_scopes: vec![DmarDeviceScope {
                    scope_type: 1,
                    start_bus: 2,
                    device: 3,
                    function: 4,
                }],
            },
            DmarDrhd {
                register_base: 0xfed9_1000,
                segment_number: 1,
                include_all: false,
                device_scopes: Vec::new(),
            },
        ]
    );

    // Reservation refusals at both DeviceScope and Drhd return None cleanly.
    for target in [DmarReservation::DeviceScope, DmarReservation::Drhd] {
        let mut seen = Vec::new();
        let res = tables::parse_dmar_bytes_with_reserve(&dmar, |kind| {
            seen.push(kind);
            if kind == target { Err(()) } else { Ok(()) }
        });
        assert_eq!(res, None);
        assert_eq!(seen.last(), Some(&target));
    }

    // Bad checksum, oversized, short fixed header, trailing bytes, short record, short DRHD, corrupt scope.
    let mut bad_sum = dmar.clone();
    bad_sum[48] ^= 0x80;
    assert_eq!(tables::parse_dmar_bytes(&bad_sum), None);

    let mut oversized_hdr = dmar.clone();
    oversized_hdr[4..8].copy_from_slice(&((tables::MAX_TABLE_BYTES as u32) + 1).to_le_bytes());
    assert_eq!(tables::parse_dmar_bytes(&oversized_hdr), None);

    assert_eq!(tables::parse_dmar_bytes(&sdt_table(*b"DMAR", &[0u8; 11])), None);

    let mut trailing = records.clone();
    trailing.extend_from_slice(&[0u8; 2]);
    assert_eq!(tables::parse_dmar_bytes(&build_dmar(&trailing)), None);

    let mut zero_len_rec = records.clone();
    zero_len_rec.extend_from_slice(&[1, 0, 0, 0]);
    assert_eq!(tables::parse_dmar_bytes(&build_dmar(&zero_len_rec)), None);

    let short_drhd = [0, 0, 12, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    assert_eq!(tables::parse_dmar_bytes(&build_dmar(&short_drhd)), None);

    let mut bad_scope = Vec::new();
    bad_scope.extend_from_slice(&0u16.to_le_bytes());
    bad_scope.extend_from_slice(&24u16.to_le_bytes()); // 16B header + 8B scope area
    bad_scope.extend_from_slice(&[0u8; 4]);
    bad_scope.extend_from_slice(&0xfed9_0000u64.to_le_bytes());
    bad_scope.extend_from_slice(&[1, 12, 0, 0, 0, 0, 0, 0]); // scope_length=12 overruns entry_end
    assert_eq!(tables::parse_dmar_bytes(&build_dmar(&bad_scope)), None);
}

#[test]
fn parse_ivrs_uses_spec_header_dedups_units_and_rejects_malformed_or_overflow() {
    use std::cell::Cell;
    use tables::IvrsIvhd;

    let build_ivrs = |blocks: &[u8]| {
        let mut body = vec![0u8; 12]; // 4B IVinfo + 8B Reserved (total 48B IVRS header)
        body[0..4].copy_from_slice(&0x0020_0000u32.to_le_bytes());
        body.extend_from_slice(blocks);
        sdt_table(*b"IVRS", &body)
    };
    let push_ivhd = |buf: &mut Vec<u8>, ty: u8, len: u16, dev: u16, base: u64, seg: u16| {
        let start = buf.len();
        buf.resize(start + len as usize, 0);
        buf[start] = ty;
        buf[start + 2..start + 4].copy_from_slice(&len.to_le_bytes());
        buf[start + 4..start + 6].copy_from_slice(&dev.to_le_bytes());
        buf[start + 8..start + 16].copy_from_slice(&base.to_le_bytes());
        buf[start + 16..start + 18].copy_from_slice(&seg.to_le_bytes());
    };

    let mut blocks = Vec::new();
    // Non-IVHD IVMD (type 0x20, length 32) skipped cleanly.
    let ivmd_start = blocks.len();
    blocks.resize(ivmd_start + 32, 0);
    blocks[ivmd_start] = 0x20;
    blocks[ivmd_start + 2..ivmd_start + 4].copy_from_slice(&32u16.to_le_bytes());
    // Type 0x10 IVHD (24B) + duplicate Type 0x11 IVHD (40B) for same (seg=0, base=0xfed8_0000).
    push_ivhd(&mut blocks, 0x10, 24, 0x0002, 0xfed8_0000, 0);
    push_ivhd(&mut blocks, 0x11, 40, 0x0002, 0xfed8_0000, 0);
    // Null-base IVHD skipped.
    push_ivhd(&mut blocks, 0x10, 24, 0x0003, 0, 0);
    // Distinct second Type 0x40 IVHD (40B) on segment 1.
    push_ivhd(&mut blocks, 0x40, 40, 0x0010, 0xfed8_4000, 1);

    let ivrs = build_ivrs(&blocks);
    let parsed = tables::parse_ivrs_bytes(&ivrs).unwrap();
    assert_eq!(
        (parsed[0].register_base, parsed[0].segment_number, parsed[0].device_id),
        (0xfed8_0000, 0, 0x0002)
    );
    assert_eq!(
        parsed,
        vec![
            IvrsIvhd { register_base: 0xfed8_0000, segment_number: 0, device_id: 0x0002 },
            IvrsIvhd { register_base: 0xfed8_4000, segment_number: 1, device_id: 0x0010 },
        ]
    );

    // Reservation refusal returns None cleanly.
    let calls = Cell::new(0);
    assert_eq!(
        tables::parse_ivrs_bytes_with_reserve(&ivrs, || {
            calls.set(calls.get() + 1);
            Err(())
        }),
        None
    );
    assert_eq!(calls.get(), 1);

    // Decoy IVHD pattern embedded inside an IVMD payload must NOT be matched by any byte scan.
    let mut decoy = vec![0u8; 64];
    decoy[0] = 0x20; // IVMD
    decoy[2..4].copy_from_slice(&64u16.to_le_bytes());
    decoy[8] = 0x10;
    decoy[10..12].copy_from_slice(&24u16.to_le_bytes());
    decoy[16..24].copy_from_slice(&0xfed8_0000u64.to_le_bytes());
    assert_eq!(tables::parse_ivrs_bytes(&build_ivrs(&decoy)), None);

    // Bad checksum, oversized, short fixed header, truncated block, short 0x10/0x11 IVHD.
    let mut bad_sum = ivrs.clone();
    bad_sum[48] ^= 0x01;
    assert_eq!(tables::parse_ivrs_bytes(&bad_sum), None);

    let mut oversized_hdr = ivrs.clone();
    oversized_hdr[4..8].copy_from_slice(&((tables::MAX_TABLE_BYTES as u32) + 1).to_le_bytes());
    assert_eq!(tables::parse_ivrs_bytes(&oversized_hdr), None);

    assert_eq!(tables::parse_ivrs_bytes(&sdt_table(*b"IVRS", &[0u8; 11])), None);

    let mut short_0x10 = Vec::new();
    push_ivhd(&mut short_0x10, 0x10, 20, 0x0002, 0xfed8_0000, 0);
    assert_eq!(tables::parse_ivrs_bytes(&build_ivrs(&short_0x10)), None);

    let mut short_0x11 = Vec::new();
    push_ivhd(&mut short_0x11, 0x11, 24, 0x0002, 0xfed8_0000, 0);
    assert_eq!(tables::parse_ivrs_bytes(&build_ivrs(&short_0x11)), None);

    let mut truncated = blocks.clone();
    truncated.extend_from_slice(&[0x20, 0, 16, 0, 0, 0]); // declares 16B, only 6B left
    assert_eq!(tables::parse_ivrs_bytes(&build_ivrs(&truncated)), None);

    // Exceeding MAX_IVHD_UNITS distinct units is refused cleanly.
    let mut too_many = Vec::new();
    for i in 0..=(tables::MAX_IVHD_UNITS as u64) {
        push_ivhd(&mut too_many, 0x10, 24, i as u16, 0xfed8_0000 + i * 0x1000, 0);
    }
    assert_eq!(tables::parse_ivrs_bytes(&build_ivrs(&too_many)), None);
}

#[test]
fn parse_mcfg_rejects_unaligned_wrapping_noncanonical_and_ram_overlapping_windows() {
    let build_mcfg = |entries: &[(u64, u16, u8, u8)]| {
        let mut body = vec![0u8; 8]; // 8-byte reserved
        for &(base, seg, start, end) in entries {
            body.extend_from_slice(&base.to_le_bytes());
            body.extend_from_slice(&seg.to_le_bytes());
            body.push(start);
            body.push(end);
            body.extend_from_slice(&[0u8; 4]);
        }
        sdt_table(*b"MCFG", &body)
    };

    // Unaligned (< 1 MiB), u64-wrapping, and non-canonical (>= 1<<47) segment-0
    // entries must be skipped rather than admitted.
    for &(bad_base, start, end) in &[
        (0xe000_0001u64, 0u8, 0u8),
        (0xe000_1000u64, 0u8, 0u8),
        (0xffff_ffff_fff0_0000u64, 0u8, 0u8),
        (0xffff_ffff_f000_0000u64, 0u8, 0xffu8),
        (1u64 << 47, 0u8, 0u8),
        ((1u64 << 47) - (1u64 << 20), 0u8, 1u8),
    ] {
        assert_eq!(
            tables::parse_mcfg_bytes(&build_mcfg(&[(bad_base, 0, start, end)])),
            None,
            "bad MCFG base {bad_base:#x} buses {start}..={end} must be refused"
        );
    }

    // Valid upper-boundary lower-half canonical ECAM window is admitted after
    // skipping an invalid earlier segment-0 entry.
    let top_valid = (1u64 << 47) - (16u64 << 20);
    let mcfg = build_mcfg(&[
        (0xe000_1000, 0, 0, 15),
        (top_valid, 0, 0, 15),
    ]);
    assert_eq!(
        tables::parse_mcfg_bytes(&mcfg),
        Some(tables::McfgRegion {
            base: top_valid,
            start_bus: 0,
            end_bus: 15,
        })
    );

    // Per-bus ECAM window check must refuse RAM-straddling, wrapping,
    // non-canonical, and out-of-range buses, while accepting a bus above RAM.
    assert_eq!(
        tables::ecam_bus_window(0x0ff0_0000, 0, 1, 0, 0x0ff8_0000),
        None
    );
    assert_eq!(
        tables::ecam_bus_window(0x0ff0_0000, 0, 1, 1, 0x0ff8_0000),
        Some(0x1000_0000)
    );
    assert_eq!(
        tables::ecam_bus_window(0xffff_ffff_fff0_0000, 0, 0, 0, 0x1000_0000),
        None
    );
    assert_eq!(
        tables::ecam_bus_window(1u64 << 47, 0, 0, 0, 0x1000_0000),
        None
    );
    assert_eq!(
        tables::ecam_bus_window(0xe000_0000, 1, 4, 0, 0x1000_0000),
        None
    );
    assert_eq!(
        tables::ecam_bus_window(0xe000_0000, 1, 4, 5, 0x1000_0000),
        None
    );
}

#[test]
fn parse_dmar_and_ivrs_reject_null_misaligned_wrapping_and_noncanonical_bases() {
    let build_dmar = |base: u64| {
        let mut body = vec![0u8; 12];
        body[0] = 38;
        body.extend_from_slice(&0u16.to_le_bytes()); // DRHD
        body.extend_from_slice(&16u16.to_le_bytes()); // length
        body.push(0x01); // include_all
        body.push(0x00);
        body.extend_from_slice(&0u16.to_le_bytes()); // segment
        body.extend_from_slice(&base.to_le_bytes());
        sdt_table(*b"DMAR", &body)
    };
    for bad_base in [
        0u64,
        0xfed9_0001,
        0xffff_ffff_ffff_f000,
        0xffff_ffff_ffff_e000,
        1u64 << 47,
    ] {
        assert_eq!(
            tables::parse_dmar_bytes(&build_dmar(bad_base)),
            None,
            "bad DMAR register_base {bad_base:#x} must be refused"
        );
    }
    let dmar_top = (1u64 << 47) - 0x1000;
    let parsed_dmar = tables::parse_dmar_bytes(&build_dmar(dmar_top)).unwrap();
    assert_eq!(parsed_dmar.len(), 1);
    assert_eq!(parsed_dmar[0].register_base, dmar_top);

    let build_ivrs = |bases: &[u64]| {
        let mut body = vec![0u8; 12];
        body[0..4].copy_from_slice(&0x0020_0000u32.to_le_bytes());
        for (i, &base) in bases.iter().enumerate() {
            let start = body.len();
            body.resize(start + 24, 0);
            body[start] = 0x10;
            body[start + 2..start + 4].copy_from_slice(&24u16.to_le_bytes());
            body[start + 4..start + 6].copy_from_slice(&((i + 2) as u16).to_le_bytes());
            body[start + 8..start + 16].copy_from_slice(&base.to_le_bytes());
        }
        sdt_table(*b"IVRS", &body)
    };
    for bad_base in [
        0xfed8_0001u64,
        0xffff_ffff_ffff_e000,
        1u64 << 47,
        (1u64 << 47) - 0x2000,
    ] {
        assert_eq!(
            tables::parse_ivrs_bytes(&build_ivrs(&[bad_base])),
            None,
            "bad IVRS register_base {bad_base:#x} must be refused"
        );
    }
    // Null IVHD entry is still skipped cleanly when a valid sibling exists, and
    // the exact 3-page upper canonical boundary is admitted.
    let ivrs_top = (1u64 << 47) - 0x3000;
    let parsed_ivrs = tables::parse_ivrs_bytes(&build_ivrs(&[0, ivrs_top])).unwrap();
    assert_eq!(parsed_ivrs.len(), 1);
    assert_eq!(parsed_ivrs[0].register_base, ivrs_top);
}

#[test]
fn post_exit_acpi_parsers_verify_root_table_checksum_before_walking() {
    // Exercise the verbatim-extracted production `parse_checked_xsdt` directly
    // against mapped valid, corrupt-checksum, uncovered, oversized, short, and
    // wrong-signature root tables.
    assert_eq!(parse_checked_xsdt(0), None);
    for (sig, expected) in [
        (*b"XSDT", vec![0x2000_0000u64, 0x3000_0000]),
        (*b"RSDT", vec![0x8000u64, 0x9000]),
    ] {
        let valid = root_table(sig, &expected, 0);
        mm::cover(&valid);
        assert_eq!(parse_checked_xsdt(valid.as_ptr() as u64), Some(expected.clone()));

        // Corrupt either the header checksum byte (offset 9) or an entry byte
        // (offset 36): raw `parse_xsdt` still walks the table, while production
        // `parse_checked_xsdt` refuses it and returns no entries.
        for corrupt in [9usize, 36] {
            let mut bad = valid.clone();
            bad[corrupt] ^= 0x01;
            mm::cover(&bad);
            assert!(parse_xsdt(bad.as_ptr() as u64).is_some());
            assert_eq!(parse_checked_xsdt(bad.as_ptr() as u64), None);
        }

        // Uncovered header (35B) and uncovered body (36B) are refused before walk.
        for covered in [35usize, 36] {
            mm::cover(&valid[..covered]);
            assert_eq!(parse_checked_xsdt(valid.as_ptr() as u64), None);
        }

        // Declared length above MAX_TABLE_BYTES or below ACPI_HEADER_LEN is refused.
        let mut oversized = valid.clone();
        oversized[4..8].copy_from_slice(&((MAX_TABLE_BYTES as u32) + 1).to_le_bytes());
        mm::cover(&oversized);
        assert_eq!(parse_checked_xsdt(oversized.as_ptr() as u64), None);

        let mut short = valid.clone();
        short[4..8].copy_from_slice(&35u32.to_le_bytes());
        mm::cover(&short);
        assert_eq!(parse_checked_xsdt(short.as_ptr() as u64), None);
    }

    let wrong_sig = sdt_table(*b"NOPE", &[0u8; 8]);
    mm::cover(&wrong_sig);
    assert_eq!(parse_checked_xsdt(wrong_sig.as_ptr() as u64), None);

    // Supplementary wiring evidence: every post-exit table walker routes through
    // `parse_checked_xsdt` (not raw `parse_xsdt`), and PCI ECAM admission uses
    // `crate::acpi::ecam_bus_window` with masked dev/func offsets.
    let acpi_mod = include_str!("../../kernel/src/acpi/mod.rs");
    fn fn_slice<'a>(src: &'a str, sig: &str) -> &'a str {
        let start = src.find(sig).unwrap_or_else(|| panic!("missing {sig}"));
        let rest = &src[start..];
        let end = rest.find("\n}\n").map(|i| i + 3).unwrap_or(rest.len());
        &rest[..end]
    }
    for sig in [
        "fn parse_mcfg_region(",
        "pub fn parse_madt(",
        "pub fn parse_ivrs(",
        "pub fn parse_dmar(",
    ] {
        let body = fn_slice(acpi_mod, sig);
        assert!(
            body.contains("parse_checked_xsdt("),
            "{sig} must validate root table checksum via parse_checked_xsdt"
        );
        assert!(
            !body.contains("parse_xsdt("),
            "{sig} must not call unchecked parse_xsdt directly"
        );
    }

    let pci = include_str!("../../kernel/src/arch/x86_64/pci.rs");
    let ecam_region = fn_slice(pci, "fn ecam_region_for(");
    assert!(ecam_region.contains("crate::acpi::ecam_bus_window("));
    let ecam_addr = fn_slice(pci, "fn ecam_addr(");
    assert!(ecam_addr.contains("dev & 0x1F") && ecam_addr.contains("func & 0x07"));
}

#[test]
fn parse_fadt_i8042_enforces_checksum_revision_length_and_boot_arch_bit() {
    let build_fadt = |signature: [u8; 4], revision: u8, total_len: usize, boot_arch: u16| {
        let mut bytes = vec![0u8; total_len];
        bytes[0..4].copy_from_slice(&signature);
        bytes[4..8].copy_from_slice(&u32::try_from(total_len).unwrap().to_le_bytes());
        bytes[8] = revision;
        bytes[10..16].copy_from_slice(b"TESTOS");
        bytes[16..24].copy_from_slice(b"FADTTEST");
        if total_len >= 111 {
            bytes[109..111].copy_from_slice(&boot_arch.to_le_bytes());
        }
        bytes[9] = 0u8.wrapping_sub(bytes.iter().fold(0u8, |acc, b| acc.wrapping_add(*b)));
        bytes
    };

    // ACPI 2.0+ FADT (revision >= 3, length >= 111): bit 1 of IAPC_BOOT_ARCH
    // decides Present vs Absent; other bits (e.g. LEGACY_DEVICES / VGA_NOT_PRESENT)
    // must not alias bit 1.
    for rev in [3u8, 4, 6] {
        assert_eq!(
            tables::parse_fadt_i8042_bytes(&build_fadt(*b"FACP", rev, 244, 0x0000)),
            Some(tables::FadtI8042::Absent)
        );
        assert_eq!(
            tables::parse_fadt_i8042_bytes(&build_fadt(*b"FACP", rev, 244, 0x0005)),
            Some(tables::FadtI8042::Absent)
        );
        assert_eq!(
            tables::parse_fadt_i8042_bytes(&build_fadt(*b"FACP", rev, 244, 0x0002)),
            Some(tables::FadtI8042::Present)
        );
        assert_eq!(
            tables::parse_fadt_i8042_bytes(&build_fadt(*b"FACP", rev, 244, 0x0003)),
            Some(tables::FadtI8042::Present)
        );
    }

    // Exact 111-byte boundary includes IAPC_BOOT_ARCH (109..111); 110 bytes does not.
    assert_eq!(
        tables::parse_fadt_i8042_bytes(&build_fadt(*b"FACP", 3, 111, 0x0000)),
        Some(tables::FadtI8042::Absent)
    );
    assert_eq!(
        tables::parse_fadt_i8042_bytes(&build_fadt(*b"FACP", 3, 111, 0x0002)),
        Some(tables::FadtI8042::Present)
    );
    assert_eq!(
        tables::parse_fadt_i8042_bytes(&build_fadt(*b"FACP", 3, 110, 0x0000)),
        Some(tables::FadtI8042::Unknown)
    );

    // ACPI 1.0 (revision 1, e.g. QEMU -machine pc) and revision < 3 do not define
    // IAPC_BOOT_ARCH and must return Unknown rather than falsely disabling i8042.
    assert_eq!(
        tables::parse_fadt_i8042_bytes(&build_fadt(*b"FACP", 1, 116, 0x0000)),
        Some(tables::FadtI8042::Unknown)
    );
    assert_eq!(
        tables::parse_fadt_i8042_bytes(&build_fadt(*b"FACP", 2, 244, 0x0000)),
        Some(tables::FadtI8042::Unknown)
    );

    // Corrupt checksum (header checksum byte or boot_arch byte) and wrong signature
    // are refused before trusting IAPC_BOOT_ARCH.
    let valid_absent = build_fadt(*b"FACP", 3, 244, 0x0000);
    for flip in [9usize, 109] {
        let mut bad = valid_absent.clone();
        bad[flip] ^= 0x01;
        assert_eq!(tables::parse_fadt_i8042_bytes(&bad), None);
    }
    assert_eq!(
        tables::parse_fadt_i8042_bytes(&build_fadt(*b"APIC", 3, 244, 0x0000)),
        None
    );

    // Supplementary wiring check: kernel acpi::fadt_i8042 walks the saved XSDT via
    // parse_checked_xsdt (never raw parse_xsdt) and validates FACP via parse_fadt_i8042_bytes.
    let acpi_mod = include_str!("../../kernel/src/acpi/mod.rs");
    let start = acpi_mod
        .find("pub fn fadt_i8042(")
        .expect("fadt_i8042 exists");
    let rest = &acpi_mod[start..];
    let body = &rest[..rest.find("\n}\n").map(|i| i + 3).unwrap_or(rest.len())];
    assert!(body.contains("find_xsdt()"));
    assert!(body.contains("parse_checked_xsdt("));
    assert!(!body.contains("parse_xsdt("));
    assert!(body.contains("mapped_named_table(\"FADT\","));
    assert!(body.contains("tables::parse_fadt_i8042_bytes("));
}
