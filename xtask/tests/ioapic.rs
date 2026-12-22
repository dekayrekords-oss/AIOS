//! Compile the actual driver; only firmware data and logging are host shims.
#[path = "../../kernel/src/arch/x86_64/ioapic.rs"]
pub mod ioapic;

pub mod acpi {
    pub struct InterruptOverride {
        pub bus: u8,
        pub source: u8,
        pub global_vector: u32,
        pub flags: u16,
    }
}

#[macro_export]
macro_rules! kprintln {
    ($($arg:tt)*) => {{ let _ = format_args!($($arg)*); }};
}

use std::cell::RefCell;

#[test]
fn mask_all_includes_the_final_pin_and_preserves_other_bits() {
    for max_index in [0u32, 1, 23, 119] {
        let mut original = [0u32; 0x100];
        for index in 0..=max_index {
            original[(0x10 + 2 * index) as usize] = 0x8000_0020 | index;
        }
        let registers = RefCell::new(original);
        let reads = RefCell::new(Vec::new());
        let writes = RefCell::new(Vec::new());
        let count = ioapic::mask_all_with(
            |reg| {
                assert!(reg <= 0xff, "read selector exceeds eight bits");
                reads.borrow_mut().push(reg);
                if reg == 1 {
                    (max_index << 16) | 0x11
                } else {
                    registers.borrow()[reg as usize]
                }
            },
            |reg, value| {
                assert!(reg <= 0xff, "write selector exceeds eight bits");
                registers.borrow_mut()[reg as usize] = value;
                writes.borrow_mut().push((reg, value));
            },
        ).unwrap();
        assert_eq!(count, max_index + 1);
        assert_eq!(writes.borrow().len(), count as usize);
        assert_eq!(reads.borrow().len(), count as usize + 1);
        assert_eq!(reads.borrow()[0], 1);
        for (index, &(reg, value)) in writes.borrow().iter().enumerate() {
            let expected_reg = 0x10 + 2 * index as u32;
            assert_eq!(reg, expected_reg);
            assert_eq!(reads.borrow()[index + 1], expected_reg);
            assert_eq!(value, original[reg as usize] | (1 << 16));
        }
        assert_eq!(writes.borrow().last().unwrap().0, 0x10 + 2 * max_index);
        if max_index == 119 {
            assert_eq!(writes.borrow().last().unwrap().0, 0xfe);
        }
        // No register beyond the reported final pin or any high half written.
        assert_eq!(*registers.borrow(), {
            let mut expected = original;
            for index in 0..=max_index {
                expected[(0x10 + 2 * index) as usize] |= 1 << 16;
            }
            expected
        });
    }
}

#[test]
fn all_ones_version_refuses_before_redirection_access() {
    let reads = RefCell::new(Vec::new());
    let writes = RefCell::new(Vec::new());
    let result = ioapic::mask_all_with(
        |reg| { reads.borrow_mut().push(reg); u32::MAX },
        |reg, value| writes.borrow_mut().push((reg, value)),
    );
    assert_eq!(result, Err(&b"[BOOT] ERROR: I/O APIC version read is all ones; halting\n"[..]));
    assert_eq!(&*reads.borrow(), &[1]);
    assert!(writes.borrow().is_empty());
}

#[test]
fn unaddressable_pin_index_refuses_before_redirection_access() {
    for max_index in [120u32, 121, 255] {
        let reads = RefCell::new(Vec::new());
        let writes = RefCell::new(Vec::new());
        let result = ioapic::mask_all_with(
            |reg| {
                assert!(reg <= 0xff, "read selector exceeds eight bits");
                reads.borrow_mut().push(reg);
                (max_index << 16) | 0x11
            },
            |reg, value| {
                assert!(reg <= 0xff, "write selector exceeds eight bits");
                writes.borrow_mut().push((reg, value));
            },
        );
        assert_eq!(result, Err(&b"[BOOT] ERROR: I/O APIC redirection index exceeds selector range; halting\n"[..]));
        assert_eq!(&*reads.borrow(), &[1]);
        assert!(writes.borrow().is_empty());
    }
}


// Compile the exact production admission policy without the IRQ driver or MSRs.
#[path = "../../kernel/src/arch/x86_64/apic_handoff.rs"]
mod apic_handoff;

#[test]
fn xapic_handoff_accepts_disabled_and_enabled_legacy_modes() {
    for address in [0, 0xfee0_0000, 0x0000_abcd_fee0_0000u64] {
        for flags in [0, 1 << 8, 1 << 11, (1 << 8) | (1 << 11)] {
            assert_eq!(apic_handoff::xapic_handoff(address | flags), Ok(()));
        }
    }
}

#[test]
fn x2apic_handoff_is_refused_even_without_global_enable() {
    let reason = &b"[BOOT] ERROR: x2APIC firmware handoff unsupported; xAPIC MMIO unavailable; halting\n"[..];
    for address in [0, 0xfee0_0000, 0x0000_abcd_fee0_0000u64] {
        for flags in [0, 1 << 8, 1 << 11, (1 << 8) | (1 << 11)] {
            assert_eq!(
                apic_handoff::xapic_handoff(address | flags | (1 << 10)),
                Err(reason),
            );
        }
    }
}

#[test]
fn xapic_handoff_distinguishes_bit_ten_from_every_other_bit() {
    for bit in 0..64 {
        let result = apic_handoff::xapic_handoff(1u64 << bit);
        assert_eq!(result.is_err(), bit == 10, "bit {bit}");
    }
    assert!(apic_handoff::xapic_handoff(u64::MAX & !(1 << 10)).is_ok());
    assert!(apic_handoff::xapic_handoff(u64::MAX).is_err());
}

#[test]
fn x2apic_refusal_precedes_lapic_mmio_and_mode_writes() {
    // These are top-level, non-generic functions whose closing braces begin
    // at column zero. Keep the raw source so quoted text is not truncated.
    fn body<'a>(source: &'a str, name: &str) -> &'a str {
        let needle = format!("fn {name}(");
        source.split_once(needle.as_str()).expect("function exists").1
            .split_once("\n}").expect("function closes").0
    }
    fn before(source: &str, first: &str, second: &str) {
        assert!(source.find(first).expect(first) < source.find(second).expect(second));
    }
    let source = include_str!("../../kernel/src/arch/x86_64/apic.rs");
    let address = body(source, "lapic_addr");
    before(address,
        "require_xapic(rdmsr(IA32_APIC_BASE_MSR));",
        "LAPIC_BASE.load(Ordering::SeqCst)");
    assert!(body(source, "lapic_read").contains("mmio_read_u32(lapic_addr(offset))"));
    assert!(body(source, "lapic_write").contains("mmio_write_u32(lapic_addr(offset), val)"));
    // The only raw MMIO invocations must stay in these guarded wrappers.
    assert_eq!(source.matches("mmio_read_u32(").count(), 2);
    assert_eq!(source.matches("mmio_write_u32(").count(), 2);
    let enable = body(source, "enable");
    before(enable, "let base = rdmsr(IA32_APIC_BASE_MSR);", "require_xapic(base);");
    before(enable, "require_xapic(base);", "wrmsr(IA32_APIC_BASE_MSR, new_val);");
    before(enable, "require_xapic(base);",
        "let new_val = apic_handoff::xapic_enable_value(base);");
    before(enable, "let new_val = apic_handoff::xapic_enable_value(base);",
        "wrmsr(IA32_APIC_BASE_MSR, new_val);");
    let refusal = body(source, "require_xapic");
    before(refusal, "if let Err(message) = apic_handoff::xapic_handoff(apic_base)",
        "asm!(\"cli\"");
    before(refusal, "asm!(\"cli\"", "super::serial::write_byte_raw_bounded(byte)");
    before(refusal, "super::serial::write_byte_raw_bounded(byte)", "loop {");
    before(refusal, "loop {", "asm!(\"hlt\"");
    assert!(refusal.contains("if !super::serial::write_byte_raw_bounded(byte) {"));
    assert!(refusal.contains("break;"));
    for forbidden in ["info!", "kprintln!", "format!", "lapic_read(", "lapic_write(", "wrmsr(", "serial::write_byte("] {
        assert!(!refusal.contains(forbidden), "refusal must not use {forbidden}");
    }

    // Pin every local function on the raw refusal's output call graph. Exact
    // bodies prevent a logger/notice/witness call hiding in a helper.
    fn compact(source: &str) -> String {
        source.chars().filter(|c| !c.is_whitespace()).collect()
    }
    let serial = include_str!("../../kernel/src/arch/x86_64/serial.rs");
    assert_eq!(compact(body(serial, "write_byte_raw_bounded")), compact(r#"
        byte: u8) -> bool {
            for _ in 0..TX_SPINS {
                if in_u8(LSR) & LSR_THRE != 0 {
                    out_u8(THR, byte);
                    return true;
                }
                core::hint::spin_loop();
            }
            false
    "#));
    assert_eq!(compact(body(serial, "in_u8")), compact(r#"
        port: u16) -> u8 {
            let v: u8;
            unsafe {
                asm!("in al, dx", out("al") v, in("dx") port,
                    options(nomem, nostack, preserves_flags));
            }
            v
    "#));
    assert_eq!(compact(body(serial, "out_u8")), compact(r#"
        port: u16, val: u8) {
            unsafe {
                asm!("out dx, al", in("dx") port, in("al") val,
                    options(nomem, nostack, preserves_flags));
            }
    "#));
    for constant in [
        "const COM1: u16 = 0x3F8;", "const THR: u16 = COM1;",
        "const LSR: u16 = COM1 + 5;", "const LSR_THRE: u8 = 0x20;",
        "const TX_SPINS: u32 = 100_000;",
    ] {
        assert!(serial.contains(constant), "raw UART contract changed: {constant}");
    }
}

#[test]
fn xapic_enable_value_preserves_bsp_and_complete_base_address() {
    // Independent expected words pin BSP vs AP, already enabled vs disabled,
    // a relocated low page, and high address bits discarded by the old mask.
    for (readback, expected) in [
        (0xfee0_0000u64, 0xfee0_0800u64),
        (0xfee0_0100, 0xfee0_0900),
        (0xfee0_0800, 0xfee0_0800),
        (0xfee0_0900, 0xfee0_0900),
        (0xfee1_2000, 0xfee1_2800),
        (0xfee1_2100, 0xfee1_2900),
        (0x0008_0000_fee1_2100, 0x0008_0000_fee1_2900),
    ] {
        assert_eq!(apic_handoff::xapic_handoff(readback), Ok(()));
        let value = apic_handoff::xapic_enable_value(readback);
        assert_eq!(value, expected, "readback {readback:#x}");
        assert_eq!(value & 0x100, readback & 0x100, "BSP/BSC changed");
        assert_eq!(value & 0x400, 0, "EXTD must remain clear after admission");
    }
}

#[test]
fn xapic_enable_value_changes_only_bit_eleven_and_is_idempotent() {
    // Synthetic words exercise the read/modify/write bit property, not the
    // hardware validity of every address/reserved-bit pattern on every CPU.
    for bit in (0..64).filter(|&bit| bit != 10) {
        for readback in [1u64 << bit, (1u64 << bit) | 0x100 | 0x800] {
            assert_eq!(apic_handoff::xapic_handoff(readback), Ok(()));
            let value = apic_handoff::xapic_enable_value(readback);
            assert_eq!(value & 0x800, 0x800);
            assert_eq!(value & !0x800, readback & !0x800);
            assert_eq!(value ^ readback, if readback & 0x800 == 0 { 0x800 } else { 0 });
            assert_eq!(apic_handoff::xapic_enable_value(value), value);
        }
    }
}

#[test]
fn timer_arm_snapshot_guards_raw_apic_base_read() {
    // Top-level fn whose closing brace is at column zero. Use the full
    // signature so the return type's `TimerArm {` cannot be mistaken for the
    // struct literal inside the body.
    fn body<'a>(source: &'a str, signature: &str) -> &'a str {
        source.split_once(signature).expect("function exists").1
            .split_once("\n}").expect("function closes").0
    }
    fn before(source: &str, first: &str, second: &str) {
        assert!(source.find(first).expect(first) < source.find(second).expect(second));
    }

    let source = include_str!("../../kernel/src/arch/x86_64/apic.rs");
    let snapshot = body(source, "fn timer_arm_snapshot() -> TimerArm {");
    // The raw MSR value is hoisted to a local, admitted explicitly, and only
    // then stored in the snapshot: no dependence on sibling field order.
    before(snapshot, "let apic_base_msr = rdmsr(IA32_APIC_BASE_MSR);",
        "require_xapic(apic_base_msr);");
    before(snapshot, "require_xapic(apic_base_msr);", "TimerArm {");
    assert!(snapshot.contains("apic_base_msr,"), "field must use the admitted local");
    assert!(!snapshot.contains("apic_base_msr: rdmsr("),
        "a raw read must not re-enter the struct literal");
    assert_eq!(snapshot.matches("rdmsr(IA32_APIC_BASE_MSR)").count(), 1);
    // The policy that this explicit call invokes is the one exercised here.
    let reason = &b"[BOOT] ERROR: x2APIC firmware handoff unsupported; xAPIC MMIO unavailable; halting\n"[..];
    assert_eq!(apic_handoff::xapic_handoff((1u64 << 10) | (1 << 11)), Err(reason));
    assert_eq!(apic_handoff::xapic_handoff(1u64 << 11), Ok(()));
}

#[test]
fn acceptance_banner_refuses_x2apic_before_pass() {
    let source = include_str!("../../kernel/src/arch/x86_64/smp.rs");
    let call = "apic::require_xapic(arm.apic_base_msr);";
    let banner = "[TEST:PASS] smp cpus=";
    let call_pos = source.find(call).expect("banner checks the snapshot MSR");
    let banner_pos = source.find(banner).expect("acceptance banner exists");
    assert!(call_pos < banner_pos, "xAPIC refusal must precede the PASS banner");
    assert_eq!(source.matches(call).count(), 1);
    assert_eq!(source.matches(banner).count(), 1);
    let arm_pos = source.find("let arm = apic::timer_arm_snapshot();")
        .expect("snapshot is taken before the check");
    assert!(arm_pos < call_pos, "the guarded value must be the snapshot just taken");
    assert_eq!(source[arm_pos..call_pos].matches("timer_arm_snapshot(").count(), 1,
        "no second snapshot may intervene before the check");
    // The banner still prints bit 10 from that same snapshot, so the refusal
    // and the evidence cannot drift to different MSR readbacks.
    assert!(source[banner_pos..].contains("(arm.apic_base_msr >> 10) & 1"));
    // The banner uses the same public refusal as enable() and lapic_addr().
    let apic = include_str!("../../kernel/src/arch/x86_64/apic.rs");
    assert!(apic.contains("pub fn require_xapic(apic_base: u64)"));
    let reason = &b"[BOOT] ERROR: x2APIC firmware handoff unsupported; xAPIC MMIO unavailable; halting\n"[..];
    assert_eq!(apic_handoff::xapic_handoff((1u64 << 10) | (1 << 11)), Err(reason));
    assert_eq!(apic_handoff::xapic_handoff(1u64 << 11), Ok(()));
}


#[test]
fn redirection_targets_running_bsp_and_preserves_mask_and_overrides() {
    for destination in [0u8, 42, 254] {
        let mut writes = Vec::new();
        ioapic::route_redirection_with(12, 0, 0x43, Some(0b1111), destination,
                                       |reg, value| writes.push((reg, value)));
        assert_eq!(writes, [(0x28, 0x43 | (1 << 16) | (1 << 15) | (1 << 13)),
                            (0x29, u32::from(destination) << 24)]);
        writes.clear();
        ioapic::route_redirection_with(4, 8, 0x41, None, destination,
                                       |reg, value| writes.push((reg, value)));
        assert!(writes.is_empty());
        ioapic::route_redirection_with(9, 8, 0x41, None, destination,
                                       |reg, value| writes.push((reg, value)));
        assert_eq!(writes, [(0x12, 0x41 | (1 << 16)),
                            (0x13, u32::from(destination) << 24)]);
    }
}

#[test]
fn smp_records_admitted_bsp_before_ioapic_routes() {
    let smp = include_str!("../../kernel/src/arch/x86_64/smp.rs");
    let admitted = smp.find("if apic_count == 0").expect("topology admission");
    let set = smp.find("ioapic::set_bsp_apic_id(bsp_id as u8)").expect("BSP destination");
    let init = smp.find("ioapic::init(io.io_apic_address as u64, io.interrupt_base)")
        .expect("I/O APIC init");
    let route = smp.find("ioapic::route_redirection(gsi, ioapic::IOAPIC_TEST_VECTOR)")
        .expect("test route");
    assert!(admitted < set && set < init && init < route);
}
