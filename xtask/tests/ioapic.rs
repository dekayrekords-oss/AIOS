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
