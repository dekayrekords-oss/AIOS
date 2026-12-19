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
