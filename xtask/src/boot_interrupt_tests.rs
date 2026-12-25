//! The same byte validation, polling and calibration used during BSP boot.
#[path = "../../kernel/src/arch/x86_64/boot_policy.rs"]
pub(crate) mod boot_policy;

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

use crate::graphics_tests::{framebuffer, surface};

#[path = "../../kernel/src/graphics/refusal.rs"]
mod refusal;

fn pixel_word(mem: &[u8], stride: usize, x: usize, y: usize) -> u32 {
    let at = (y * stride + x) * 4;
    u32::from_le_bytes([mem[at], mem[at + 1], mem[at + 2], mem[at + 3]])
}

#[test]
fn post_exit_refusal_raster_preserves_rgb_bgr_stride_and_bounds() {
    use aios_text_render::{glyph, FALLBACK_GLYPH};
    use framebuffer::{FramebufferDescriptor, PixelFormat};
    use surface::FramebufferSurface;

    let width = 640usize;
    let height = 260usize;
    let stride = 672usize;
    let fb_bytes = stride * height * 4;
    let canary_tail = 128usize;
    let reason = b"[BOOT] ERROR: MADT has no usable local APICs; halting\n";

    for (format, expected_bg, expected_header_fg) in [
        (PixelFormat::Bgr, 0x0000_00AAu32, 0x00FF_FF55u32),
        (PixelFormat::Rgb, 0x00AA_0000u32, 0x0055_FFFFu32),
    ] {
        let desc = FramebufferDescriptor::new(width, height, stride, format, 0x8000_0000, fb_bytes);
        let mut backing = vec![0xA5u8; fb_bytes + canary_tail];
        let mut hw = unsafe { FramebufferSurface::new(&desc, backing.as_mut_ptr()) };
        assert!(refusal::paint_fatal_screen(&mut hw, &desc, reason));

        // Top-left margin pixel is painted in the exact GOP channel order with reserved byte 0.
        assert_eq!(pixel_word(&backing, stride, 0, 0), expected_bg);
        assert_eq!(refusal::BG_COLOR.to_pixel_val(format), expected_bg);

        // Header 'A' at (24, 24), scale 2 (16x16): glyph('A') has apex ink at (2, 0) and bg at (0, 0).
        let glyph_a = glyph('A').expect("printable ASCII glyph");
        assert_ne!(glyph_a[0] & (1 << 2), 0);
        assert_eq!(glyph_a[0] & (1 << 0), 0);
        assert_eq!(pixel_word(&backing, stride, 24, 24), expected_bg);
        assert_eq!(pixel_word(&backing, stride, 24 + 4, 24), expected_header_fg);
        assert_eq!(pixel_word(&backing, stride, 24 + 5, 25), expected_header_fg);

        // Body row 0 starts at y = 24 + 20 = 44 in bright white (0x00FF_FFFF in both RGB and BGR).
        let mut body_ink_pixels = 0usize;
        for y in 44..60 {
            for x in 24..width - 24 {
                let px = pixel_word(&backing, stride, x, y);
                assert!(px == expected_bg || px == 0x00FF_FFFF);
                if px == 0x00FF_FFFF {
                    body_ink_pixels += 1;
                }
            }
        }
        assert!(body_ink_pixels > 0, "diagnostic body must draw foreground ink");

        // Stride padding on every scanline and trailing canary bytes must stay untouched.
        for y in 0..height {
            let pad_start = (y * stride + width) * 4;
            let pad_end = (y * stride + stride) * 4;
            assert!(
                backing[pad_start..pad_end].iter().all(|&b| b == 0xA5),
                "stride padding touched on row {y} ({format:?})"
            );
        }
        assert!(backing[fb_bytes..].iter().all(|&b| b == 0xA5));
    }

    // Sub-glyph tiny dimensions (1x1 and 6x5) clear visible pixels only and touch no padding.
    for (tiny_w, tiny_h, tiny_stride) in [(1usize, 1usize, 4usize), (6, 5, 12)] {
        let bytes = tiny_stride * tiny_h * 4;
        let desc = FramebufferDescriptor::new(
            tiny_w,
            tiny_h,
            tiny_stride,
            PixelFormat::Bgr,
            0x8000_0000,
            bytes,
        );
        let mut backing = vec![0x5Au8; bytes + 64];
        let mut hw = unsafe { FramebufferSurface::new(&desc, backing.as_mut_ptr()) };
        assert!(refusal::paint_fatal_screen(&mut hw, &desc, reason));
        for y in 0..tiny_h {
            for x in 0..tiny_w {
                assert_eq!(pixel_word(&backing, tiny_stride, x, y), 0x0000_00AA);
            }
            let pad_start = (y * tiny_stride + tiny_w) * 4;
            let pad_end = (y * tiny_stride + tiny_stride) * 4;
            assert!(backing[pad_start..pad_end].iter().all(|&b| b == 0x5A));
        }
        assert!(backing[bytes..].iter().all(|&b| b == 0x5A));
    }

    // Tiny 8x8 surface renders one fallback box directly at (0, 0) when given non-ASCII input.
    let desc_8x8 = FramebufferDescriptor::new(8, 8, 10, PixelFormat::Rgb, 0x8000_0000, 10 * 8 * 4);
    let mut mem_8x8 = vec![0xCCu8; 10 * 8 * 4];
    let mut hw_8x8 = unsafe { FramebufferSurface::new(&desc_8x8, mem_8x8.as_mut_ptr()) };
    assert!(refusal::paint_fatal_screen(&mut hw_8x8, &desc_8x8, "é".as_bytes()));
    for (gy, &mask) in FALLBACK_GLYPH.iter().enumerate() {
        for gx in 0..8 {
            let expected = if (mask & (1 << gx)) != 0 {
                0x00FF_FFFF
            } else {
                0x00AA_0000
            };
            assert_eq!(pixel_word(&mem_8x8, 10, gx, gy), expected);
        }
    }

    // Invalid descriptors write zero bytes.
    let bad = FramebufferDescriptor::new(16, 16, 12, PixelFormat::Bgr, 0x8000_0000, 16 * 16 * 4);
    let mut untouched = vec![0xEEu8; 16 * 16 * 4];
    let mut bad_hw = unsafe { FramebufferSurface::new(&bad, untouched.as_mut_ptr()) };
    assert!(!refusal::paint_fatal_screen(&mut bad_hw, &bad, reason));
    assert!(untouched.iter().all(|&b| b == 0xEE));
}

#[test]
fn post_exit_refusal_text_wraps_and_truncates_without_allocation() {
    let collect = |msg: &[u8], cols: usize, rows: usize| -> (Vec<Vec<u8>>, bool) {
        let mut out = Vec::new();
        let (count, truncated) = refusal::layout_message(msg, cols, rows, |idx, line| {
            assert_eq!(idx, out.len());
            assert!(line.len() <= cols);
            out.push(line.to_vec());
        });
        assert_eq!(count, out.len());
        (out, truncated)
    };

    // Short complete refusal keeps every character and trims only the trailing newline.
    let short = b"Boot: ERROR permanent BSP stack verification failed; halting\n";
    let (lines, truncated) = collect(short, refusal::MAX_COLS, refusal::MAX_BODY_ROWS);
    assert!(!truncated);
    assert_eq!(
        lines,
        vec![b"Boot: ERROR permanent BSP stack verification failed; halting".to_vec()]
    );

    // Exact-width line + newline uses deferred wrap without a blank line; exact full grid does not truncate.
    let (lines, truncated) = collect(b"ABCD\nEFGH", 4, 2);
    assert!(!truncated);
    assert_eq!(lines, vec![b"ABCD".to_vec(), b"EFGH".to_vec()]);

    let (lines, truncated) = collect(b"ABCDEFGH", 4, 2);
    assert!(!truncated);
    assert_eq!(lines, vec![b"ABCD".to_vec(), b"EFGH".to_vec()]);

    // Overflowing the row budget stamps a visible ASCII marker.
    let (lines, truncated) = collect(b"ABCDEFGHI", 4, 2);
    assert!(truncated);
    assert_eq!(lines, vec![b"ABCD".to_vec(), b"E...".to_vec()]);

    let (narrow, truncated) = collect(b"ABCDE", 3, 1);
    assert!(truncated);
    assert_eq!(narrow, vec![b"AB>".to_vec()]);

    // Overflowing MAX_MESSAGE_BYTES stamps "..." even when rows remain below MAX_BODY_ROWS.
    let over_cap = vec![b'x'; refusal::MAX_MESSAGE_BYTES + 32];
    let (capped_lines, truncated) = collect(&over_cap, refusal::MAX_COLS, refusal::MAX_BODY_ROWS);
    assert!(truncated);
    assert!(capped_lines.len() <= refusal::MAX_BODY_ROWS);
    assert!(capped_lines.last().unwrap().ends_with(b"..."));

    // Tabs, CR/LF variants, control bytes, valid non-ASCII UTF-8, and invalid UTF-8 stay bounded.
    let mixed = b"a\tb\r\nc\rd\0\x1bcaf\xc3\xa9\xff!";
    let (mixed_lines, truncated) = collect(mixed, 16, 4);
    assert!(!truncated);
    assert_eq!(
        mixed_lines,
        vec![
            b"a   b".to_vec(),
            b"c".to_vec(),
            vec![
                b'd',
                refusal::FALLBACK_BYTE,
                refusal::FALLBACK_BYTE,
                b'c',
                b'a',
                b'f',
                refusal::FALLBACK_BYTE,
                refusal::FALLBACK_BYTE,
                b'!',
            ],
        ]
    );
}

#[test]
fn post_exit_refusal_admission_rejects_unknown_mapping_and_owner() {
    use core::sync::atomic::AtomicBool;
    use framebuffer::{FramebufferDescriptor, PixelFormat};
    use surface::FramebufferSurface;

    let desc = FramebufferDescriptor::new(64, 32, 64, PixelFormat::Bgr, 0x9000_0000, 64 * 32 * 4);
    let fb_lock = AtomicBool::new(false);
    let ksp = 0x0020_4000u64;

    let attempt = |admission: &refusal::RefusalAdmission,
                   cr3: u64,
                   opt_desc: Option<FramebufferDescriptor>,
                   exc: Option<(u64, u64)>,
                   apic_cb: &dyn Fn() -> u32,
                   mem: &mut [u8]|
     -> bool {
        refusal::try_paint_fatal(
            admission,
            &fb_lock,
            cr3,
            opt_desc,
            exc,
            apic_cb,
            || (),
            |()| {},
            b"fatal refusal\n",
            |d, msg| {
                let mut hw = unsafe { FramebufferSurface::new(d, mem.as_mut_ptr()) };
                refusal::paint_fatal_screen(&mut hw, d, msg)
            },
        )
    };

    // 1. Phase F (unarmed): never writes.
    let unarmed = refusal::RefusalAdmission::new();
    let mut mem = vec![0x11u8; 64 * 32 * 4];
    assert!(!attempt(&unarmed, ksp, Some(desc), None, &|| 0, &mut mem));
    assert!(mem.iter().all(|&b| b == 0x11));

    // 2. Absent/mapping-disabled descriptor or zero PML4 cannot arm.
    let no_desc = refusal::RefusalAdmission::new();
    assert!(!no_desc.arm(ksp, false));
    assert!(!attempt(&no_desc, ksp, Some(desc), None, &|| 0, &mut mem));
    let zero_pml4 = refusal::RefusalAdmission::new();
    assert!(!zero_pml4.arm(0, true));

    // 3. K phase before AP startup: rejects wrong CR3, missing descriptor, #DF, #MC, and
    //    framebuffer-range #PF without consuming the latch or invoking APIC/CPUID; then admits BSP.
    let k_pre_ap = refusal::RefusalAdmission::new();
    assert!(k_pre_ap.arm(ksp, true));
    let forbid_apic = || -> u32 { panic!("pre-AP BSP admission must not query APIC/CPUID") };
    assert!(!attempt(
        &k_pre_ap,
        0x0030_0000,
        Some(desc),
        None,
        &forbid_apic,
        &mut mem
    ));
    assert!(!attempt(&k_pre_ap, ksp, None, None, &forbid_apic, &mut mem));
    assert!(!attempt(
        &k_pre_ap,
        ksp,
        Some(desc),
        Some((8, 0)),
        &forbid_apic,
        &mut mem
    ));
    assert!(!attempt(
        &k_pre_ap,
        ksp,
        Some(desc),
        Some((18, 0)),
        &forbid_apic,
        &mut mem
    ));
    assert!(!attempt(
        &k_pre_ap,
        ksp,
        Some(desc),
        Some((14, desc.phys_addr)),
        &forbid_apic,
        &mut mem
    ));
    assert!(!attempt(
        &k_pre_ap,
        ksp,
        Some(desc),
        Some((14, desc.phys_addr + desc.size_bytes as u64 - 1)),
        &forbid_apic,
        &mut mem
    ));
    assert!(mem.iter().all(|&b| b == 0x11));

    // Non-framebuffer #PF on active kernel CR3 (even with low CR3 flag bits) paints once.
    assert!(attempt(
        &k_pre_ap,
        ksp | 0x18,
        Some(desc),
        Some((14, desc.phys_addr + desc.size_bytes as u64)),
        &forbid_apic,
        &mut mem
    ));
    assert!(mem.iter().any(|&b| b != 0x11));

    // 4. Once AP startup begins, AP callers are rejected without consuming the BSP's latch.
    let k_smp = refusal::RefusalAdmission::new();
    assert!(k_smp.arm(ksp, true));
    k_smp.note_ap_startup(2);
    mem.fill(0x22);
    assert!(!attempt(&k_smp, ksp, Some(desc), None, &|| 5, &mut mem));
    assert!(mem.iter().all(|&b| b == 0x22));
    assert!(attempt(&k_smp, ksp, Some(desc), None, &|| 2, &mut mem));
    assert!(mem.iter().any(|&b| b != 0x22));

    // 5. Phase C / S revocation (before battery, compositor, or fallback takeover) blocks all writes
    //    and cannot be re-armed.
    let revoked = refusal::RefusalAdmission::new();
    assert!(revoked.arm(ksp, true));
    revoked.revoke();
    assert!(!revoked.arm(ksp, true));
    mem.fill(0x33);
    assert!(!attempt(&revoked, ksp, Some(desc), None, &|| 0, &mut mem));
    assert!(mem.iter().all(|&b| b == 0x33));
}

#[test]
fn post_exit_refusal_busy_lock_and_recursion_return_without_waiting() {
    use core::sync::atomic::{AtomicBool, Ordering};
    use framebuffer::{FramebufferDescriptor, PixelFormat};
    use std::cell::Cell;
    use surface::FramebufferSurface;

    // 1. Busy lock: single attempt, zero spin, never force-unlocks, restores IF state.
    let busy_lock = AtomicBool::new(true);
    for initial_if in [true, false] {
        let irqs_enabled = Cell::new(initial_if);
        let events = std::cell::RefCell::new(Vec::new());
        let res = refusal::try_with_lock_once(
            &busy_lock,
            || {
                let prev = irqs_enabled.replace(false);
                events.borrow_mut().push(("cli", prev));
                prev
            },
            |saved| {
                irqs_enabled.set(saved);
                events.borrow_mut().push(("restore", saved));
            },
            || panic!("contended lock must not enter body"),
        );
        assert_eq!(res, None);
        assert!(busy_lock.load(Ordering::Acquire), "busy lock must stay held");
        assert_eq!(irqs_enabled.get(), initial_if);
        assert_eq!(
            *events.borrow(),
            vec![("cli", initial_if), ("restore", initial_if)]
        );
    }

    // 2. Uncontended lock + nested recursion attempt through the real admission/lock helper.
    let free_lock = AtomicBool::new(false);
    let desc = FramebufferDescriptor::new(64, 32, 64, PixelFormat::Bgr, 0x8000_0000, 64 * 32 * 4);
    let admission = refusal::RefusalAdmission::new();
    let ksp = 0x0040_0000u64;
    assert!(admission.arm(ksp, true));

    let irqs_enabled = Cell::new(true);
    let mut mem = vec![0x77u8; 64 * 32 * 4];
    let nested_painted = Cell::new(false);

    let painted = refusal::try_paint_fatal(
        &admission,
        &free_lock,
        ksp,
        Some(desc),
        None,
        || 0,
        || irqs_enabled.replace(false),
        |saved| irqs_enabled.set(saved),
        b"[BOOT] ERROR: PIT timeout; halting\n",
        |d, msg| {
            assert!(free_lock.load(Ordering::Acquire));
            assert!(!irqs_enabled.get());
            // Simulate a recursive fault/panic inside the painter: one-shot latch rejects immediately.
            let nested = refusal::try_paint_fatal(
                &admission,
                &free_lock,
                ksp,
                Some(*d),
                None,
                || 0,
                || panic!("one-shot latch must reject before touching IRQ/lock state"),
                |_: bool| {},
                b"nested fault\n",
                |_, _| panic!("nested painter must not run"),
            );
            nested_painted.set(nested);
            let mut hw = unsafe { FramebufferSurface::new(d, mem.as_mut_ptr()) };
            refusal::paint_fatal_screen(&mut hw, d, msg)
        },
    );
    assert!(painted);
    assert!(!nested_painted.get());
    assert!(!free_lock.load(Ordering::Acquire), "lock released on exit");
    assert!(irqs_enabled.get(), "prior IF=1 restored on exit");

    // Second fatal refusal after completion is also rejected without touching the surface.
    let snapshot = mem.clone();
    let second = refusal::try_paint_fatal(
        &admission,
        &free_lock,
        ksp,
        Some(desc),
        None,
        || 0,
        || panic!("claimed latch must return before masking IRQs"),
        |_: bool| {},
        b"second refusal\n",
        |_, _| panic!("second refusal must not paint"),
    );
    assert!(!second);
    assert_eq!(mem, snapshot);
}

#[test]
fn post_exit_refusal_keeps_serial_and_multipart_reason() {
    use core::sync::atomic::AtomicBool;
    use framebuffer::{FramebufferDescriptor, PixelFormat};
    use surface::FramebufferSurface;

    let desc = FramebufferDescriptor::new(320, 96, 320, PixelFormat::Bgr, 0x8000_0000, 320 * 96 * 4);
    let ksp = 0x0050_0000u64;

    // 1. Pre-K (F) fragments are emitted to serial verbatim and never leak into K staging.
    let admission = refusal::RefusalAdmission::new();
    let stage = refusal::MultipartStage::new();
    let fb_lock = AtomicBool::new(false);
    let serial = std::cell::RefCell::new(Vec::new());

    for pre_k in [b"Boot: early F note: ".as_slice(), b"ignored by K\n".as_slice()] {
        boot_refusal::message(
            pre_k,
            false,
            |b| serial.borrow_mut().push(b),
            |_| panic!("post-exit must never call ConOut"),
        );
        stage.stage(&admission, pre_k, || 0, || (), |()| {});
    }
    assert_eq!(&*serial.borrow(), b"Boot: early F note: ignored by K\n");

    // 2. Arm K and emit a 3-part refusal; serial finishes every byte before screen painting runs,
    //    and the screen matches painting the complete concatenated message (never just "; halting").
    serial.borrow_mut().clear();
    assert!(admission.arm(ksp, true));
    let parts: &[&[u8]] = &[
        b"Boot: ERROR permanent stack: ",
        b"guard page verification failed",
        b"; halting\n",
    ];
    let expected_full = b"Boot: ERROR permanent stack: guard page verification failed; halting\n";

    for &part in &parts[..2] {
        boot_refusal::message(part, false, |b| serial.borrow_mut().push(b), |_| false);
        stage.stage(&admission, part, || 0, || (), |()| {});
    }

    let last = parts[2];
    boot_refusal::message(last, false, |b| serial.borrow_mut().push(b), |_| false);
    stage.stage(&admission, last, || 0, || (), |()| {});

    let mut staged_buf = [0u8; refusal::MAX_MESSAGE_BYTES + 1];
    let combined = stage.copy_or_fallback(&mut staged_buf, last, || (), |()| {});
    assert_eq!(combined, expected_full.as_slice());

    let mut actual_screen = vec![0u8; 320 * 96 * 4];
    let painted = refusal::try_paint_fatal(
        &admission,
        &fb_lock,
        ksp,
        Some(desc),
        None,
        || 0,
        || (),
        |()| {},
        combined,
        |d, msg| {
            // Serial bytes are already complete before any MMIO write occurs.
            assert_eq!(serial.borrow().as_slice(), expected_full.as_slice());
            let mut hw = unsafe { FramebufferSurface::new(d, actual_screen.as_mut_ptr()) };
            refusal::paint_fatal_screen(&mut hw, d, msg)
        },
    );
    assert!(painted);

    let mut oracle_screen = vec![0u8; 320 * 96 * 4];
    let mut oracle_hw = unsafe { FramebufferSurface::new(&desc, oracle_screen.as_mut_ptr()) };
    assert!(refusal::paint_fatal_screen(
        &mut oracle_hw,
        &desc,
        expected_full
    ));
    assert_eq!(actual_screen, oracle_screen);

    // 3. Bounded panic/exception formatting and painter refusal (e.g. busy lock) leave serial intact.
    let busy_admission = refusal::RefusalAdmission::new();
    assert!(busy_admission.arm(ksp, true));
    let held_lock = AtomicBool::new(true);
    let mut panic_serial = Vec::new();
    let mut fmt_buf = [0u8; refusal::MAX_MESSAGE_BYTES + 1];
    let used = refusal::format_bounded(
        &mut fmt_buf,
        format_args!("!! KERNEL PANIC: {} at {}:{}\n", "MemoryDb mismatch", "main.rs", 470),
    );
    assert_eq!(
        &fmt_buf[..used],
        b"!! KERNEL PANIC: MemoryDb mismatch at main.rs:470\n"
    );
    boot_refusal::message(
        &fmt_buf[..used],
        false,
        |b| panic_serial.push(b),
        |_| false,
    );
    let painted_under_contention = refusal::try_paint_fatal(
        &busy_admission,
        &held_lock,
        ksp,
        Some(desc),
        None,
        || 0,
        || (),
        |()| {},
        &fmt_buf[..used],
        |_, _| panic!("busy framebuffer lock must skip painting"),
    );
    assert!(!painted_under_contention);
    assert_eq!(
        panic_serial,
        b"!! KERNEL PANIC: MemoryDb mismatch at main.rs:470\n"
    );
}

#[path = "fallback_present_fixture.rs"]
mod fallback_present_fixture;

#[test]
fn post_exit_refusal_fallback_handoff_waits_for_successful_presentation() {
    fallback_present_fixture::handoff_waits_for_complete_presentation();
}

#[test]
fn post_exit_refusal_fallback_early_context_does_not_consume_notice() {
    fallback_present_fixture::early_context_keeps_latch_and_backing_untouched();
}

#[test]
fn post_exit_refusal_fallback_border_waits_for_a_complete_first_frame() {
    fallback_present_fixture::border_stays_pending_until_a_complete_frame();
}

#[test]
fn begin_clears_the_console_when_no_descriptor_is_present() {
    fallback_present_fixture::begin_clears_the_console_when_no_descriptor_is_present();
}

#[test]
fn begin_clears_the_console_when_viewport_compute_fails() {
    fallback_present_fixture::begin_clears_the_console_when_viewport_compute_fails();
}

#[test]
fn present_returns_when_the_descriptor_is_gone() {
    fallback_present_fixture::present_returns_when_the_descriptor_is_gone();
}

#[test]
fn present_returns_when_the_viewport_is_missing() {
    fallback_present_fixture::present_returns_when_the_viewport_is_missing();
}

#[test]
fn present_returns_when_the_offscreen_buffer_is_missing() {
    fallback_present_fixture::present_returns_when_the_offscreen_buffer_is_missing();
}

#[test]
fn present_returns_when_surface_new_fails() {
    fallback_present_fixture::present_returns_when_surface_new_fails();
}

#[test]
fn present_returns_when_full_frame_render_fails() {
    fallback_present_fixture::present_returns_when_full_frame_render_fails();
}

#[test]
fn present_returns_when_partial_damage_has_no_pixel_rect() {
    fallback_present_fixture::present_returns_when_partial_damage_has_no_pixel_rect();
}

#[test]
fn bsp_interrupt_stack_readiness_requires_both_ist_tops() {
    for (ist1, ist2, ready) in [
        (0, 0, false), (0, 0x4000, false), (0x8000, 0, false),
        (0x8000, 0x4000, true), (u64::MAX, u64::MAX, true),
    ] {
        assert_eq!(boot_policy::interrupt_stacks_ready(ist1, ist2), ready);
    }
}

#[test]
fn bsp_resource_refusals_name_the_failed_boot_dependency() {
    for (reason, expected) in [
        (Refusal::BspIst1, "[BOOT] ERROR: BSP IST1 allocation failed; halting\n"),
        (Refusal::BspIst2, "[BOOT] ERROR: BSP IST2 allocation failed; halting\n"),
        (Refusal::BspTss, "[BOOT] ERROR: BSP TSS unavailable; halting\n"),
        (Refusal::BspCpuSetup, "[BOOT] ERROR: BSP per-CPU setup failed; halting\n"),
        (Refusal::BspStacks, "[BOOT] ERROR: BSP IST1 or IST2 missing; halting\n"),
        (Refusal::ApicMapping, "[BOOT] ERROR: APIC MMIO identity mapping refused; halting\n"),
    ] {
        assert_eq!(reason.message(), expected.as_bytes());
    }
}

#[test]
fn smp_tsc_deadline_expires_across_counter_wrap() {
    for start in [0u64, 1, u64::MAX - 10, u64::MAX - 4, u64::MAX] {
        let deadline = boot_policy::TscDeadline::from_millis(start, 1000, 10).unwrap();
        for elapsed in 0..=12u64 {
            assert_eq!(deadline.expired(start.wrapping_add(elapsed)), elapsed >= 10);
        }
    }
}

#[test]
fn smp_tsc_deadline_preserves_uncalibrated_and_zero_waits() {
    for start in [0u64, u64::MAX] {
        assert!(boot_policy::TscDeadline::from_millis(start, 0, 10).is_none());
        for (hz, ms) in [(1000, 0), (1, 1)] {
            assert!(boot_policy::TscDeadline::from_millis(start, hz, ms).unwrap().expired(start));
        }
        // Keep the previous saturating duration calculation; only the elapsed
        // comparison changes. Even a saturated product expires after a wrap.
        let deadline = boot_policy::TscDeadline::from_millis(start, u64::MAX, 2).unwrap();
        let ticks = u64::MAX / 1000;
        assert!(!deadline.expired(start.wrapping_add(ticks - 1)));
        assert!(deadline.expired(start.wrapping_add(ticks)));
    }
}

#[path = "../../kernel/src/acpi/topology.rs"]
pub(crate) mod topology;

#[test]
fn madt_topology_reservations_refuse_independently_and_success_preserves_records() {
    use topology::Reservation;
    let cpu = [0, 8, 7, 3, 1, 0, 0, 0];
    let io = io_record(0);
    let iso = [2, 10, 0, 9, 23, 0, 0, 0, 0x0f, 0];
    let mut records = Vec::new();
    records.extend_from_slice(&cpu);
    records.extend_from_slice(&io);
    records.extend_from_slice(&iso);
    let bytes = madt(&records);
    let validated = madt_bytes(Some(&bytes)).unwrap();
    let base = madt_lapic_base(validated).unwrap();
    for target in [Reservation::Processors, Reservation::IoApics, Reservation::Overrides] {
        let mut seen = Vec::new();
        let result = topology::parse_records_with_reserve(validated, base, interrupt_override, |kind| {
            seen.push(kind);
            if kind == target { Err(()) } else { Ok(()) }
        });
        assert!(matches!(result, Err(())));
        assert_eq!(seen.last(), Some(&target));
    }
    let info = topology::parse_records_with_reserve(validated, base, interrupt_override, |_| Ok(()))
        .unwrap().unwrap();
    assert_eq!(info.local_apic_addr, 0xfee0_0000);
    assert_eq!((info.processors[0].acpi_processor_uid, info.processors[0].apic_id, info.processors[0].enabled), (7, 3, true));
    assert_eq!((info.io_apics[0].io_apic_id, info.io_apics[0].io_apic_address, info.io_apics[0].interrupt_base), (2, 0xfec0_0000, 0));
    assert_eq!((info.interrupt_overrides[0].bus, info.interrupt_overrides[0].source, info.interrupt_overrides[0].global_vector, info.interrupt_overrides[0].flags), (0, 9, 23, 15));
}


#[test]
fn apic_topology_pins_the_running_bsp_before_firmware_order_and_capacity() {
    let (ids, count, rejected) = boot_policy::apic_topology::<3>(7, [2, 3, 4, 5, 7]);
    assert_eq!(&ids[..count], &[7, 2, 3]);
    assert_eq!(rejected, 2);
    assert!(!ids[1..count].contains(&7), "never INIT the executing BSP");
    let (ids, count, rejected) = boot_policy::apic_topology::<3>(7, []);
    assert_eq!(&ids[..count], &[7], "a missing BSP record cannot remove the BSP");
    assert_eq!(rejected, 0);
}

#[test]
fn apic_topology_rejects_duplicate_broadcast_and_unaddressable_targets() {
    let (ids, count, rejected) =
        boot_policy::apic_topology::<16>(7, [255, 256, u32::MAX, 7, 7, 3, 3, 254]);
    assert_eq!(&ids[..count], &[7, 3, 254]);
    assert_eq!(rejected, 5);
    assert!(ids[1..count].iter().all(|id| *id < 255 && *id != 7));
    let (ids, count, rejected) = boot_policy::apic_topology::<16>(0, 0..32);
    assert_eq!(&ids[..count], &(0..16).collect::<Vec<_>>());
    assert_eq!(rejected, 16, "slots are capped before indexing CpuLocal");
}

#[test]
fn disabled_and_extended_madt_records_never_become_ap_launch_targets() {
    let mut records = vec![0, 8, 0, 7, 0, 0, 0, 0]; // BSP record disabled
    records.extend_from_slice(&[0, 8, 1, 3, 1, 0, 0, 0]); // enabled AP
    records.extend_from_slice(&[0, 8, 2, 4, 0, 0, 0, 0]); // disabled AP
    records.extend_from_slice(&[0, 8, 1, 3, 1, 0, 0, 0]); // duplicate AP
    records.extend_from_slice(&[0, 8, 3, 255, 1, 0, 0, 0]); // broadcast ID
    // Current decoder does not support type-9 x2APIC CPU records. Its 32-bit
    // ID must never be truncated into a valid eight-bit launch destination.
    records.extend_from_slice(&[9, 16, 0, 0, 0, 1, 0, 0, 1, 0, 0, 0, 4, 0, 0, 0]);
    let bytes = routed_madt(&records);
    let valid = madt_bytes(Some(&bytes)).unwrap();
    let base = madt_lapic_base(valid).unwrap();
    let info = topology::parse_records_with_reserve(valid, base, interrupt_override, |_| Ok(()))
        .unwrap().unwrap();
    let (ids, count, rejected) =
        boot_policy::apic_topology::<16>(7, info.processors.iter().map(|p| u32::from(p.apic_id)));
    assert_eq!(&ids[..count], &[7, 3]);
    assert_eq!(rejected, 2);
}

#[test]
fn apic_topology_refuses_zero_slots_and_an_unaddressable_bsp() {
    assert_eq!(boot_policy::apic_topology::<0>(0, [0, 1]), ([], 0, 0));
    for bsp in [255, 256, u32::MAX] {
        let (ids, count, _) = boot_policy::apic_topology::<16>(bsp, [0, 1]);
        assert_eq!(count, 0);
        assert_eq!(ids, [0; 16]);
    }
}

#[test]
fn trampoline_pages_require_full_free_descriptors_without_reserved_overlap() {
    use boot_policy::low_page_available;
    for page in [0x8000, 0x9000] {
        assert!(low_page_available(page, [(0x1000, 0x9f, true)]));
        assert!(low_page_available(page, [(0x8000, 1, true), (0x9000, 1, true)]));
        assert!(!low_page_available(page, []));
        assert!(!low_page_available(page, [(page, 1, false)]));
        assert!(!low_page_available(page, [(page + 1, 1, true)]));
        assert!(!low_page_available(page, [(page - 1, 1, true)]));
        assert!(!low_page_available(page, [(0x1000, 0x9f, true), (page, 1, false)]));
        assert!(!low_page_available(page, [(page, 0, true)]));
    }
    assert!(low_page_available(0x8000, [(0x8000, 1, true)]));
    assert!(!low_page_available(0x9000, [(0x8000, 1, true)]), "both pages must be checked");
}

#[test]
fn trampoline_page_admission_refuses_bad_addresses_and_descriptor_overflow() {
    use boot_policy::low_page_available;
    for page in [0, 0x8001, 0x10_0000, u64::MAX] {
        assert!(!low_page_available(page, [(0, 0x200, true)]));
    }
    for bad in [(u64::MAX - 4095, 2, true), (0, u64::MAX, true)] {
        assert!(!low_page_available(0x8000, [(0x8000, 2, true), bad]));
    }
}

include!(concat!(env!("OUT_DIR"), "/ap_trampoline_bytes.rs"));

// Interpret only the production long-mode entry up to its indirect CALL.
// Patch values and stack bounds are independent inputs. Check the ABI frame
// that the callee may use, not an expected sequence of implementation bytes.
fn trampoline_call_frame(code: &[u8], top: u64, cpu: u64) -> Result<(), &'static str> {
    let mut pc = 0x100;
    let mut rax = 0u64;
    let mut rsp = 0u64;
    let mut rcx = 0u64;
    let mut rdx = 0u64;
    let mut progress = false;
    let entry = 0x1234_5678;
    while pc < code.len() {
        let tail = &code[pc..];
        if tail.starts_with(&[0x48, 0xa1]) || tail.starts_with(&[0x48, 0xb8])
            || tail.starts_with(&[0x48, 0xba]) {
            let value = u64::from_le_bytes(tail.get(2..10).ok_or("truncated imm64")?
                .try_into().unwrap());
            match tail[1] {
                0xa1 => rax = match value {
                    0x8000 => 0x20_0000,
                    0x8008 => top,
                    0x8010 => entry,
                    0x8018 => cpu,
                    _ => return Err("unexpected patch read"),
                },
                0xb8 => rax = value,
                _ => rdx = value,
            }
            pc += 10;
        } else if tail.starts_with(&[0x0f, 0x22, 0xd8]) || tail.starts_with(&[0x48, 0x31, 0xed]) {
            pc += 3; // CR3 load / clear frame pointer
        } else if tail.starts_with(&[0x48, 0x89, 0xc4]) {
            rsp = rax;
            pc += 3;
        } else if tail.starts_with(&[0x48, 0x89, 0xc1]) {
            rcx = rax;
            pc += 3;
        } else if tail.starts_with(&[0x48, 0x89, 0x02]) {
            if rdx != 0x8020 || rax != 1 { return Err("bad progress publication"); }
            progress = true;
            pc += 3;
        } else if tail.starts_with(&[0x48, 0x83, 0xec]) {
            rsp = rsp.checked_sub(*tail.get(3).ok_or("truncated stack reserve")? as u64)
                .ok_or("stack underflow")?;
            pc += 4;
        } else if tail.starts_with(&[0xff, 0xd0]) {
            if rax != entry || rcx != cpu || !progress { return Err("bad entry arguments"); }
            let callee_rsp = rsp.checked_sub(8).ok_or("missing return slot")?;
            if callee_rsp % 16 != 8 { return Err("unaligned call"); }
            // Return address plus four eight-byte home slots all belong to
            // the AP's supplied 64 KiB stack; no write may reach its top.
            if callee_rsp < top - 0x1_0000 || callee_rsp + 40 > top {
                return Err("shadow space outside stack");
            }
            return Ok(());
        } else {
            return Err("unexpected long-mode instruction");
        }
    }
    Err("no AP call")
}

#[test]
fn production_ap_trampoline_keeps_the_uefi_call_frame_inside_each_ap_stack() {
    for cpu in 1..16 {
        for top in [0x20_0000, 0x2000_0000, 0x1_0000_0000] {
            assert_eq!(trampoline_call_frame(&TRAMPOLINE, top, cpu), Ok(()));
        }
    }
}

#[test]
fn an_unreserved_shadow_area_is_rejected_even_with_correct_entry_arguments() {
    let mut broken = TRAMPOLINE;
    // A zero-byte reservation reproduces the original call with RSP=top.
    broken[0x14e] = 0;
    assert_eq!(trampoline_call_frame(&broken, 0x20_0000, 1),
        Err("shadow space outside stack"));
}


#[path = "../../kernel/src/percpu/bringup.rs"]
mod cpu_bringup;

#[test]
fn a_timed_out_ap_cannot_restart_or_reach_any_online_state() {
    use cpu_bringup::{CpuBringup, CpuState};
    let ap = CpuBringup::new();
    assert!(ap.mark_starting());
    ap.mark_launch_failed();
    assert_eq!(ap.state(), CpuState::Failed);
    assert_eq!(ap.state().name(), "failed");
    for _ in 0..4 {
        assert!(!ap.mark_starting());
        assert!(!ap.accept_launch());
        assert!(!ap.claim_online());
        assert!(!ap.mark_parked());
        assert!(!ap.claim_scheduling());
        ap.mark_launch_failed();
        assert_eq!(ap.state(), CpuState::Failed);
        assert!(!ap.is_online());
    }
}

#[test]
fn a_completed_fpu_probe_without_bsp_acceptance_cannot_publish_a_late_ap() {
    use cpu_bringup::{CpuBringup, CpuState};
    let ap = CpuBringup::new();
    assert!(ap.mark_starting());
    // This is also the CPU lifecycle state after fpu::init_ap has already
    // published Compatible: only the BSP may change it to Accepted.
    assert!(!ap.claim_online());
    assert_eq!(ap.state(), CpuState::Starting);
    assert!(!ap.is_online());
    ap.mark_launch_failed(); // BSP patch-progress timeout, not probe timeout
    let mut online = 0;
    let mut arrivals = 0;
    if ap.claim_online() {
        online += 1;
        arrivals += 1;
    }
    assert_eq!((online, arrivals), (0, 0));
    assert_eq!(ap.state(), CpuState::Failed);
}

#[test]
fn bsp_acceptance_is_not_revoked_by_a_stale_cancellation() {
    use cpu_bringup::{CpuBringup, CpuState};
    let ap = CpuBringup::new();
    assert!(ap.mark_starting());
    assert!(ap.accept_launch());
    assert_eq!(ap.state(), CpuState::Accepted);
    assert!(!ap.is_online());
    ap.mark_launch_failed();
    assert_eq!(ap.state(), CpuState::Accepted, "BSP has already counted this AP");
    assert!(ap.finish_launch_wait());
    assert!(ap.claim_online());
    assert!(!ap.claim_online());
    assert!(ap.mark_parked());
}

#[test]
fn accepted_bsp_and_ap_publish_once_and_preserve_park_and_scheduler_states() {
    use cpu_bringup::{CpuBringup, CpuState};
    let cpus = [CpuBringup::new(), CpuBringup::new()];
    let mut online = 0;
    let mut arrivals = 0;
    for cpu in &cpus {
        assert_eq!(cpu.state(), CpuState::Offline);
        assert!(cpu.mark_starting());
        assert!(cpu.accept_launch());
        assert!(!cpu.accept_launch());
        assert!(cpu.claim_online());
        online += 1;
        arrivals += 1;
        assert!(!cpu.claim_online(), "duplicate entries publish nothing");
        assert_eq!(cpu.state(), CpuState::Online);
        assert!(cpu.is_online());
    }
    assert_eq!((online, arrivals), (2, 2));
    assert!(cpus[1].mark_parked());
    assert!(!cpus[1].mark_parked());
    assert_eq!(cpus[1].state(), CpuState::Parked);
    assert!(cpus[1].is_online());
    assert!(cpus[1].claim_scheduling());
    assert!(!cpus[1].claim_scheduling());
    assert_eq!(cpus[1].state(), CpuState::Scheduling);
    assert!(cpus[1].is_online());
    assert!(!cpus[1].mark_starting());
}

#[test]
fn timeout_and_acceptance_share_one_atomic_launch_decision() {
    use cpu_bringup::{CpuBringup, CpuState};
    use std::sync::{Arc, Barrier};
    for _ in 0..16 {
        let ap = Arc::new(CpuBringup::new());
        assert!(ap.mark_starting());
        let start = Arc::new(Barrier::new(2));
        let accept = {
            let ap = Arc::clone(&ap);
            let start = Arc::clone(&start);
            std::thread::spawn(move || { start.wait(); ap.accept_launch() })
        };
        start.wait();
        let ap_continues = ap.finish_launch_wait();
        let bsp_accepted = accept.join().unwrap();
        assert_eq!(ap_continues, bsp_accepted, "both sides must follow one winner");
        assert_eq!(ap.state(), if bsp_accepted { CpuState::Accepted } else { CpuState::Failed });
        assert_eq!(ap.claim_online(), bsp_accepted);
        assert_eq!(ap.is_online(), bsp_accepted);
        let target = 1 + usize::from(bsp_accepted);
        let online = 1 + usize::from(ap.is_online());
        assert_eq!(online, target);
    }
}

#[test]
fn a_late_entry_racing_timeout_keeps_online_and_barrier_counts_zero() {
    use cpu_bringup::{CpuBringup, CpuState};
    use std::sync::{Arc, Barrier, atomic::{AtomicUsize, Ordering}};
    let ap = Arc::new(CpuBringup::new());
    assert!(ap.mark_starting());
    let counts = Arc::new((AtomicUsize::new(0), AtomicUsize::new(0)));
    let start = Arc::new(Barrier::new(2));
    let entry = {
        let ap = Arc::clone(&ap);
        let counts = Arc::clone(&counts);
        let start = Arc::clone(&start);
        std::thread::spawn(move || {
            start.wait();
            for _ in 0..128 {
                if ap.claim_online() {
                    counts.0.fetch_add(1, Ordering::SeqCst);
                    counts.1.fetch_add(1, Ordering::SeqCst);
                }
            }
        })
    };
    start.wait();
    ap.mark_launch_failed();
    entry.join().unwrap();
    assert_eq!(counts.0.load(Ordering::SeqCst), 0);
    assert_eq!(counts.1.load(Ordering::SeqCst), 0);
    assert_eq!(ap.state(), CpuState::Failed);
    assert!(!ap.is_online());
}

#[test]
fn a_stale_cancellation_never_silently_removes_an_already_online_cpu() {
    use cpu_bringup::{CpuBringup, CpuState};
    let ap = CpuBringup::new();
    assert!(ap.mark_starting());
    assert!(ap.accept_launch());
    assert!(ap.claim_online());
    ap.mark_launch_failed();
    assert_eq!(ap.state(), CpuState::Online);
    assert!(ap.is_online());
    assert!(ap.mark_parked());
    ap.mark_launch_failed();
    assert_eq!(ap.state(), CpuState::Parked);
    assert!(ap.claim_scheduling());
    ap.mark_launch_failed();
    assert_eq!(ap.state(), CpuState::Scheduling);
    assert!(ap.is_online());
}

#[test]
fn failing_the_unlaunched_suffix_preserves_the_admitted_cpu_prefix() {
    use cpu_bringup::{CpuBringup, CpuState};
    let cpus = [CpuBringup::new(), CpuBringup::new(), CpuBringup::new(), CpuBringup::new()];
    for cpu in &cpus[..2] {
        assert!(cpu.mark_starting());
        assert!(cpu.accept_launch());
        assert!(cpu.claim_online());
    }
    assert!(cpus[2].mark_starting());
    for cpu in &cpus[2..] { cpu.mark_launch_failed(); }
    assert_eq!(cpus.iter().filter(|cpu| cpu.is_online()).count(), 2);
    for cpu in &cpus[2..] {
        assert_eq!(cpu.state(), CpuState::Failed);
        assert!(!cpu.mark_starting());
        assert!(!cpu.accept_launch());
        assert!(!cpu.claim_online());
    }
}


#[test]
fn acceptance_after_the_timeout_sample_keeps_the_counted_ap_online() {
    use cpu_bringup::{CpuBringup, CpuState};
    let ap = CpuBringup::new();
    assert!(ap.mark_starting());
    // Force MUST-1 exactly: the AP's last decision-wait sample says Starting.
    let wait_saw_a_decision = ap.state() != CpuState::Starting;
    assert!(!wait_saw_a_decision);
    // Before the AP resolves that sampled timeout, the BSP accepts and counts.
    let mut bsp_target = 1; // BSP
    assert!(ap.accept_launch());
    bsp_target += 1;
    // The AP must defer to acceptance, never use the stale sample to fail it.
    let ap_continues = ap.finish_launch_wait();
    assert!(ap_continues);
    assert_eq!(ap.state(), CpuState::Accepted);
    let mut online = 1;
    let mut barrier_arrivals = 1;
    if ap_continues && ap.claim_online() {
        online += 1;
        barrier_arrivals += 1;
    }
    assert_eq!((bsp_target, online, barrier_arrivals), (2, 2, 2));
    assert!(ap.is_online());
    assert!(ap.mark_parked());
    assert_eq!(ap.state(), CpuState::Parked);
}

#[test]
fn timeout_before_acceptance_excludes_the_failed_ap_from_the_bsp_target() {
    use cpu_bringup::{CpuBringup, CpuState};
    let ap = CpuBringup::new();
    assert!(ap.mark_starting());
    assert_eq!(ap.state(), CpuState::Starting);
    // Force the inverse ownership order: the AP cancels before BSP acceptance.
    let ap_continues = ap.finish_launch_wait();
    assert!(!ap_continues);
    assert_eq!(ap.state(), CpuState::Failed);
    let mut bsp_target = 1;
    if ap.accept_launch() { bsp_target += 1; }
    let mut online = 1;
    let mut barrier_arrivals = 1;
    if ap.claim_online() { online += 1; barrier_arrivals += 1; }
    assert_eq!((bsp_target, online, barrier_arrivals), (1, 1, 1));
    assert!(!ap.finish_launch_wait());
    assert!(!ap.mark_starting());
    assert!(!ap.mark_parked());
    assert!(!ap.is_online());
}


#[path = "../../kernel/src/logger_terminal.rs"]
mod logger_terminal;

#[test]
fn terminal_takeover_survives_a_refused_framebuffer_raster() {
    use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use logger_terminal::Admission;
    let owner = AtomicU64::new(2); // AP retains the console through the wait.
    let framebuffer = AtomicBool::new(true); // BSP owns the surface.
    let admission = refusal::RefusalAdmission::new();
    let cr3 = 0x20_0000;
    assert!(admission.arm(cr3, true));
    admission.note_ap_startup(1);
    let desc = framebuffer::FramebufferDescriptor::new(64, 32, 64,
        framebuffer::PixelFormat::Bgr, 0x9000_0000, 64 * 32 * 4);
    let reason: &[u8] = b"EXCEPTION vector=2 (NMI) apic=0x1 -- halting\n";
    let mut serial_fixture = Vec::new();
    // Force the completed bounded wait. Ordinary output declines; only this
    // fatal caller receives takeover permission at the actual shared decision.
    assert!(!logger_terminal::claim_after_timeout(Admission::Ordinary, &owner, 1));
    assert_eq!(owner.load(Ordering::Acquire), 2);
    if logger_terminal::claim_after_timeout(Admission::Fatal, &owner, 1) {
        serial_fixture.extend_from_slice(reason);
    }
    assert_eq!(serial_fixture, reason);
    assert_eq!(owner.load(Ordering::Acquire), 1);
    let painted = refusal::try_paint_fatal(
        &admission, &framebuffer, cr3, Some(desc), Some((2, 0)), || 1,
        || (), |()| {}, reason,
        |_, _| panic!("fault handler must not reenter the held framebuffer"),
    );
    assert!(!painted);
    assert!(framebuffer.load(Ordering::Acquire));
    assert_eq!(serial_fixture, reason);
    assert!(owner.compare_exchange(2, 0, Ordering::Release, Ordering::Relaxed).is_err());
    assert_eq!(owner.load(Ordering::Acquire), 1);
}

#[test]
fn ordinary_console_timeout_preserves_a_competing_owner() {
    use core::sync::atomic::{AtomicU64, Ordering};
    use logger_terminal::Admission;
    let owner = AtomicU64::new(7);
    assert!(!logger_terminal::claim_after_timeout(Admission::Ordinary, &owner, 3));
    assert_eq!(owner.load(Ordering::Acquire), 7);
}

#[test]
fn fatal_console_timeout_keeps_panic_takeover_bounded() {
    use core::sync::atomic::{AtomicU64, Ordering};
    use logger_terminal::Admission;
    let owner = AtomicU64::new(7);
    assert!(logger_terminal::claim_after_timeout(Admission::Fatal, &owner, 3));
    assert_eq!(owner.load(Ordering::Acquire), 3);
}

#[test]
fn ordinary_waiter_cannot_steal_a_live_fatal_owner_or_inherit_admission() {
    use core::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Barrier};
    use logger_terminal::Admission;
    let owner = Arc::new(AtomicU64::new(2));
    let fatal_owns = Arc::new(Barrier::new(2));
    let waiter = {
        let owner = Arc::clone(&owner);
        let fatal_owns = Arc::clone(&fatal_owns);
        std::thread::spawn(move || {
            fatal_owns.wait(); // must time out while fatal CPU 1 owns the console
            let before = owner.load(Ordering::Acquire);
            let stole = logger_terminal::claim_after_timeout(Admission::Ordinary, &owner, 3);
            (before, stole, owner.load(Ordering::Acquire))
        })
    };
    // Force terminal timeout/takeover before allowing the ordinary waiter's
    // timeout decision. This is the review's exact competing-owner boundary.
    let fatal_claimed = logger_terminal::claim_after_timeout(Admission::Fatal, &owner, 1);
    let stale_released = owner.compare_exchange(2, 0, Ordering::Release, Ordering::Relaxed).is_ok();
    fatal_owns.wait();
    // Keep fatal ownership through join, including when a broken helper steals.
    // All assertions happen after join so the regression cannot strand a barrier.
    let waiter_result = waiter.join().unwrap();
    assert!(fatal_claimed);
    assert!(!stale_released);
    assert_eq!(waiter_result, (1, false, 1));
    assert_eq!(owner.load(Ordering::Acquire), 1);
    assert!(owner.compare_exchange(1, 0, Ordering::Release, Ordering::Relaxed).is_ok());
    // After the fatal output completes, ordinary callers get only normal
    // empty-lock acquisition. No surviving flag can authorize later stealing.
    assert!(owner.compare_exchange(0, 3, Ordering::Acquire, Ordering::Relaxed).is_ok());
    assert!(!logger_terminal::claim_after_timeout(Admission::Ordinary, &owner, 4));
    assert_eq!(owner.load(Ordering::Acquire), 3);
}

#[test]
fn ap_halt_reasons_format_distinct_bounded_lines_with_cpu_id() {
    use boot_policy::{format_ap_halt_reason, ApHaltReason, AP_HALT_REASON_CAP};
    let cases = [
        (ApHaltReason::FpuInit, 1u8, &b"fpu init_ap failed"[..]),
        (ApHaltReason::LaunchWait, 2u8, &b"launch wait rejected"[..]),
        (ApHaltReason::ClaimOnline, 3u8, &b"claim_online failed"[..]),
        (ApHaltReason::MarkParked, 4u8, &b"mark_parked failed"[..]),
    ];
    let mut seen = Vec::new();
    for (reason, expected_code, expected_step) in cases {
        assert_eq!(reason.code(), expected_code);
        assert_eq!(ApHaltReason::from_code(expected_code), Some(reason));
        assert_eq!(ApHaltReason::from_code(expected_code | 0x80), Some(reason));
        assert_eq!(reason.step(), expected_step);
        let mut buf = [0u8; AP_HALT_REASON_CAP];
        let line = format_ap_halt_reason(&mut buf, 1, reason);
        let expected = format!(
            "[SMP] AP cpu1: {}; halting\n",
            core::str::from_utf8(expected_step).unwrap()
        );
        assert_eq!(line, expected.as_bytes());
        assert!(line.len() <= AP_HALT_REASON_CAP);
        assert!(!seen.contains(&line.to_vec()), "duplicate AP halt reason");
        seen.push(line.to_vec());
    }
    for invalid in [0u8, 5, 0x7f, 0x80, 0x85, 0xff] {
        assert_eq!(ApHaltReason::from_code(invalid), None);
    }
    for cpu in [0usize, 15, usize::MAX] {
        let mut buf = [0u8; AP_HALT_REASON_CAP];
        let line = format_ap_halt_reason(&mut buf, cpu, ApHaltReason::LaunchWait);
        let expected = format!("[SMP] AP cpu{cpu}: launch wait rejected; halting\n");
        assert_eq!(line, expected.as_bytes());
        assert!(line.len() <= AP_HALT_REASON_CAP);
    }
}

#[test]
fn ap_halt_latch_try_lock_and_bsp_drain_emit_exactly_once() {
    use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier, Mutex};
    use boot_policy::{
        drain_ap_halt_latches, format_ap_halt_reason, ApHaltClaim, ApHaltLatch, ApHaltReason,
        AP_HALT_REASON_CAP,
    };

    struct MockConsoleGuard<'a> {
        owner: &'a AtomicU64,
        active: &'a AtomicUsize,
        token: u64,
    }

    impl Drop for MockConsoleGuard<'_> {
        fn drop(&mut self) {
            self.active.fetch_sub(1, Ordering::SeqCst);
            let _ = self.owner.compare_exchange(
                self.token,
                0,
                Ordering::Release,
                Ordering::Relaxed,
            );
        }
    }

    fn try_acquire<'a>(
        owner: &'a AtomicU64,
        active: &'a AtomicUsize,
        token: u64,
    ) -> Option<MockConsoleGuard<'a>> {
        if owner
            .compare_exchange(0, token, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            let prev = active.fetch_add(1, Ordering::SeqCst);
            let guard = MockConsoleGuard { owner, active, token };
            assert_eq!(prev, 0, "concurrent console writer collision");
            Some(guard)
        } else {
            None
        }
    }

    fn acquire_bounded<'a>(
        owner: &'a AtomicU64,
        active: &'a AtomicUsize,
        token: u64,
        max_spins: u32,
    ) -> Option<MockConsoleGuard<'a>> {
        for _ in 0..max_spins {
            if let Some(guard) = try_acquire(owner, active, token) {
                return Some(guard);
            }
            std::thread::yield_now();
        }
        None
    }

    fn drain_with_bounded_lock(
        latches: &[ApHaltLatch],
        owner: &AtomicU64,
        active: &AtomicUsize,
        token: u64,
        max_spins: u32,
        mut push: impl FnMut(&[u8]),
    ) {
        drain_ap_halt_latches(latches, |claim: ApHaltClaim<'_>| {
            let Some(_guard) = acquire_bounded(owner, active, token, max_spins) else {
                return false;
            };
            let mut buf = [0u8; AP_HALT_REASON_CAP];
            let len = claim.claim_and_format(&mut buf);
            if len > 0 {
                push(&buf[..len]);
            }
            true
        });
    }

    // 1. Uncontended AP try-lock: AP claims under console lock and prints once;
    //    subsequent BSP drains emit nothing.
    let latches: [ApHaltLatch; 5] = [const { ApHaltLatch::new() }; 5];
    let console = AtomicU64::new(0);
    let active = AtomicUsize::new(0);
    let mut lines: Vec<Vec<u8>> = Vec::new();
    assert!(latches[1].record(ApHaltReason::FpuInit));
    assert!(latches[1].has_pending());
    {
        let _guard = try_acquire(&console, &active, 0x1001).expect("console free");
        let mut buf = [0u8; AP_HALT_REASON_CAP];
        let len = latches[1].claim_and_format(&mut buf, 1);
        assert!(len > 0);
        lines.push(buf[..len].to_vec());
    }
    assert!(!latches[1].has_pending());
    drain_with_bounded_lock(&latches, &console, &active, 0xB500, 4, |b| lines.push(b.to_vec()));
    assert_eq!(lines, vec![b"[SMP] AP cpu1: fpu init_ap failed; halting\n".to_vec()]);

    // 2. Contended AP try-lock + bounded BSP refusal: both leave the latch
    //    pending (printed bit stays clear) until a later BSP drain acquires the
    //    console lock, then emits once and subsequent drains are no-ops.
    console.store(0xDEAD, Ordering::Release);
    assert!(latches[2].record(ApHaltReason::LaunchWait));
    assert!(try_acquire(&console, &active, 0x1002).is_none());
    assert!(latches[2].has_pending());
    drain_with_bounded_lock(&latches, &console, &active, 0xB500, 4, |b| lines.push(b.to_vec()));
    assert!(
        latches[2].has_pending(),
        "refused/timed-out BSP console acquisition must leave latch pending for retry"
    );
    assert_eq!(lines.len(), 1);
    console.store(0, Ordering::Release);
    drain_with_bounded_lock(&latches, &console, &active, 0xB500, 4, |b| lines.push(b.to_vec()));
    drain_with_bounded_lock(&latches, &console, &active, 0xB500, 4, |b| lines.push(b.to_vec()));
    assert!(!latches[2].has_pending());
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[1].as_slice(), &b"[SMP] AP cpu2: launch wait rejected; halting\n"[..]);

    // 3. Duplicate AP re-entry never overwrites the first reason or re-arms
    //    an already-printed slot.
    let mut buf = [0u8; AP_HALT_REASON_CAP];
    assert!(!latches[1].record(ApHaltReason::ClaimOnline));
    assert!(!latches[1].has_pending());
    assert_eq!(latches[1].claim_and_format(&mut buf, 1), 0);
    assert!(latches[3].record(ApHaltReason::ClaimOnline));
    assert!(!latches[3].record(ApHaltReason::MarkParked));
    drain_with_bounded_lock(&latches, &console, &active, 0xB500, 4, |b| lines.push(b.to_vec()));
    assert_eq!(lines.len(), 3);
    assert_eq!(lines[2].as_slice(), &b"[SMP] AP cpu3: claim_online failed; halting\n"[..]);

    // 4. Late AP publication after both SMP-summary and pre-desktop drains have
    //    already completed, with the AP try-lock refused by ongoing BSP output:
    //    the post-desktop periodic BSP drain reports it once.
    drain_with_bounded_lock(&latches, &console, &active, 0xB500, 4, |b| lines.push(b.to_vec()));
    assert_eq!(lines.len(), 3);
    console.store(0xB500, Ordering::Release);
    assert!(latches[4].record(ApHaltReason::MarkParked));
    assert!(try_acquire(&console, &active, 0x1004).is_none());
    assert!(latches[4].has_pending());
    console.store(0, Ordering::Release);
    drain_with_bounded_lock(&latches, &console, &active, 0xB500, 4, |b| lines.push(b.to_vec()));
    drain_with_bounded_lock(&latches, &console, &active, 0xB500, 4, |b| lines.push(b.to_vec()));
    assert!(!latches[4].has_pending());
    assert_eq!(lines.len(), 4);
    assert_eq!(lines[3].as_slice(), &b"[SMP] AP cpu4: mark_parked failed; halting\n"[..]);

    // 5. Concurrent AP try-lock vs BSP locked banner + bounded drains across
    //    15 AP slots: panic-safe RAII release, bounded waits, zero lock
    //    collisions/splices, and every AP reason prints exactly once.
    let reasons = [
        ApHaltReason::FpuInit,
        ApHaltReason::LaunchWait,
        ApHaltReason::ClaimOnline,
        ApHaltReason::MarkParked,
    ];
    for _round in 0..16 {
        let shared_latches: Arc<[ApHaltLatch; 16]> =
            Arc::new([const { ApHaltLatch::new() }; 16]);
        let owner = Arc::new(AtomicU64::new(0));
        let active_writers = Arc::new(AtomicUsize::new(0));
        let log: Arc<Mutex<Vec<Vec<u8>>>> = Arc::new(Mutex::new(Vec::new()));
        let start = Arc::new(Barrier::new(2));

        let ap_latches = Arc::clone(&shared_latches);
        let ap_owner = Arc::clone(&owner);
        let ap_active = Arc::clone(&active_writers);
        let ap_log = Arc::clone(&log);
        let ap_start = Arc::clone(&start);
        let ap_thread = std::thread::spawn(move || {
            ap_start.wait();
            for cpu in 1..16usize {
                let reason = reasons[(cpu - 1) % reasons.len()];
                let _ = ap_latches[cpu].record(reason);
                if !ap_latches[cpu].has_pending() {
                    continue;
                }
                let token = 0x1000 + cpu as u64;
                if let Some(_guard) = try_acquire(&ap_owner, &ap_active, token) {
                    let mut local = [0u8; AP_HALT_REASON_CAP];
                    let n = ap_latches[cpu].claim_and_format(&mut local, cpu);
                    if n > 0 {
                        ap_log.lock().unwrap().push(local[..n].to_vec());
                    }
                }
            }
        });

        start.wait();
        let mut banner_emitted = false;
        if let Some(_guard) = acquire_bounded(&owner, &active_writers, 1, 64) {
            log.lock().unwrap().push(b"[TEST:PASS] smp cpus=1\n".to_vec());
            banner_emitted = true;
        }
        drain_with_bounded_lock(&shared_latches[..], &owner, &active_writers, 1, 4, |bytes| {
            log.lock().unwrap().push(bytes.to_vec());
        });
        ap_thread.join().unwrap();
        if !banner_emitted {
            let _guard = try_acquire(&owner, &active_writers, 1)
                .expect("console lock must be free after AP worker exits");
            log.lock().unwrap().push(b"[TEST:PASS] smp cpus=1\n".to_vec());
        }
        drain_with_bounded_lock(&shared_latches[..], &owner, &active_writers, 1, 1, |bytes| {
            log.lock().unwrap().push(bytes.to_vec());
        });

        assert_eq!(owner.load(Ordering::Acquire), 0);
        assert_eq!(active_writers.load(Ordering::Acquire), 0);
        let recorded = log.lock().unwrap();
        assert_eq!(recorded.len(), 16, "1 BSP banner + 15 AP reasons");
        assert_eq!(
            recorded
                .iter()
                .filter(|l| l.as_slice() == &b"[TEST:PASS] smp cpus=1\n"[..])
                .count(),
            1
        );
        for cpu in 1..16usize {
            assert!(!shared_latches[cpu].has_pending());
            let mut expect_buf = [0u8; AP_HALT_REASON_CAP];
            let expected = format_ap_halt_reason(
                &mut expect_buf,
                cpu,
                reasons[(cpu - 1) % reasons.len()],
            );
            let count = recorded.iter().filter(|l| l.as_slice() == expected).count();
            assert_eq!(count, 1, "cpu{cpu} must print exactly once");
        }
    }
}
