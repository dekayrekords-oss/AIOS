//! The same byte validation, polling and calibration used during BSP boot.
#[path = "../../kernel/src/arch/x86_64/boot_policy.rs"]
mod boot_policy;

use boot_policy::{
    calibration_frequencies, interrupt_override, ioapic_covers_fixed_gsis, lapic_address_override,
    madt_bytes, madt_lapic_base, wait_for_pit, Refusal,
};

fn checksum(bytes: &mut [u8]) {
    bytes[9] = 0;
    bytes[9] = 0u8.wrapping_sub(bytes.iter().fold(0u8, |sum, &b| sum.wrapping_add(b)));
}

fn madt(records: &[u8]) -> Vec<u8> {
    let mut bytes = vec![0u8; 44];
    bytes[..4].copy_from_slice(b"APIC");
    bytes[8] = 1;
    bytes[36..40].copy_from_slice(&0xfee0_0000u32.to_le_bytes());
    bytes.extend_from_slice(records);
    let len = bytes.len() as u32;
    bytes[4..8].copy_from_slice(&len.to_le_bytes());
    checksum(&mut bytes);
    bytes
}

fn io_record(base: u32) -> [u8; 12] {
    let mut record = [1, 12, 2, 0, 0, 0, 0xc0, 0xfe, 0, 0, 0, 0];
    record[8..12].copy_from_slice(&base.to_le_bytes());
    record
}

fn routed_madt(records: &[u8]) -> Vec<u8> {
    let mut with_controller = io_record(0).to_vec();
    with_controller.extend_from_slice(records);
    madt(&with_controller)
}

#[test]
fn no_madt_is_an_explicit_boot_refusal() {
    assert_eq!(madt_bytes(None), Err(Refusal::NoMadt));
    assert_eq!(Refusal::NoMadt.message(), Refusal::BadMadt.message());
    assert!(Refusal::NoMadt.message().ends_with(b"halting\n"));
}

#[test]
fn malformed_madt_never_admits_a_valid_prefix() {
    // Enabled CPU followed by a truncated record, a zero-length record or
    // an otherwise well-formed record too short for its known type.
    let cpu = [0, 8, 0, 1, 1, 0, 0, 0];
    for tail in [&[1][..], &[1, 12, 0][..], &[7, 0][..], &[0, 2][..], &[2, 9, 0, 0, 0, 0, 0, 0, 0][..]] {
        let mut records = cpu.to_vec();
        records.extend_from_slice(tail);
        assert_eq!(madt_bytes(Some(&routed_madt(&records))), Err(Refusal::BadMadt));
    }
    let valid = routed_madt(&cpu);
    for field in [0, 4, 9] {
        let mut bad = valid.clone();
        bad[field] ^= 1;
        assert_eq!(madt_bytes(Some(&bad)), Err(Refusal::BadMadt));
    }
    assert_eq!(madt_bytes(Some(&[0; 43])), Err(Refusal::BadMadt));
}

#[test]
fn valid_madt_and_ten_byte_override_preserve_irq_flags() {
    let iso = [2, 10, 0, 9, 23, 0, 0, 0, 0x0f, 0];
    let mut records = vec![0, 8, 0, 1, 1, 0, 0, 0];
    records.extend_from_slice(&[1, 12, 2, 0, 0, 0, 0xc0, 0xfe, 0, 0, 0, 0]);
    records.extend_from_slice(&iso);
    records.extend_from_slice(&[0x7f, 3, 0]); // Unknown, bounded record.
    let bytes = madt(&records);
    assert_eq!(madt_bytes(Some(&bytes)), Ok(bytes.as_slice()));
    assert_eq!(interrupt_override(&iso), Some((0, 9, 23, 0x000f)));
    assert_eq!(interrupt_override(&iso[..9]), None);
}

#[test]
fn unsupported_or_invalid_controller_addresses_are_refused() {
    for address in [0u32, 0xfee0_0001] {
        let mut bytes = routed_madt(&[]);
        bytes[36..40].copy_from_slice(&address.to_le_bytes());
        checksum(&mut bytes);
        assert_eq!(madt_bytes(Some(&bytes)), Err(Refusal::BadMadt));
    }
    for address in [0u32, 0xfec0_0001] {
        let mut io = vec![1, 12, 2, 0];
        io.extend_from_slice(&address.to_le_bytes());
        io.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(madt_bytes(Some(&madt(&io))), Err(Refusal::BadMadt));
    }
    // A type-5 record shorter than the spec-defined 12 bytes is refused.
    assert_eq!(madt_bytes(Some(&routed_madt(&[5, 11, 0, 0, 0, 0, 0xe0, 0xfe, 0, 0, 0]))), Err(Refusal::BadMadt));
}

#[test]
fn bad_header_with_valid_lapic_override_is_accepted() {
    // (a) header=0 but a well-formed valid type-5 override supplies the base.
    let mut bytes = routed_madt(&lapic_override_record(0xfee0_0000));
    bytes[36..40].copy_from_slice(&0u32.to_le_bytes());
    checksum(&mut bytes);
    assert_eq!(madt_bytes(Some(&bytes)), Ok(bytes.as_slice()));
    assert_eq!(madt_lapic_base(&bytes), Ok(0xfee0_0000));
}

#[test]
fn misaligned_header_with_valid_lapic_override_is_accepted() {
    // (b) misaligned header field is superseded by a valid type-5 override.
    let mut bytes = routed_madt(&lapic_override_record(0xfee0_0000));
    bytes[36..40].copy_from_slice(&0xfee0_0001u32.to_le_bytes());
    checksum(&mut bytes);
    assert_eq!(madt_bytes(Some(&bytes)), Ok(bytes.as_slice()));
    assert_eq!(madt_lapic_base(&bytes), Ok(0xfee0_0000));
}

#[test]
fn bad_header_with_no_lapic_override_is_refused() {
    // (c) invalid header and no valid override -> BadMadt.
    let mut bytes = routed_madt(&[]);
    bytes[36..40].copy_from_slice(&0u32.to_le_bytes());
    checksum(&mut bytes);
    assert_eq!(madt_bytes(Some(&bytes)), Err(Refusal::BadMadt));
    assert_eq!(madt_lapic_base(&bytes), Err(Refusal::BadMadt));
}

#[test]
fn bad_header_with_invalid_lapic_override_is_refused() {
    // (d) invalid header + invalid override -> BadMadt (override cannot rescue it).
    let mut bytes = routed_madt(&lapic_override_record(0xfee0_0001));
    bytes[36..40].copy_from_slice(&0u32.to_le_bytes());
    checksum(&mut bytes);
    assert_eq!(madt_bytes(Some(&bytes)), Err(Refusal::BadMadt));
    assert_eq!(madt_lapic_base(&bytes), Err(Refusal::BadMadt));
}

fn lapic_override_record(addr: u64) -> [u8; 12] {
    let mut record = [5u8, 12, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    record[4..12].copy_from_slice(&addr.to_le_bytes());
    record
}

#[test]
fn lapic_address_override_record_is_decoded_and_validated() {
    let record = lapic_override_record(0xfee0_0000);
    assert_eq!(lapic_address_override(&record), Some(0xfee0_0000));
    assert_eq!(lapic_address_override(&record[..11]), None);
    let mut bad_len = record;
    bad_len[1] = 11;
    assert_eq!(lapic_address_override(&bad_len), None);
}

#[test]
fn madt_without_override_uses_header_lapic_base() {
    let bytes = routed_madt(&[]);
    assert_eq!(madt_bytes(Some(&bytes)), Ok(bytes.as_slice()));
    assert_eq!(madt_lapic_base(&bytes), Ok(0xfee0_0000));
}

#[test]
fn valid_lapic_address_override_is_honoured() {
    let bytes = routed_madt(&lapic_override_record(0xfee0_1000));
    assert_eq!(madt_bytes(Some(&bytes)), Ok(bytes.as_slice()));
    assert_eq!(madt_lapic_base(&bytes), Ok(0xfee0_1000));
}

#[test]
fn invalid_lapic_address_override_is_refused() {
    for addr in [0u64, 0xfee0_0001, 0x1_0000_0000] {
        let bytes = routed_madt(&lapic_override_record(addr));
        assert_eq!(madt_bytes(Some(&bytes)), Err(Refusal::BadMadt));
        assert_eq!(madt_lapic_base(&bytes), Err(Refusal::BadMadt));
    }
    // Wrong record length for type 5 is also refused (spec defines exactly 12).
    let mut short = routed_madt(&lapic_override_record(0xfee0_0000));
    // patch the type-5 record length (last record) down to 11: find it.
    let n = short.len();
    short[n - 12 + 1] = 11;
    checksum(&mut short);
    assert_eq!(madt_bytes(Some(&short)), Err(Refusal::BadMadt));

    // Oversized type-5 record (length 16) is also refused.
    let mut over = [0u8; 16];
    over[0] = 5;
    over[1] = 16;
    over[4..12].copy_from_slice(&0xfee0_0000u64.to_le_bytes());
    let bytes = routed_madt(&over);
    assert_eq!(madt_bytes(Some(&bytes)), Err(Refusal::BadMadt));
    assert_eq!(madt_lapic_base(&bytes), Err(Refusal::BadMadt));
}

#[test]
fn duplicate_lapic_overrides_must_agree() {
    let same = [lapic_override_record(0xfee0_1000), lapic_override_record(0xfee0_1000)].concat();
    let bytes = routed_madt(&same);
    assert_eq!(madt_bytes(Some(&bytes)), Ok(bytes.as_slice()));
    assert_eq!(madt_lapic_base(&bytes), Ok(0xfee0_1000));

    let disagree = [lapic_override_record(0xfee0_1000), lapic_override_record(0xfee0_2000)].concat();
    let bytes = routed_madt(&disagree);
    assert_eq!(madt_bytes(Some(&bytes)), Err(Refusal::BadMadt));
    assert_eq!(madt_lapic_base(&bytes), Err(Refusal::BadMadt));
}

fn rates(pit: Result<(), Refusal>) -> Result<(u64, u64), Refusal> {
    calibration_frequencies(pit, 10_000_000, 9_500_000, 100, 10_000_100, 1_193_182, 5_966)
}

#[test]
fn pit_calibration_failure_is_bounded_and_propagated() {
    let mut reads = 0;
    let (polls, result) = wait_for_pit(|| { reads += 1; 0x30 }, 7);
    assert_eq!((reads, polls), (7, 7));
    assert_eq!(result, Err(Refusal::PitTimeout));
    assert_eq!(rates(result), Err(Refusal::PitTimeout));
    assert!(Refusal::PitTimeout.message().ends_with(b"halting\n"));
}

#[test]
fn pit_reading_zero_refuses_without_a_zero_clock() {
    let mut reads = 0;
    let (polls, result) = wait_for_pit(|| { reads += 1; 0 }, 7);
    assert_eq!((reads, polls), (1, 1));
    assert_eq!(result, Err(Refusal::PitZero));
    assert_eq!(rates(result), Err(Refusal::PitZero));
    assert!(Refusal::PitZero.message().ends_with(b"halting\n"));
}

#[test]
fn pit_floating_bus_is_not_a_terminal_count() {
    let (polls, result) = wait_for_pit(|| 0xff, 7);
    assert_eq!(polls, 1);
    assert_eq!(rates(result), Err(Refusal::PitBadStatus));
    assert!(Refusal::PitBadStatus.message().ends_with(b"halting\n"));
}

#[test]
fn pit_waits_for_loaded_terminal_count_then_calibrates() {
    let mut statuses = [0x70, 0xf0, 0x30, 0xb0].into_iter();
    let (polls, result) = wait_for_pit(|| statuses.next().expect("poll bound"), 7);
    assert_eq!(polls, 4);
    assert_eq!(result, Ok(()));
    assert_eq!(rates(result), Ok((99_998_491, 1_999_969_829)));
}

#[test]
fn completed_pit_with_unusable_counters_is_refused() {
    let bad = Err(Refusal::BadCalibration);
    // Stopped LAPIC, stopped TSC, backward TSC, overflow, zero divisor.
    assert_eq!(calibration_frequencies(Ok(()), 9, 9, 0, 10_000_000, 1_193_182, 5_966), bad);
    assert_eq!(calibration_frequencies(Ok(()), 500_000, 0, 9, 9, 1_193_182, 5_966), bad);
    assert_eq!(calibration_frequencies(Ok(()), 500_000, 0, 10, 9, 1_193_182, 5_966), bad);
    assert_eq!(calibration_frequencies(Ok(()), 500_000, 0, 0, u64::MAX, 1_193_182, 5_966), bad);
    assert_eq!(calibration_frequencies(Ok(()), 500_000, 0, 0, 10_000_000, 1_193_182, 0), bad);
    assert!(Refusal::BadCalibration.message().ends_with(b"halting\n"));
}

#[test]
fn ioapic_gsi_window_overflow_is_refused_before_routing() {
    // The MMIO version field can describe at most 256 pins. Admission must
    // reserve that whole window before the actual count is available.
    let mut io = [1, 12, 2, 0, 0, 0, 0xc0, 0xfe, 0, 0, 0, 0];
    for base in [u32::MAX - 255, u32::MAX - 1, u32::MAX] {
        io[8..12].copy_from_slice(&base.to_le_bytes());
        let bytes = routed_madt(&io);
        assert_eq!(madt_bytes(Some(&bytes)), Err(Refusal::BadMadt));
    }
    for base in [0, 24, u32::MAX - 256] {
        io[8..12].copy_from_slice(&base.to_le_bytes());
        let bytes = routed_madt(&io);
        let admitted = madt_bytes(Some(&bytes)).expect("representable GSI window");
        let admitted_base = u32::from_le_bytes(admitted[64..68].try_into().unwrap());
        // Arithmetic safety applies to every admitted record, even though
        // boot only routes through the first (base-zero here) controller.
        assert_eq!(admitted_base + 1, base.checked_add(1).unwrap());
        assert!(admitted_base.checked_add(256).is_some());
    }
}

fn iso_record(bus: u8, source: u8, gsi: u32, flags: u16) -> [u8; 10] {
    let mut record = [2, 10, bus, source, 0, 0, 0, 0, 0, 0];
    record[4..8].copy_from_slice(&gsi.to_le_bytes());
    record[8..10].copy_from_slice(&flags.to_le_bytes());
    record
}

#[test]
fn reserved_iso_flags_are_refused_before_routing() {
    for flags in [2, 6, 14, 8, 9, 11, 0x10, 0x8000] {
        let bytes = routed_madt(&iso_record(0, 9, 23, flags));
        assert_eq!(madt_bytes(Some(&bytes)), Err(Refusal::BadMadt));
    }
    // Conforms-to-bus, active high/low and edge/level are defined encodings.
    for flags in [0, 1, 3, 4, 5, 7, 12, 13, 15] {
        let record = iso_record(0, 9, 23, flags);
        let bytes = routed_madt(&record);
        assert_eq!(madt_bytes(Some(&bytes)), Ok(bytes.as_slice()));
        assert_eq!(interrupt_override(&record), Some((0, 9, 23, flags)));
    }
    // The consumers assume ISA: do not treat an unknown bus as ISA defaults.
    for (bus, source) in [(1, 9), (0, 16)] {
        let bytes = routed_madt(&iso_record(bus, source, 23, 0));
        assert_eq!(madt_bytes(Some(&bytes)), Err(Refusal::BadMadt));
    }
}

#[test]
fn fixed_legacy_irq_remaps_are_explicitly_refused() {
    // The kernel routes these lines without source-to-GSI translation.
    // Reject both moving a fixed source and stealing its fixed destination.
    for (source, gsi) in [(1, 2), (12, 23), (1, 12), (12, 1), (0, 1), (0, 12)] {
        let bytes = routed_madt(&iso_record(0, source, gsi, 0));
        assert_eq!(madt_bytes(Some(&bytes)), Err(Refusal::BadMadt));
    }
    for source in [1, 12] {
        let record = iso_record(0, source, source as u32, 0x0f);
        let bytes = routed_madt(&record);
        assert_eq!(madt_bytes(Some(&bytes)), Ok(bytes.as_slice()));
        assert_eq!(interrupt_override(&record), Some((0, source, source as u32, 0x0f)));
    }
    // Common PIT IRQ0 -> GSI2 remains admissible; this is not a ban on all
    // MADT overrides, and the PIT calibration uses polling rather than IRQ0.
    let bytes = routed_madt(&iso_record(0, 0, 2, 0));
    assert_eq!(madt_bytes(Some(&bytes)), Ok(bytes.as_slice()));
}

#[test]
fn first_ioapic_must_own_the_fixed_gsi_lower_bound() {
    let mut wrong_order = io_record(24).to_vec();
    wrong_order.extend_from_slice(&io_record(0));
    let bytes = madt(&wrong_order);
    assert_eq!(madt_bytes(Some(&bytes)), Err(Refusal::BadMadt));

    let mut usable_order = io_record(0).to_vec();
    usable_order.extend_from_slice(&io_record(24));
    let bytes = madt(&usable_order);
    assert_eq!(madt_bytes(Some(&bytes)), Ok(bytes.as_slice()));
    assert!(ioapic_covers_fixed_gsis(0, 23));
    assert!(!ioapic_covers_fixed_gsis(24, 23));

    // No initialized controller, or a first base above GSI1, cannot work.
    assert_eq!(madt_bytes(Some(&madt(&[]))), Err(Refusal::BadMadt));
    assert_eq!(madt_bytes(Some(&madt(&io_record(2)))), Err(Refusal::BadMadt));
    // Base 1 can cover every required GSI if the actual last pin is >= 11.
    let bytes = madt(&io_record(1));
    assert_eq!(madt_bytes(Some(&bytes)), Ok(bytes.as_slice()));
}

#[test]
fn first_ioapic_hardware_window_must_cover_all_fixed_routes() {
    assert!(!ioapic_covers_fixed_gsis(0, 0));
    assert!(!ioapic_covers_fixed_gsis(0, 1));
    assert!(!ioapic_covers_fixed_gsis(0, 11));
    assert!(ioapic_covers_fixed_gsis(0, 12));
    assert!(!ioapic_covers_fixed_gsis(1, 10));
    assert!(ioapic_covers_fixed_gsis(1, 11));
    assert!(!ioapic_covers_fixed_gsis(2, 255));
    assert!(ioapic_covers_fixed_gsis(0, 255));
    assert!(!ioapic_covers_fixed_gsis(0, 256));
    assert!(!ioapic_covers_fixed_gsis(u32::MAX, 1));
}


#[path = "../../kernel/src/boot_refusal.rs"]
mod boot_refusal;

fn firmware_text(chunks: &[Vec<u16>]) -> String {
    let mut units = Vec::new();
    for chunk in chunks {
        assert!(chunk.len() <= 128);
        assert_eq!(chunk.last(), Some(&0));
        assert!(!chunk[..chunk.len() - 1].contains(&0));
        units.extend_from_slice(&chunk[..chunk.len() - 1]);
    }
    String::from_utf16(&units).unwrap()
}

#[test]
fn pre_exit_refusals_preserve_serial_bytes_and_emit_console_text() {
    let reasons: &[&[u8]] = &[
        b"Boot: ERROR entry stack canary damaged; halting\n",
        b"Memory: ERROR LoadedImage extent unavailable; halting\n",
        b"Boot: ERROR entry stack outside LoadedImage; halting\n",
        b"Memory: ERROR map exceeds the kernel buffer; halting\n",
        b"Memory: ERROR frame bitmap allocation failed; halting\n",
    ];
    for &reason in reasons {
        let serial = std::cell::RefCell::new(Vec::new());
        let mut chunks = Vec::new();
        boot_refusal::message(reason, true, |byte| serial.borrow_mut().push(byte), |text| {
            assert_eq!(serial.borrow().as_slice(), reason, "serial completes before firmware output");
            chunks.push(text.to_vec());
            true
        });
        assert_eq!(serial.into_inner(), reason);
        assert_eq!(firmware_text(&chunks), std::str::from_utf8(reason).unwrap().replace('\n', "\r\n"));
    }
    // The ACPI refusal is three real message calls, including a dynamic reason.
    let parts: &[&[u8]] = &[b"ACPI: ERROR root snapshot: ", b"RSDP: bad checksum", b"; halting\n"];
    let mut serial = Vec::new();
    let mut chunks = Vec::new();
    for part in parts {
        boot_refusal::message(part, true, |byte| serial.push(byte), |text| {
            chunks.push(text.to_vec()); true
        });
    }
    assert_eq!(serial, b"ACPI: ERROR root snapshot: RSDP: bad checksum; halting\n");
    assert_eq!(firmware_text(&chunks), "ACPI: ERROR root snapshot: RSDP: bad checksum; halting\r\n");
}

#[test]
fn pre_exit_console_failure_or_expired_services_never_changes_serial() {
    let bytes = [b'x'; 400];
    for fail_at in [1, 2] {
        let mut serial = Vec::new();
        let mut attempts = 0;
        boot_refusal::message(&bytes, true, |byte| serial.push(byte), |_| {
            attempts += 1;
            attempts < fail_at
        });
        assert_eq!(serial, bytes);
        assert_eq!(attempts, fail_at, "a failed console chunk is not retried");
    }
    let mut serial = Vec::new();
    boot_refusal::message(&bytes, false, |byte| serial.push(byte), |_| {
        panic!("post-exit output must not touch firmware")
    });
    assert_eq!(serial, bytes);
}

#[test]
fn pre_exit_console_chunks_and_panic_format_keep_the_complete_reason() {
    // Split a CR/LF pair over a chunk, retain UTF-16 text and replace interior
    // NUL instead of silently truncating the rest of the reason.
    let bytes = format!("{}\r\nreason: café\0tail\n", "x".repeat(126));
    let mut chunks = Vec::new();
    assert!(boot_refusal::console_bytes(bytes.as_bytes(), |text| {
        chunks.push(text.to_vec()); true
    }));
    assert!(chunks.len() > 1);
    assert_eq!(firmware_text(&chunks), format!("{}\r\nreason: café\u{fffd}tail\r\n", "x".repeat(126)));
    chunks.clear();
    boot_refusal::console_format(format_args!("!! KERNEL PANIC: {} at {}:{}\n", "boot refusal", "main.rs", 123), |text| {
        chunks.push(text.to_vec()); true
    });
    assert_eq!(firmware_text(&chunks), "!! KERNEL PANIC: boot refusal at main.rs:123\r\n");
    struct SplitCrLf;
    impl core::fmt::Display for SplitCrLf {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            f.write_str("split\r")?;
            f.write_str("\nreason\n")
        }
    }
    chunks.clear();
    boot_refusal::console_format(format_args!("{SplitCrLf}"), |text| {
        chunks.push(text.to_vec()); true
    });
    assert_eq!(firmware_text(&chunks), "split\r\nreason\r\n");
    let mut calls = 0;
    boot_refusal::console_format(format_args!("{} {}", "first", "later"), |_| {
        calls += 1; false
    });
    assert_eq!(calls, 1, "formatting stops when the firmware console fails");
}

// Verbatim production expression, compiled for both the kernel and held
// fixture Status field types; no copied status-conversion algorithm.
include!(concat!(env!("OUT_DIR"), "/boot_status_hex.rs"));

#[test]
fn pre_exit_memory_status_keeps_full_width_lowercase_hex() {
    struct Status<T>(T);
    for status in [0usize, 9, 0xabcdef, (1usize << (usize::BITS - 1)) | 9, usize::MAX] {
        let mut serial = Vec::new();
        let mut chunks = Vec::new();
        let digits = boot_status_hex!(Status(status));
        assert_eq!(digits, boot_status_hex!(Status(status as u64)));
        for part in [b"Memory: ERROR capturing UEFI memory map: 0x".as_slice(),
                     digits.as_slice(), b"\n".as_slice()] {
            boot_refusal::message(part, true, |byte| serial.push(byte), |text| {
                chunks.push(text.to_vec()); true
            });
        }
        let expected = format!("Memory: ERROR capturing UEFI memory map: 0x{:0width$x}\n", status,
                               width = std::mem::size_of::<usize>() * 2);
        assert_eq!(serial, expected.as_bytes());
        assert_eq!(firmware_text(&chunks), expected.replace('\n', "\r\n"));
    }
}
