//! Compile the actual driver; only firmware data and logging are host shims.
extern crate alloc;

#[path = "../../kernel/src/arch/x86_64/ioapic.rs"]
pub mod ioapic;

#[path = "../../kernel/src/acpi/topology.rs"]
pub mod acpi;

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
    let probe = include_str!("../../kernel/src/arch/x86_64/serial_probe.rs");

    // Probe before configuring UART regs; only ABSENT skips TX (UNPROBED keeps B74 path).
    assert_eq!(compact(body(serial, "init")), compact(r#") {
        let present = serial_probe::probe_present(|p| in_u8(p), |p, v| out_u8(p, v), COM1);
        if !present {
            SERIAL_PORT.store(serial_probe::PORT_ABSENT, Ordering::Relaxed);
            TX_LAST_LSR.store(serial_probe::LSR_FLOATING, Ordering::Relaxed);
            return;
        }
        out_u8(IER, 0x00); // No interrupts.
        out_u8(LCR, 0x80); // Enable divisor latch (DLAB).
        out_u8(THR, 0x01); // Divisor low: 115200 baud.
        out_u8(IER, 0x00); // Divisor high: 0.
        out_u8(LCR, 0x03); // 8N1.
        out_u8(FCR, 0xC7); // Enable + clear FIFO, 14-byte threshold.
        out_u8(MCR, 0x0B); // IRQs enabled, RTS/DSR set.
        SERIAL_PORT.store(serial_probe::PORT_PRESENT, Ordering::Relaxed);
    "#));

    assert_eq!(compact(body(serial, "write_byte_raw_bounded")), compact(r#"byte: u8) -> bool {
        let state = SERIAL_PORT.load(Ordering::Relaxed);
        if serial_probe::port_absent(state) {
            return false;
        }
        for _ in 0..TX_SPINS {
            let lsr = in_u8(LSR);
            if serial_probe::lsr_tx_ready(lsr, state) {
                out_u8(THR, byte);
                return true;
            }
            core::hint::spin_loop();
        }
        false
    "#));
    assert_eq!(compact(body(serial, "record_absent_loss")), compact(r#") {
        if serial_probe::absent_loss_opens_episode(TX_STUCK.swap(true, Ordering::Relaxed)) {
            TX_EPISODES.fetch_add(1, Ordering::Relaxed);
        }
        TX_LAST_LSR.store(serial_probe::LSR_FLOATING, Ordering::Relaxed);
        TX_CHARS.fetch_add(1, Ordering::Relaxed);
        // No notice: there is no present port to report on, and arming notice would
        // recurse through kprintln -> write_byte while absent.
    "#));
    assert_eq!(compact(body(serial, "write_byte")), compact(r#"byte: u8) {
        if serial_probe::port_absent(SERIAL_PORT.load(Ordering::Relaxed)) {
            record_absent_loss();
            return;
        }
        if !transmitter_ready() {
            record_refusal();
            return;
        }
        write_notice_if_owed();
        out_u8(THR, byte);
        TX_AT_LINE_START.store(byte == b'\n', Ordering::Relaxed);
        // The byte that left. The splice witness is a no-op unless a test armed it,
        // and this runs only while the caller holds the console.
        crate::logger::witness_push(byte);
    "#));
    // Pin the probe helpers the raw/read path delegates to.
    assert_eq!(compact(body(probe, "port_absent")), compact(r#"state: u8) -> bool {
        state == PORT_ABSENT
    "#));
    assert_eq!(compact(body(probe, "lsr_tx_ready")), compact(r#"lsr: u8, state: u8) -> bool {
        match state {
            PORT_ABSENT => false,
            PORT_PRESENT => lsr != LSR_FLOATING && (lsr & LSR_THRE) != 0,
            _ => (lsr & LSR_THRE) != 0, // UNPROBED: exact B74 behavior
        }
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
        "const LSR: u16 = COM1 + 5;", "const TX_SPINS: u32 = 100_000;",
    ] {
        assert!(serial.contains(constant), "raw UART contract changed: {constant}");
    }
    for constant in [
        "pub const LSR_THRE: u8 = 0x20;", "pub const LSR_FLOATING: u8 = 0xFF;",
        "pub const PORT_UNPROBED: u8 = 0;", "pub const PORT_PRESENT: u8 = 1;",
        "pub const PORT_ABSENT: u8 = 2;",
    ] {
        assert!(probe.contains(constant), "raw UART probe contract changed: {constant}");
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

static OVERRIDE_STATE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

struct IoapicStateGuard<'a> {
    _lock: std::sync::MutexGuard<'a, ()>,
}

impl<'a> Drop for IoapicStateGuard<'a> {
    fn drop(&mut self) {
        ioapic::apply_overrides(&[]);
        ioapic::set_bsp_apic_id(0);
    }
}

fn lock_ioapic_state() -> IoapicStateGuard<'static> {
    let lock = OVERRIDE_STATE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    ioapic::apply_overrides(&[]);
    ioapic::set_bsp_apic_id(0);
    IoapicStateGuard { _lock: lock }
}

#[test]
fn refused_override_route_and_unmask_transaction_masks_vector_zero_and_keeps_unrelated_bsp_route() {
    let _guard = lock_ioapic_state();

    for bsp in [42u8, 254u8] {
        ioapic::set_bsp_apic_id(bsp);
        ioapic::apply_overrides(&[
            acpi::InterruptOverride { bus: 0, source: 12, global_vector: 12, flags: 0x05 },
            acpi::InterruptOverride { bus: 0, source: 12, global_vector: 12, flags: 0x0f },
            acpi::InterruptOverride { bus: 0, source: 1, global_vector: 1, flags: 0x0d },
        ]);
        assert!(ioapic::is_override_refused(12));
        assert!(!ioapic::is_override_refused(1));
        assert!(!ioapic::is_override_refused(2));

        let regs = RefCell::new([0u32; 0x100]);
        // Seed GSI 12 with a stale unmasked vector so refusal must actively write
        // masked vector-0 without touching the high word.
        {
            let mut r = regs.borrow_mut();
            r[0x28] = 0x20;
            r[0x29] = 0x99 << 24;
        }

        let mut writes = Vec::new();
        ioapic::route_redirection_using(12, 0, ioapic::PS2_MOUSE_VECTOR, |reg, val| {
            regs.borrow_mut()[reg as usize] = val;
            writes.push((reg, val));
        });
        assert_eq!(writes, [(0x28, 1 << 16)]);
        assert_eq!(
            ioapic::read_redirection_using(12, 0, |reg| regs.borrow()[reg as usize]),
            (1 << 16, 0x99 << 24)
        );

        // Subsequent unmask on the refused pin must neither read nor write any register.
        let mut unmask_reads = Vec::new();
        let mut unmask_writes = Vec::new();
        ioapic::unmask_using(
            12,
            0,
            |reg| {
                unmask_reads.push(reg);
                regs.borrow()[reg as usize]
            },
            |reg, val| {
                regs.borrow_mut()[reg as usize] = val;
                unmask_writes.push((reg, val));
            },
        );
        assert!(unmask_reads.is_empty());
        assert!(unmask_writes.is_empty());
        assert_eq!(regs.borrow()[0x28], 1 << 16);

        // Unrelated overridden pin (GSI 1, active-high level) retains its override
        // flags and BSP destination across masked route and unmask.
        writes.clear();
        ioapic::route_redirection_using(1, 0, ioapic::IOAPIC_TEST_VECTOR, |reg, val| {
            regs.borrow_mut()[reg as usize] = val;
            writes.push((reg, val));
        });
        assert_eq!(
            writes,
            [
                (0x12, u32::from(ioapic::IOAPIC_TEST_VECTOR) | (1 << 16) | (1 << 15)),
                (0x13, u32::from(bsp) << 24),
            ]
        );
        writes.clear();
        ioapic::unmask_using(
            1,
            0,
            |reg| regs.borrow()[reg as usize],
            |reg, val| {
                regs.borrow_mut()[reg as usize] = val;
                writes.push((reg, val));
            },
        );
        assert_eq!(writes, [(0x12, u32::from(ioapic::IOAPIC_TEST_VECTOR) | (1 << 15))]);
        assert_eq!(regs.borrow()[0x13], u32::from(bsp) << 24);

        // Unrelated default pin (GSI 2) retains ISA defaults and BSP destination.
        writes.clear();
        ioapic::route_redirection_using(2, 0, 0x42, |reg, val| {
            regs.borrow_mut()[reg as usize] = val;
            writes.push((reg, val));
        });
        assert_eq!(writes, [(0x14, 0x42 | (1 << 16)), (0x15, u32::from(bsp) << 24)]);
        writes.clear();
        ioapic::unmask_using(
            2,
            0,
            |reg| regs.borrow()[reg as usize],
            |reg, val| {
                regs.borrow_mut()[reg as usize] = val;
                writes.push((reg, val));
            },
        );
        assert_eq!(writes, [(0x14, 0x42)]);
        assert_eq!(regs.borrow()[0x15], u32::from(bsp) << 24);

        // Non-zero base writes the exact relative low register, and out-of-range
        // refused pins (< base or > base + 119) perform zero writes.
        writes.clear();
        ioapic::route_redirection_using(12, 8, ioapic::PS2_MOUSE_VECTOR, |reg, val| {
            writes.push((reg, val));
        });
        assert_eq!(writes, [(0x18, 1 << 16)]);
        writes.clear();
        ioapic::route_redirection_using(12, 16, ioapic::PS2_MOUSE_VECTOR, |reg, val| {
            writes.push((reg, val));
        });
        assert!(writes.is_empty());
    }

    // Out-of-range refused pin above `base + 119` must also perform zero writes.
    ioapic::apply_overrides(&[
        acpi::InterruptOverride { bus: 1, source: 0, global_vector: 120, flags: 0x05 },
        acpi::InterruptOverride { bus: 1, source: 0, global_vector: 120, flags: 0x0f },
    ]);
    assert!(ioapic::is_override_refused(120));
    let mut oob_writes = Vec::new();
    ioapic::route_redirection_using(120, 0, ioapic::PS2_MOUSE_VECTOR, |reg, val| {
        oob_writes.push((reg, val));
    });
    assert!(oob_writes.is_empty());

    // Overflowed low GSI (17th distinct override) takes the same refused branch
    // while stored slots retain their flags and BSP destination.
    ioapic::set_bsp_apic_id(42);
    let mut overflow: Vec<acpi::InterruptOverride> = (20u32..36)
        .map(|gsi| acpi::InterruptOverride { bus: 1, source: 0, global_vector: gsi, flags: 0x0f })
        .collect();
    overflow.push(acpi::InterruptOverride { bus: 0, source: 12, global_vector: 12, flags: 0x05 });
    ioapic::apply_overrides(&overflow);
    assert!(ioapic::is_override_refused(12));
    assert!(!ioapic::is_override_refused(20));

    let mut writes = Vec::new();
    ioapic::route_redirection_using(12, 0, ioapic::PS2_MOUSE_VECTOR, |reg, val| {
        writes.push((reg, val));
    });
    assert_eq!(writes, [(0x28, 1 << 16)]);
    writes.clear();
    ioapic::route_redirection_using(20, 0, ioapic::IOAPIC_TEST_VECTOR, |reg, val| {
        writes.push((reg, val));
    });
    assert_eq!(
        writes,
        [
            (0x38, u32::from(ioapic::IOAPIC_TEST_VECTOR) | (1 << 16) | (1 << 15) | (1 << 13)),
            (0x39, 42u32 << 24),
        ]
    );

    // Confirm production hardware entry points delegate directly to the shared
    // callback transactions with `ioapic_read` / `ioapic_write`.
    let src = include_str!("../../kernel/src/arch/x86_64/ioapic.rs");
    assert!(src.contains("route_redirection_using(global_irq, base, vector, ioapic_write);"));
    assert!(src.contains("read_redirection_using(global_irq, base, ioapic_read)"));
    assert!(src.contains("unmask_using(global_irq, base, ioapic_read, ioapic_write);"));
}

#[test]
fn irq12_admission_fixture_driven_by_real_ioapic_override_refusal_and_unmask_guard() {
    let _guard = lock_ioapic_state();

    struct MiniI8042 {
        mode: u8,
        pending: Option<u8>,
        out: Option<(u8, bool)>,
        mouse_disable_cmds: u32,
    }
    impl MiniI8042 {
        fn new() -> Self {
            Self {
                mode: aios_ps2kbd::MODE_TRANSLATE | aios_ps2kbd::MODE_SYS,
                pending: None,
                out: None,
                mouse_disable_cmds: 0,
            }
        }
        fn read_status(&self) -> u8 {
            match self.out {
                Some((_, true)) => aios_ps2kbd::STATUS_OBF | aios_ps2kbd::STATUS_AUX,
                Some((_, false)) => aios_ps2kbd::STATUS_OBF,
                None => 0,
            }
        }
        fn read_data(&mut self) -> u8 {
            self.out.take().map(|(b, _)| b).unwrap_or(0)
        }
        fn write_cmd(&mut self, cmd: u8) {
            match cmd {
                aios_ps2kbd::CMD_DISABLE_KBD => self.mode |= aios_ps2kbd::MODE_DISABLE_KBD,
                aios_ps2kbd::CMD_ENABLE_KBD => self.mode &= !aios_ps2kbd::MODE_DISABLE_KBD,
                aios_ps2kbd::CMD_DISABLE_MOUSE => self.mode |= aios_ps2kbd::MODE_DISABLE_MOUSE,
                aios_ps2kbd::CMD_ENABLE_MOUSE => self.mode &= !aios_ps2kbd::MODE_DISABLE_MOUSE,
                aios_ps2kbd::CMD_IFACE_TEST => self.out = Some((0x00, false)),
                aios_ps2kbd::CMD_READ_MODE => self.out = Some((self.mode, false)),
                aios_ps2kbd::CMD_WRITE_MODE | aios_ps2kbd::CMD_WRITE_AUX => {
                    self.pending = Some(cmd);
                }
                _ => {}
            }
        }
        fn write_data(&mut self, byte: u8) {
            match self.pending.take() {
                Some(aios_ps2kbd::CMD_WRITE_MODE) => self.mode = byte,
                Some(aios_ps2kbd::CMD_WRITE_AUX) => {
                    if byte == aios_ps2kbd::MOUSE_DISABLE_SCAN {
                        self.mouse_disable_cmds += 1;
                    }
                    self.out = Some((aios_ps2kbd::PS2_ACK, true));
                }
                _ => {
                    if byte == aios_ps2kbd::KBD_ENABLE_SCAN {
                        self.out = Some((aios_ps2kbd::PS2_ACK, false));
                    }
                }
            }
        }
    }

    let decode_iso = |record: &[u8]| -> Option<(u8, u8, u32, u16)> {
        if record.len() < 10 || record[0] != 2 || record[1] as usize != record.len() {
            return None;
        }
        Some((
            record[2],
            record[3],
            u32::from_le_bytes([record[4], record[5], record[6], record[7]]),
            u16::from_le_bytes([record[8], record[9]]),
        ))
    };
    let build_madt = |isos: &[(u8, u32, u16)]| -> Vec<u8> {
        let mut madt = vec![0u8; 44];
        madt[..4].copy_from_slice(b"APIC");
        madt[8] = 1;
        madt[36..40].copy_from_slice(&0xfee0_0000u32.to_le_bytes());
        madt.extend_from_slice(&[1, 12, 2, 0, 0, 0, 0xc0, 0xfe, 0, 0, 0, 0]);
        for &(source, gsi, flags) in isos {
            let mut rec = [2u8, 10, 0, source, 0, 0, 0, 0, 0, 0];
            rec[4..8].copy_from_slice(&gsi.to_le_bytes());
            rec[8..10].copy_from_slice(&flags.to_le_bytes());
            madt.extend_from_slice(&rec);
        }
        let len = madt.len() as u32;
        madt[4..8].copy_from_slice(&len.to_le_bytes());
        madt[9] = 0u8.wrapping_sub(madt.iter().fold(0u8, |s, &b| s.wrapping_add(b)));
        madt
    };

    // 1. Conflicting GSI 12 MADT drives the real kernel ioapic override/route/unmask
    //    path through `bring_up_i8042` without any fake vector-0 shim.
    let conflict_madt = build_madt(&[(12, 12, 0x05), (12, 12, 0x0f), (1, 1, 0x0d)]);
    let info = acpi::parse_records_with_reserve(&conflict_madt, 0xfee0_0000, decode_iso, |_| Ok(()))
        .unwrap()
        .unwrap();
    ioapic::set_bsp_apic_id(42);
    ioapic::apply_overrides(&info.interrupt_overrides);

    let ps2 = RefCell::new(MiniI8042::new());
    let regs = RefCell::new([0u32; 0x100]);
    regs.borrow_mut()[0x28] = 0x20; // stale unmasked vector before bring-up
    let writes = RefCell::new(Vec::<(u32, u32)>::new());
    let unmask_invoked = RefCell::new(0u32);

    let report = aios_ps2kbd::bring_up_i8042(
        64,
        || ps2.borrow().read_status(),
        || ps2.borrow_mut().read_data(),
        |cmd| ps2.borrow_mut().write_cmd(cmd),
        |byte| ps2.borrow_mut().write_data(byte),
        || 0,
        |_| {},
        || {
            let outcome = aios_ps2kbd::verify_masked_irq12_route(
                ioapic::PS2_MOUSE_VECTOR,
                |_| true,
                |vector| {
                    ioapic::route_redirection_using(12, 0, vector, |reg, val| {
                        regs.borrow_mut()[reg as usize] = val;
                        writes.borrow_mut().push((reg, val));
                    });
                },
                || ioapic::read_redirection_using(12, 0, |reg| regs.borrow()[reg as usize]).0,
            );
            let outcome = aios_ps2kbd::classify_irq12_override_policy(
                outcome,
                ioapic::is_override_refused(12),
            );
            aios_ps2kbd::verify_masked_irq12_destination(
                outcome,
                ioapic::bsp_apic_id(),
                || ioapic::read_redirection_using(12, 0, |reg| regs.borrow()[reg as usize]).1,
            )
        },
        || {
            *unmask_invoked.borrow_mut() += 1;
            aios_ps2kbd::unmask_irq12_route(
                ioapic::PS2_MOUSE_VECTOR,
                |vector| {
                    ioapic::route_redirection_using(12, 0, vector, |reg, val| {
                        regs.borrow_mut()[reg as usize] = val;
                        writes.borrow_mut().push((reg, val));
                    });
                },
                || ioapic::read_redirection_using(12, 0, |reg| regs.borrow()[reg as usize]).0,
                || {
                    ioapic::unmask_using(
                        12,
                        0,
                        |reg| regs.borrow()[reg as usize],
                        |reg, val| {
                            regs.borrow_mut()[reg as usize] = val;
                            writes.borrow_mut().push((reg, val));
                        },
                    );
                },
            )
        },
    );
    assert!(report.ready);
    assert!(!report.mouse_ready);
    assert_eq!(report.reason, "ok");
    assert_eq!(report.mouse_reason, aios_ps2kbd::IRQ12_OVERRIDE_CONFLICT);
    assert!(report.controller_isolated);
    assert_eq!(
        report.irq12_state,
        aios_ps2kbd::Irq12RouteState::VerifiedMasked {
            lo: aios_ps2kbd::IOAPIC_REDIR_MASKED
        }
    );
    assert_eq!(ps2.borrow().mouse_disable_cmds, 1);
    assert_eq!(*unmask_invoked.borrow(), 0);
    assert_eq!(*writes.borrow(), [(0x28, aios_ps2kbd::IOAPIC_REDIR_MASKED)]);

    // Even a direct defense-in-depth `unmask_using` call on refused GSI 12 writes nothing.
    writes.borrow_mut().clear();
    ioapic::unmask_using(
        12,
        0,
        |reg| regs.borrow()[reg as usize],
        |reg, val| {
            regs.borrow_mut()[reg as usize] = val;
            writes.borrow_mut().push((reg, val));
        },
    );
    assert!(writes.borrow().is_empty());
    assert_eq!(regs.borrow()[0x28], aios_ps2kbd::IOAPIC_REDIR_MASKED);

    // 2. Positive control: consistent GSI 12 override routes to BSP 42 and unmasks cleanly.
    let ok_madt = build_madt(&[(12, 12, 0x05)]);
    let ok_info = acpi::parse_records_with_reserve(&ok_madt, 0xfee0_0000, decode_iso, |_| Ok(()))
        .unwrap()
        .unwrap();
    ioapic::set_bsp_apic_id(42);
    ioapic::apply_overrides(&ok_info.interrupt_overrides);

    let ok_ps2 = RefCell::new(MiniI8042::new());
    let ok_regs = RefCell::new([0u32; 0x100]);
    let ok_writes = RefCell::new(Vec::<(u32, u32)>::new());

    let ok_report = aios_ps2kbd::bring_up_i8042(
        64,
        || ok_ps2.borrow().read_status(),
        || ok_ps2.borrow_mut().read_data(),
        |cmd| ok_ps2.borrow_mut().write_cmd(cmd),
        |byte| ok_ps2.borrow_mut().write_data(byte),
        || 0,
        |_| {},
        || {
            let outcome = aios_ps2kbd::verify_masked_irq12_route(
                ioapic::PS2_MOUSE_VECTOR,
                |_| true,
                |vector| {
                    ioapic::route_redirection_using(12, 0, vector, |reg, val| {
                        ok_regs.borrow_mut()[reg as usize] = val;
                        ok_writes.borrow_mut().push((reg, val));
                    });
                },
                || ioapic::read_redirection_using(12, 0, |reg| ok_regs.borrow()[reg as usize]).0,
            );
            let outcome = aios_ps2kbd::classify_irq12_override_policy(
                outcome,
                ioapic::is_override_refused(12),
            );
            aios_ps2kbd::verify_masked_irq12_destination(
                outcome,
                ioapic::bsp_apic_id(),
                || ioapic::read_redirection_using(12, 0, |reg| ok_regs.borrow()[reg as usize]).1,
            )
        },
        || {
            aios_ps2kbd::unmask_irq12_route(
                ioapic::PS2_MOUSE_VECTOR,
                |vector| {
                    ioapic::route_redirection_using(12, 0, vector, |reg, val| {
                        ok_regs.borrow_mut()[reg as usize] = val;
                        ok_writes.borrow_mut().push((reg, val));
                    });
                },
                || ioapic::read_redirection_using(12, 0, |reg| ok_regs.borrow()[reg as usize]).0,
                || {
                    ioapic::unmask_using(
                        12,
                        0,
                        |reg| ok_regs.borrow()[reg as usize],
                        |reg, val| {
                            ok_regs.borrow_mut()[reg as usize] = val;
                            ok_writes.borrow_mut().push((reg, val));
                        },
                    );
                },
            )
        },
    );
    assert!(ok_report.ready);
    assert!(ok_report.mouse_ready);
    assert_eq!(ok_report.reason, "ok");
    assert_eq!(ok_report.mouse_reason, "ok");
    assert_eq!(
        ok_report.irq12_state,
        aios_ps2kbd::Irq12RouteState::Active {
            lo: u32::from(ioapic::PS2_MOUSE_VECTOR)
        }
    );
    assert_eq!(
        *ok_writes.borrow(),
        [
            (0x28, u32::from(ioapic::PS2_MOUSE_VECTOR) | aios_ps2kbd::IOAPIC_REDIR_MASKED),
            (0x29, 42u32 << 24),
            (0x28, u32::from(ioapic::PS2_MOUSE_VECTOR)),
        ]
    );
    assert_eq!(ok_regs.borrow()[0x29], 42u32 << 24);
    assert_eq!(ok_ps2.borrow().mouse_disable_cmds, 0);
}

#[test]
fn nonzero_base_route_read_and_unmask_address_relative_redirection_registers() {
    let _guard = lock_ioapic_state();

    // 1. Boot-admitted non-zero base (`base = 1`, allowed by `ioapic_covers_fixed_gsis`
    //    for fixed GSIs 1, 2, 12): GSI 1 -> pin 0 (0x10/0x11), GSI 12 -> pin 11 (0x26/0x27).
    ioapic::set_bsp_apic_id(42);
    ioapic::apply_overrides(&[
        acpi::InterruptOverride { bus: 0, source: 12, global_vector: 12, flags: 0x0f },
    ]);
    assert!(!ioapic::is_override_refused(12));

    let regs = RefCell::new([0u32; 0x100]);
    let mut writes = Vec::new();
    ioapic::route_redirection_using(12, 1, ioapic::PS2_MOUSE_VECTOR, |reg, val| {
        regs.borrow_mut()[reg as usize] = val;
        writes.push((reg, val));
    });
    let expected_lo_masked =
        u32::from(ioapic::PS2_MOUSE_VECTOR) | (1 << 16) | (1 << 15) | (1 << 13);
    assert_eq!(writes, [(0x26, expected_lo_masked), (0x27, 42u32 << 24)]);

    let mut reads = Vec::new();
    let pair = ioapic::read_redirection_using(12, 1, |reg| {
        reads.push(reg);
        regs.borrow()[reg as usize]
    });
    assert_eq!(reads, [0x26, 0x27]);
    assert_eq!(pair, (expected_lo_masked, 42u32 << 24));

    reads.clear();
    writes.clear();
    ioapic::unmask_using(
        12,
        1,
        |reg| {
            reads.push(reg);
            regs.borrow()[reg as usize]
        },
        |reg, val| {
            regs.borrow_mut()[reg as usize] = val;
            writes.push((reg, val));
        },
    );
    let expected_lo_unmasked = expected_lo_masked & !(1 << 16);
    assert_eq!(reads, [0x26, 0x27]);
    assert_eq!(writes, [(0x26, expected_lo_unmasked)]);
    assert_eq!(regs.borrow()[0x26], expected_lo_unmasked);
    assert_eq!(regs.borrow()[0x27], 42u32 << 24);

    // GSI 1 at `base = 1` maps to pin 0 (0x10/0x11), leaving pin 1 (0x12) untouched.
    writes.clear();
    reads.clear();
    ioapic::route_redirection_using(1, 1, ioapic::IOAPIC_TEST_VECTOR, |reg, val| {
        regs.borrow_mut()[reg as usize] = val;
        writes.push((reg, val));
    });
    assert_eq!(
        writes,
        [
            (0x10, u32::from(ioapic::IOAPIC_TEST_VECTOR) | (1 << 16)),
            (0x11, 42u32 << 24),
        ]
    );
    writes.clear();
    ioapic::unmask_using(
        1,
        1,
        |reg| {
            reads.push(reg);
            regs.borrow()[reg as usize]
        },
        |reg, val| {
            regs.borrow_mut()[reg as usize] = val;
            writes.push((reg, val));
        },
    );
    assert_eq!(reads, [0x10, 0x11]);
    assert_eq!(writes, [(0x10, u32::from(ioapic::IOAPIC_TEST_VECTOR))]);
    assert_eq!(regs.borrow()[0x12], 0);

    // 2. Higher non-zero controller base (`base = 8`): GSI 12 -> pin 4 (0x18/0x19),
    //    GSI 24 -> pin 16 (0x30/0x31), and refused GSI 12 stays masked on unmask.
    ioapic::apply_overrides(&[]);
    let regs8 = RefCell::new([0u32; 0x100]);
    for &(gsi, vector, rel_lo, rel_hi) in &[
        (12u32, ioapic::PS2_MOUSE_VECTOR, 0x18u32, 0x19u32),
        (24u32, ioapic::IOAPIC_TEST_VECTOR, 0x30u32, 0x31u32),
    ] {
        writes.clear();
        reads.clear();
        ioapic::route_redirection_using(gsi, 8, vector, |reg, val| {
            regs8.borrow_mut()[reg as usize] = val;
            writes.push((reg, val));
        });
        assert_eq!(
            writes,
            [(rel_lo, u32::from(vector) | (1 << 16)), (rel_hi, 42u32 << 24)]
        );
        writes.clear();
        ioapic::unmask_using(
            gsi,
            8,
            |reg| {
                reads.push(reg);
                regs8.borrow()[reg as usize]
            },
            |reg, val| {
                regs8.borrow_mut()[reg as usize] = val;
                writes.push((reg, val));
            },
        );
        assert_eq!(reads, [rel_lo, rel_hi]);
        assert_eq!(writes, [(rel_lo, u32::from(vector))]);
        assert_eq!(regs8.borrow()[rel_lo as usize], u32::from(vector));
        assert_eq!(regs8.borrow()[rel_hi as usize], 42u32 << 24);
    }

    // Refused override at non-zero base `base = 8`: route masks relative pin 0x18
    // and unmask performs zero reads and zero writes.
    ioapic::apply_overrides(&[
        acpi::InterruptOverride { bus: 0, source: 12, global_vector: 12, flags: 0x05 },
        acpi::InterruptOverride { bus: 0, source: 12, global_vector: 12, flags: 0x0f },
    ]);
    assert!(ioapic::is_override_refused(12));
    writes.clear();
    reads.clear();
    ioapic::route_redirection_using(12, 8, ioapic::PS2_MOUSE_VECTOR, |reg, val| {
        regs8.borrow_mut()[reg as usize] = val;
        writes.push((reg, val));
    });
    assert_eq!(writes, [(0x18, 1 << 16)]);
    writes.clear();
    ioapic::unmask_using(
        12,
        8,
        |reg| {
            reads.push(reg);
            regs8.borrow()[reg as usize]
        },
        |reg, val| {
            regs8.borrow_mut()[reg as usize] = val;
            writes.push((reg, val));
        },
    );
    assert!(reads.is_empty());
    assert!(writes.is_empty());
    assert_eq!(regs8.borrow()[0x18], 1 << 16);
}

#[test]
fn unmask_using_nonzero_base_requires_base_subtraction_and_never_touches_unsubtracted_slot() {
    let _guard = lock_ioapic_state();
    ioapic::set_bsp_apic_id(42);
    ioapic::apply_overrides(&[]);

    // For GSI 12, the un-subtracted (`base = 0`) slot is 0x28/0x29. Pre-seeding it
    // with a distinct masked sentinel ensures dropping base subtraction in
    // `redir_lo_reg_for_base` (or reverting to `IOAPIC_GLOBAL_BASE` == 0) immediately
    // fails both the write-register check and the sentinel-preservation check.
    let sentinel_lo: u32 = 0x55 | (1 << 16);
    let sentinel_hi: u32 = 0x77u32 << 24;

    for &(base, rel_lo, rel_hi) in &[(1u32, 0x26u32, 0x27u32), (8u32, 0x18u32, 0x19u32)] {
        let regs = RefCell::new([0u32; 0x100]);
        {
            let mut r = regs.borrow_mut();
            r[0x28] = sentinel_lo;
            r[0x29] = sentinel_hi;
        }

        ioapic::route_redirection_using(12, base, ioapic::PS2_MOUSE_VECTOR, |reg, val| {
            regs.borrow_mut()[reg as usize] = val;
        });
        assert_eq!(regs.borrow()[rel_lo as usize], u32::from(ioapic::PS2_MOUSE_VECTOR) | (1 << 16));
        assert_eq!(regs.borrow()[0x28], sentinel_lo);

        let mut unmask_reads = Vec::new();
        let mut unmask_writes = Vec::new();
        ioapic::unmask_using(
            12,
            base,
            |reg| {
                unmask_reads.push(reg);
                regs.borrow()[reg as usize]
            },
            |reg, val| {
                regs.borrow_mut()[reg as usize] = val;
                unmask_writes.push((reg, val));
            },
        );

        assert_eq!(unmask_reads, [rel_lo, rel_hi]);
        assert_eq!(unmask_writes, [(rel_lo, u32::from(ioapic::PS2_MOUSE_VECTOR))]);
        assert_eq!(regs.borrow()[rel_lo as usize], u32::from(ioapic::PS2_MOUSE_VECTOR));
        assert_eq!(regs.borrow()[rel_hi as usize], 42u32 << 24);
        assert_eq!(regs.borrow()[0x28], sentinel_lo);
        assert_eq!(regs.borrow()[0x29], sentinel_hi);
    }
}

#[test]
fn out_of_range_gsi_below_base_refuses_route_read_and_unmask_without_touching_pin_zero() {
    let _guard = lock_ioapic_state();
    ioapic::set_bsp_apic_id(42);
    ioapic::apply_overrides(&[]);

    // Pre-seed pin 0 (0x10/0x11) with distinct masked sentinels. Before the fix,
    // `unmask_using` had no `global_irq < base` guard and `redir_lo_reg_for_base`
    // saturated to index 0, writing 0x0000_0000 (unmasked vector 0) to 0x10.
    let pin0_lo: u32 = 0x66 | (1 << 16);
    let pin0_hi: u32 = 0x88u32 << 24;

    for &(gsi, base) in &[(0u32, 1u32), (12u32, 16u32), (0u32, u32::MAX)] {
        let regs = RefCell::new([0u32; 0x100]);
        {
            let mut r = regs.borrow_mut();
            r[0x10] = pin0_lo;
            r[0x11] = pin0_hi;
        }

        let mut writes = Vec::new();
        ioapic::route_redirection_using(gsi, base, ioapic::PS2_MOUSE_VECTOR, |reg, val| {
            regs.borrow_mut()[reg as usize] = val;
            writes.push((reg, val));
        });
        assert!(writes.is_empty());

        ioapic::route_redirection_with(gsi, base, ioapic::PS2_MOUSE_VECTOR, None, 42, |reg, val| {
            regs.borrow_mut()[reg as usize] = val;
            writes.push((reg, val));
        });
        assert!(writes.is_empty());

        let mut reads = Vec::new();
        let pair = ioapic::read_redirection_using(gsi, base, |reg| {
            reads.push(reg);
            regs.borrow()[reg as usize]
        });
        assert!(reads.is_empty());
        assert_eq!(pair, (0, 0));

        ioapic::unmask_using(
            gsi,
            base,
            |reg| {
                reads.push(reg);
                regs.borrow()[reg as usize]
            },
            |reg, val| {
                regs.borrow_mut()[reg as usize] = val;
                writes.push((reg, val));
            },
        );
        assert!(reads.is_empty());
        assert!(writes.is_empty());
        assert_eq!(regs.borrow()[0x10], pin0_lo);
        assert_eq!(regs.borrow()[0x11], pin0_hi);
    }
}

#[test]
fn out_of_range_pin_index_above_119_refuses_route_read_and_unmask_while_index_119_succeeds() {
    let _guard = lock_ioapic_state();
    ioapic::set_bsp_apic_id(42);
    ioapic::apply_overrides(&[]);

    // 1. Exact upper boundary: index 119 (gsi = 127, base = 8 -> 0xfe/0xff) succeeds.
    let regs = RefCell::new([0u32; 0x100]);
    let mut writes = Vec::new();
    ioapic::route_redirection_using(127, 8, ioapic::IOAPIC_TEST_VECTOR, |reg, val| {
        regs.borrow_mut()[reg as usize] = val;
        writes.push((reg, val));
    });
    assert_eq!(
        writes,
        [
            (0xfe, u32::from(ioapic::IOAPIC_TEST_VECTOR) | (1 << 16)),
            (0xff, 42u32 << 24),
        ]
    );
    let mut reads = Vec::new();
    let pair = ioapic::read_redirection_using(127, 8, |reg| {
        reads.push(reg);
        regs.borrow()[reg as usize]
    });
    assert_eq!(reads, [0xfe, 0xff]);
    assert_eq!(pair, (u32::from(ioapic::IOAPIC_TEST_VECTOR) | (1 << 16), 42u32 << 24));

    reads.clear();
    writes.clear();
    ioapic::unmask_using(
        127,
        8,
        |reg| {
            reads.push(reg);
            regs.borrow()[reg as usize]
        },
        |reg, val| {
            regs.borrow_mut()[reg as usize] = val;
            writes.push((reg, val));
        },
    );
    assert_eq!(reads, [0xfe, 0xff]);
    assert_eq!(writes, [(0xfe, u32::from(ioapic::IOAPIC_TEST_VECTOR))]);
    assert_eq!(regs.borrow()[0xfe], u32::from(ioapic::IOAPIC_TEST_VECTOR));
    assert_eq!(regs.borrow()[0xff], 42u32 << 24);

    // 2. First out-of-range index 120 (0x100 overflows 8-bit IOREGSEL) and u32::MAX
    //    must perform zero reads and zero writes across route, read, and unmask.
    for &(gsi, base) in &[(120u32, 0u32), (128u32, 8u32), (u32::MAX, 8u32)] {
        reads.clear();
        writes.clear();
        ioapic::route_redirection_using(gsi, base, ioapic::PS2_MOUSE_VECTOR, |reg, val| {
            writes.push((reg, val));
        });
        assert!(writes.is_empty());

        ioapic::route_redirection_with(gsi, base, ioapic::PS2_MOUSE_VECTOR, None, 42, |reg, val| {
            writes.push((reg, val));
        });
        assert!(writes.is_empty());

        let oob_pair = ioapic::read_redirection_using(gsi, base, |reg| {
            reads.push(reg);
            0x55 | (1 << 16)
        });
        assert!(reads.is_empty());
        assert_eq!(oob_pair, (0, 0));

        ioapic::unmask_using(
            gsi,
            base,
            |reg| {
                reads.push(reg);
                0x55 | (1 << 16)
            },
            |reg, val| {
                writes.push((reg, val));
            },
        );
        assert!(reads.is_empty());
        assert!(writes.is_empty());
    }
}

// The existing ioapic integration target also hosts boot-time driver policy fixtures.
mod bar_retire {
    include!(concat!(env!("OUT_DIR"), "/bar_retire_policy.rs"));
    use self::bar_retire_policy::{
        classify, valid_table, walk_is_trustworthy, Step, TABLE_BYTES,
    };

    const TOP: u64 = 0x10_000;

    // Contiguous RAM cover helper for unit cases that focus on alignment,
    // zero, huge, and upper-bound checks.
    fn contiguous_cover(addr: u64, len: u64) -> bool {
        addr.checked_add(len).map_or(false, |end| end <= TOP)
    }

    // Split-RAM q35 layout: low RAM [0x10_0000..0x8000_0000), unmapped 2..4 GiB
    // MMIO hole [0x8000_0000..0x1_0000_0000), high RAM [0x1_0000_0000..0x1_8000_0000).
    const SPLIT_TOP: u64 = 0x1_8000_0000;
    const LOW_RAM_START: u64 = 0x0010_0000;
    const LOW_RAM_END: u64 = 0x8000_0000;
    const HIGH_RAM_START: u64 = 0x1_0000_0000;
    const HIGH_RAM_END: u64 = SPLIT_TOP;

    fn split_ram_cover(addr: u64, len: u64) -> bool {
        let Some(end) = addr.checked_add(len) else {
            return false;
        };
        (LOW_RAM_START <= addr && end <= LOW_RAM_END)
            || (HIGH_RAM_START <= addr && end <= HIGH_RAM_END)
    }

    #[test]
    fn absent_entries_end_the_walk_without_quarantine() {
        for level in 0..4 {
            assert_eq!(classify(0, level, TOP, &contiguous_cover), Step::Absent);
            assert_eq!(
                classify(0xffff_ffff_ffff_f000, level, TOP, &contiguous_cover),
                Step::Absent
            );
        }
    }

    #[test]
    fn live_pages_keep_valid_table_steps_and_a_present_leaf() {
        for level in 0..3 {
            assert_eq!(
                classify(0x4001, level, TOP, &contiguous_cover),
                Step::Next(0x4000)
            );
        }
        assert_eq!(classify(0x5001, 3, TOP, &contiguous_cover), Step::Leaf);
        // Physical page zero can be a data leaf; it cannot be a table pointer.
        assert_eq!(classify(1, 3, TOP, &contiguous_cover), Step::Leaf);
        assert!(valid_table(0x4000, TOP, &contiguous_cover));
    }

    #[test]
    fn huge_leaves_are_live_and_pml4_huge_is_invalid() {
        assert_eq!(classify(0x81, 0, TOP, &contiguous_cover), Step::Invalid);
        assert_eq!(classify(0x81, 1, TOP, &contiguous_cover), Step::Leaf);
        assert_eq!(classify(0x81, 2, TOP, &contiguous_cover), Step::Leaf);
        // At PT level bit 7 is PAT, not a child-table pointer or huge flag.
        assert_eq!(classify(0x81, 3, TOP, &contiguous_cover), Step::Leaf);
    }

    #[test]
    fn zero_table_addresses_are_invalid_at_every_intermediate_level() {
        assert!(!valid_table(0, TOP, &contiguous_cover));
        for level in 0..3 {
            assert_eq!(classify(1, level, TOP, &contiguous_cover), Step::Invalid);
        }
    }

    #[test]
    fn out_of_ram_and_unaligned_table_addresses_are_invalid() {
        for table in [TOP, TOP + TABLE_BYTES, u64::MAX, u64::MAX - 4095, 1, 0x4001] {
            assert!(!valid_table(table, TOP, &contiguous_cover));
        }
        // A table whose last byte crosses `mem_top` is rejected even if `table < mem_top`.
        let always_cover = |_: u64, _: u64| true;
        assert!(!valid_table(TOP - TABLE_BYTES, TOP - 1, &always_cover));
        for level in 0..3 {
            assert_eq!(
                classify(TOP | 1, level, TOP, &contiguous_cover),
                Step::Invalid
            );
            assert_eq!(
                classify((TOP + TABLE_BYTES) | 1, level, TOP, &contiguous_cover),
                Step::Invalid
            );
        }
        assert_eq!(classify(0, 4, TOP, &contiguous_cover), Step::Invalid);
    }

    #[test]
    fn below_mem_top_hole_is_invalid_and_never_dereferenced_by_walk() {
        // Every hole address is aligned, non-zero, and strictly below SPLIT_TOP,
        // yet outside the published identity-mapped RAM extents.
        let hole_addrs = [
            0x0008_0000u64, // below low-RAM start
            0x8000_0000u64, // start of 2..4 GiB MMIO hole
            0x9000_0000u64, // middle of hole
            0xffff_f000u64, // last page of hole
        ];
        for hole in hole_addrs {
            assert!(hole < SPLIT_TOP && hole % TABLE_BYTES == 0);
            assert!(!valid_table(hole, SPLIT_TOP, &split_ram_cover));
            for level in 0..3 {
                assert_eq!(
                    classify(hole | 1, level, SPLIT_TOP, &split_ram_cover),
                    Step::Invalid
                );
            }
        }
        // A frame only partially inside an extent (trailing bytes uncovered) is rejected.
        let partial_extent = |addr: u64, len: u64| {
            addr.checked_add(len)
                .map_or(false, |end| 0x0010_0000 <= addr && end <= 0x0010_1800)
        };
        assert!(valid_table(0x0010_0000, SPLIT_TOP, &partial_extent));
        assert!(!valid_table(0x0010_1000, SPLIT_TOP, &partial_extent));

        // Valid RAM frames on both sides of the hole are accepted.
        assert!(valid_table(0x0020_0000, SPLIT_TOP, &split_ram_cover));
        assert!(valid_table(0x1_0000_0000, SPLIT_TOP, &split_ram_cover));
        assert!(valid_table(0x1_7fff_f000, SPLIT_TOP, &split_ram_cover));

        let pml4 = 0x0020_0000u64;
        let pdpt = 0x0020_1000u64;
        let pd = 0x1_0000_0000u64;
        let hole = 0x8000_0000u64;
        let indices = [1, 2, 3, 4];

        // Case 0: CR3 itself points into the hole -> 0 reads.
        let mut reads: Vec<(u64, usize)> = Vec::new();
        assert!(!walk_is_trustworthy(
            hole,
            indices,
            SPLIT_TOP,
            split_ram_cover,
            |table: u64, idx: usize| {
                reads.push((table, idx));
                0
            }
        ));
        assert!(reads.is_empty());

        // Case 1: PML4E points into the hole -> only PML4 read, never hole.
        reads.clear();
        assert!(!walk_is_trustworthy(
            pml4,
            indices,
            SPLIT_TOP,
            split_ram_cover,
            |table: u64, idx: usize| {
                reads.push((table, idx));
                assert_ne!(table, hole, "hole must never be dereferenced");
                hole | 1
            }
        ));
        assert_eq!(reads, vec![(pml4, 1)]);

        // Case 2: PDPTE points into the hole -> PML4 + PDPT read, never hole.
        reads.clear();
        assert!(!walk_is_trustworthy(
            pml4,
            indices,
            SPLIT_TOP,
            split_ram_cover,
            |table: u64, idx: usize| {
                reads.push((table, idx));
                assert_ne!(table, hole, "hole must never be dereferenced");
                if table == pml4 {
                    pdpt | 1
                } else {
                    hole | 1
                }
            }
        ));
        assert_eq!(reads, vec![(pml4, 1), (pdpt, 2)]);

        // Case 3: PDE points into the hole -> PML4 + PDPT + PD read, never hole.
        reads.clear();
        assert!(!walk_is_trustworthy(
            pml4,
            indices,
            SPLIT_TOP,
            split_ram_cover,
            |table: u64, idx: usize| {
                reads.push((table, idx));
                assert_ne!(table, hole, "hole must never be dereferenced");
                if table == pml4 {
                    pdpt | 1
                } else if table == pdpt {
                    pd | 1
                } else {
                    hole | 1
                }
            }
        ));
        assert_eq!(reads, vec![(pml4, 1), (pdpt, 2), (pd, 3)]);
    }

    #[test]
    fn full_walk_accepts_absent_leaf_and_huge_paths_across_split_ram() {
        let pml4 = 0x0020_0000u64;
        let pdpt = 0x1_0000_0000u64;
        let pd = 0x0020_2000u64;
        let pt = 0x1_7fff_f000u64;
        let indices = [5, 6, 7, 8];

        // Normal 4 KiB leaf spanning low and high RAM extents -> 4 reads, trustworthy.
        let mut reads: Vec<(u64, usize)> = Vec::new();
        assert!(walk_is_trustworthy(
            pml4,
            indices,
            SPLIT_TOP,
            split_ram_cover,
            |table: u64, idx: usize| {
                reads.push((table, idx));
                if table == pml4 {
                    pdpt | 1
                } else if table == pdpt {
                    pd | 1
                } else if table == pd {
                    pt | 1
                } else {
                    // PT leaf pointing at MMIO BAR address (not RAM, allowed for leaves).
                    0xfe00_0000 | 1
                }
            }
        ));
        assert_eq!(reads, vec![(pml4, 5), (pdpt, 6), (pd, 7), (pt, 8)]);

        // Absent PD entry terminates cleanly without descending to PT.
        reads.clear();
        assert!(walk_is_trustworthy(
            pml4,
            indices,
            SPLIT_TOP,
            split_ram_cover,
            |table: u64, idx: usize| {
                reads.push((table, idx));
                if table == pml4 {
                    pdpt | 1
                } else if table == pdpt {
                    pd | 1
                } else {
                    0
                }
            }
        ));
        assert_eq!(reads, vec![(pml4, 5), (pdpt, 6), (pd, 7)]);

        // 2 MiB PD huge leaf terminates cleanly without descending to PT.
        reads.clear();
        assert!(walk_is_trustworthy(
            pml4,
            indices,
            SPLIT_TOP,
            split_ram_cover,
            |table: u64, idx: usize| {
                reads.push((table, idx));
                if table == pml4 {
                    pdpt | 1
                } else if table == pdpt {
                    pd | 1
                } else {
                    0x8000_0081
                }
            }
        ));
        assert_eq!(reads, vec![(pml4, 5), (pdpt, 6), (pd, 7)]);

        // Unpublished / empty extent map fails closed before any dereference.
        reads.clear();
        assert!(!walk_is_trustworthy(
            pml4,
            indices,
            SPLIT_TOP,
            |_: u64, _: u64| false,
            |table: u64, idx: usize| {
                reads.push((table, idx));
                0
            }
        ));
        assert!(reads.is_empty());
    }
}
