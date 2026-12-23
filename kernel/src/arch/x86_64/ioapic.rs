//! I/O APIC driver.
//!
//! Exposes the I/O APIC register window (IOREGSEL at base+0x00, IOWIN at
//! base+0x10) and programs redirection entries. The BSP uses this to route a
//! test IRQ to a chosen global vector and register its IDT gate.
//!
//! Redirection entries honour the ACPI interrupt-source overrides parsed from
//! the MADT (see [`apply_overrides`]): a line's polarity and trigger mode come
//! from the firmware, not from an ISA assumption.

/// The I/O APIC test vector we program onto a redirection entry.
pub const IOAPIC_TEST_VECTOR: u8 = 0x41;
/// PS/2 auxiliary-device IRQ12, routed to the BSP for the input byte ring.
pub const PS2_MOUSE_VECTOR: u8 = 0x43;

/// I/O APIC global interrupt base, plus the test IRQ we route through.
static IOAPIC_ADDR: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static IOAPIC_GLOBAL_BASE: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
static TEST_IRQ: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
// Set by the BSP after topology admission and before routing any interrupt.
static BSP_APIC_ID: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(0);

/// ACPI interrupt-source overrides, keyed by global system interrupt.
///
/// The 8259 → I/O APIC mapping is not the identity in general: ACPI's MADT
/// records, per source IRQ, the GSI it actually arrives on plus the polarity
/// and trigger mode of the line. Programming a redirection entry without them
/// is how a level-triggered, active-low line ends up being handled as
/// edge-triggered active-high, which shows up as either a missed or a storming
/// interrupt.
///
/// A fixed table keeps the driver allocation-free: it is filled during
/// bring-up and read from interrupt context.
use crate::acpi::{OverrideSlot, OverrideTable, RouteOverride, MAX_OVERRIDES, MAX_REFUSED_HIGH};
static OVERRIDE_GSI: [core::sync::atomic::AtomicU32; MAX_OVERRIDES] = {
    const A: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(u32::MAX);
    [A; MAX_OVERRIDES]
};
static OVERRIDE_FLAGS: [core::sync::atomic::AtomicU16; MAX_OVERRIDES] = {
    const A: core::sync::atomic::AtomicU16 = core::sync::atomic::AtomicU16::new(0);
    [A; MAX_OVERRIDES]
};
static OVERRIDE_REFUSED_SLOTS: core::sync::atomic::AtomicU16 =
    core::sync::atomic::AtomicU16::new(0);
static OVERRIDE_REFUSED_LOW: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(0);
static OVERRIDE_REFUSED_HIGH_GSIS: [core::sync::atomic::AtomicU32; MAX_REFUSED_HIGH] = {
    const A: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(u32::MAX);
    [A; MAX_REFUSED_HIGH]
};
static OVERRIDE_REFUSED_HIGH_COUNT: core::sync::atomic::AtomicUsize =
    core::sync::atomic::AtomicUsize::new(0);
static OVERRIDE_REFUSED_HIGH_OVERFLOW: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);
static OVERRIDE_COUNT: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// MADT interrupt-override flag bits (ACPI 6.5, table 5-62).
const POLARITY_MASK: u16 = 0b11;
const POLARITY_ACTIVE_LOW: u16 = 0b11;
const TRIGGER_MASK: u16 = 0b1100;
const TRIGGER_LEVEL: u16 = 0b1100;

/// I/O APIC redirection-entry bits (82093AA IOREDTBL).
const REDIR_POLARITY_LOW: u32 = 1 << 13;
const REDIR_TRIGGER_LEVEL: u32 = 1 << 15;
const REDIR_MASKED: u32 = 1 << 16;

/// Number of times the I/O APIC test IRQ fired (read by BSP to assert routing).
static TEST_IRQ_COUNT: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Configure the I/O APIC base + global base (from MADT), then mask every
/// redirection entry.
pub fn init(address: u64, global_base: u32) -> Result<(), &'static [u8]> {
    IOAPIC_ADDR.store(address, core::sync::atomic::Ordering::SeqCst);
    IOAPIC_GLOBAL_BASE.store(global_base, core::sync::atomic::Ordering::SeqCst);
    mask_all()
}

/// Mask every redirection entry.
///
/// Firmware hands over entries it programmed for devices this kernel has not
/// claimed — on QEMU the PIT arrives this way, on a vector the kernel never
/// gated. Once interrupts are enabled such a line faults through the IDT
/// (`#GP` with the IDT bit set) instead of being handled, so take ownership by
/// masking everything first; only lines the kernel explicitly routes are
/// unmasked afterwards.
pub fn mask_all() -> Result<(), &'static [u8]> {
    let count = mask_all_with(ioapic_read, ioapic_write)?;
    crate::kprintln!("[APIC] IOAPIC masked {count} redirection entries");
    Ok(())
}

/// Shared register transaction used by hardware and the host register fixture.
pub(crate) fn mask_all_with(
    mut read: impl FnMut(u32) -> u32,
    mut write: impl FnMut(u32, u32),
) -> Result<u32, &'static [u8]> {
    let max_index = max_pin_from_version(read(0x01))?;
    for index in 0..=max_index {
        let reg_lo = 0x10 + 2 * index;
        let lo = read(reg_lo);
        write(reg_lo, lo | REDIR_MASKED);
    }
    Ok(max_index + 1)
}

/// Record the running BSP's admitted physical xAPIC ID before routing.
pub fn set_bsp_apic_id(apic_id: u8) {
    BSP_APIC_ID.store(apic_id, core::sync::atomic::Ordering::SeqCst);
}

/// Destination against which IRQ12 readback must be checked.
pub fn bsp_apic_id() -> u8 {
    BSP_APIC_ID.load(core::sync::atomic::Ordering::SeqCst)
}

/// Set the IRQ line to route the test vector through (a global IRQ).
pub fn set_test_irq(global_irq: u32) {
    TEST_IRQ.store(global_irq, core::sync::atomic::Ordering::SeqCst);
}

/// The I/O APIC MMIO base recorded by [`init`] (0 before init).
pub fn ioapic_base() -> u64 {
    IOAPIC_ADDR.load(core::sync::atomic::Ordering::SeqCst)
}

/// Record the MADT interrupt-source overrides.
///
/// `overrides` are `(bus, source, global_vector, flags)` tuples as parsed by
/// `crate::acpi`. Only the GSI and the polarity/trigger flags matter here; the
/// bus is always ISA (0) in practice and the source IRQ is useful only for
/// diagnostics.
pub fn apply_overrides(overrides: &[crate::acpi::InterruptOverride]) {
    let table = OverrideTable::from_overrides(overrides);
    let mut refused_slots = 0u16;
    for i in 0..table.count {
        let slot = table.slots[i];
        OVERRIDE_GSI[i].store(slot.gsi, core::sync::atomic::Ordering::SeqCst);
        OVERRIDE_FLAGS[i].store(slot.flags, core::sync::atomic::Ordering::SeqCst);
        if slot.refused {
            refused_slots |= 1u16 << i;
            crate::kprintln!(
                "[APIC] WARNING: refusing conflicting MADT override for gsi={}",
                slot.gsi
            );
        } else {
            let polarity = match slot.flags & POLARITY_MASK {
                POLARITY_ACTIVE_LOW => "active-low",
                0b01 => "active-high",
                _ => "conforms-to-bus",
            };
            let trigger = match slot.flags & TRIGGER_MASK {
                TRIGGER_LEVEL => "level",
                0b0100 => "edge",
                _ => "conforms-to-bus",
            };
            crate::kprintln!("[APIC] override: gsi={} {polarity} {trigger}", slot.gsi);
        }
    }
    for i in 0..table.refused_high_count {
        OVERRIDE_REFUSED_HIGH_GSIS[i].store(
            table.refused_high[i],
            core::sync::atomic::Ordering::SeqCst,
        );
    }
    OVERRIDE_REFUSED_SLOTS.store(refused_slots, core::sync::atomic::Ordering::SeqCst);
    OVERRIDE_REFUSED_LOW.store(table.refused_low, core::sync::atomic::Ordering::SeqCst);
    OVERRIDE_REFUSED_HIGH_COUNT.store(
        table.refused_high_count,
        core::sync::atomic::Ordering::SeqCst,
    );
    OVERRIDE_REFUSED_HIGH_OVERFLOW.store(
        table.refused_high_overflow,
        core::sync::atomic::Ordering::SeqCst,
    );
    OVERRIDE_COUNT.store(table.count, core::sync::atomic::Ordering::SeqCst);
    if table.refused_low != 0 || table.refused_high_count != 0 || table.refused_high_overflow {
        crate::kprintln!(
            "[APIC] WARNING: isolated conflicted/overflowed MADT overrides (low_mask=0x{:08x}, high_refused={}, high_overflow={})",
            table.refused_low,
            table.refused_high_count,
            table.refused_high_overflow
        );
    }
    crate::kprintln!("[APIC] {} interrupt-source override(s) applied", table.count);
}

fn snapshot_overrides() -> OverrideTable {
    let count = OVERRIDE_COUNT
        .load(core::sync::atomic::Ordering::SeqCst)
        .min(MAX_OVERRIDES);
    let refused_slots = OVERRIDE_REFUSED_SLOTS.load(core::sync::atomic::Ordering::SeqCst);
    let refused_high_count = OVERRIDE_REFUSED_HIGH_COUNT
        .load(core::sync::atomic::Ordering::SeqCst)
        .min(MAX_REFUSED_HIGH);
    let mut table = OverrideTable::empty();
    table.count = count;
    for i in 0..count {
        table.slots[i] = OverrideSlot {
            gsi: OVERRIDE_GSI[i].load(core::sync::atomic::Ordering::SeqCst),
            flags: OVERRIDE_FLAGS[i].load(core::sync::atomic::Ordering::SeqCst),
            refused: (refused_slots & (1u16 << i)) != 0,
        };
    }
    table.refused_low = OVERRIDE_REFUSED_LOW.load(core::sync::atomic::Ordering::SeqCst);
    table.refused_high_count = refused_high_count;
    for i in 0..refused_high_count {
        table.refused_high[i] =
            OVERRIDE_REFUSED_HIGH_GSIS[i].load(core::sync::atomic::Ordering::SeqCst);
    }
    table.refused_high_overflow =
        OVERRIDE_REFUSED_HIGH_OVERFLOW.load(core::sync::atomic::Ordering::SeqCst);
    table
}

/// Whether MADT override conflicts or capacity overflow refused routing `global_irq`.
pub fn is_override_refused(global_irq: u32) -> bool {
    snapshot_overrides().lookup(global_irq) == RouteOverride::Refused
}

fn ioapic_addr() -> u64 {
    IOAPIC_ADDR.load(core::sync::atomic::Ordering::SeqCst)
}

fn ioapic_read(reg: u32) -> u32 {
    // SAFETY: I/O APIC window is identity mapped; write the register index
    // then read the window.
    unsafe {
        core::ptr::write_volatile(ioapic_addr() as *mut u32, reg);
        core::ptr::read_volatile((ioapic_addr() + 0x10) as *const u32)
    }
}

fn ioapic_write(reg: u32, val: u32) {
    // SAFETY: see above.
    unsafe {
        core::ptr::write_volatile(ioapic_addr() as *mut u32, reg);
        core::ptr::write_volatile((ioapic_addr() + 0x10) as *mut u32, val);
    }
}

/// Read the maximum IOREDTBL pin index, refusing an unaddressable or
/// floating-bus version.
pub fn redirection_entry_count() -> Result<u32, &'static [u8]> {
    max_pin_from_version(ioapic_read(0x01))
}

fn max_pin_from_version(version: u32) -> Result<u32, &'static [u8]> {
    if version == u32::MAX {
        return Err(b"[BOOT] ERROR: I/O APIC version read is all ones; halting\n");
    }
    let max_index = (version >> 16) & 0xFF;
    // Both halves must fit the eight-bit IOREGSEL selector: index 119
    // uses 0xfe/0xff, while index 120 would start at 0x100.
    if max_index > 119 {
        return Err(b"[BOOT] ERROR: I/O APIC redirection index exceeds selector range; halting\n");
    }
    Ok(max_index)
}

/// Program redirection entry `index` (relative to the I/O APIC) to route the
/// given global IRQ to `vector` with fixed delivery, physical destination mode
/// and the destination set to the running BSP, masked.
///
/// Polarity and trigger mode come from the MADT override for this GSI when one
/// exists, and default to active-high/edge otherwise.
pub fn route_redirection(global_irq: u32, vector: u8) {
    let base = IOAPIC_GLOBAL_BASE.load(core::sync::atomic::Ordering::SeqCst);
    route_redirection_using(global_irq, base, vector, ioapic_write);
}

/// Shared override-aware route transaction used by [`route_redirection`] and
/// host register fixtures.
pub(crate) fn route_redirection_using(
    global_irq: u32,
    base: u32,
    vector: u8,
    mut ioapic_write: impl FnMut(u32, u32),
) {
    let destination = bsp_apic_id();
    let flags = match snapshot_overrides().lookup(global_irq) {
        RouteOverride::Default => None,
        RouteOverride::Flags(flags) => Some(flags),
        RouteOverride::Refused => {
            if global_irq >= base && global_irq - base <= 119 {
                ioapic_write(0x10 + 2 * (global_irq - base), REDIR_MASKED);
            }
            crate::kprintln!(
                "[APIC] ERROR: refusing IOAPIC route for GSI {global_irq} (conflicting or overflowed MADT override)"
            );
            return;
        }
    };
    route_redirection_with(global_irq, base, vector, flags, destination, ioapic_write);
}

/// Shared register transaction for the hardware route and host register fixture.
pub(crate) fn route_redirection_with(
    global_irq: u32,
    base: u32,
    vector: u8,
    flags: Option<u16>,
    destination: u8,
    mut write: impl FnMut(u32, u32),
) {
    let Some(reg_lo) = redir_lo_reg_for_base(global_irq, base) else {
        return;
    };
    let reg_hi = reg_lo + 1;

    let mut lo = vector as u32 | REDIR_MASKED;
    if let Some(flags) = flags {
        if flags & POLARITY_MASK == POLARITY_ACTIVE_LOW {
            lo |= REDIR_POLARITY_LOW;
        }
        if flags & TRIGGER_MASK == TRIGGER_LEVEL {
            lo |= REDIR_TRIGGER_LEVEL;
        }
    }
    write(reg_lo, lo);
    write(reg_hi, u32::from(destination) << 24);
}

/// Read back a redirection entry as `(lo, hi)`.
pub fn read_redirection(global_irq: u32) -> (u32, u32) {
    let base = IOAPIC_GLOBAL_BASE.load(core::sync::atomic::Ordering::SeqCst);
    read_redirection_using(global_irq, base, ioapic_read)
}

/// Shared register readback transaction used by [`read_redirection`] and host
/// register fixtures.
pub(crate) fn read_redirection_using(
    global_irq: u32,
    base: u32,
    mut read: impl FnMut(u32) -> u32,
) -> (u32, u32) {
    let Some(reg_lo) = redir_lo_reg_for_base(global_irq, base) else {
        return (0, 0);
    };
    (read(reg_lo), read(reg_lo + 1))
}

/// Unmask a previously routed line so it can deliver.
pub fn unmask(global_irq: u32) {
    let base = IOAPIC_GLOBAL_BASE.load(core::sync::atomic::Ordering::SeqCst);
    unmask_using(global_irq, base, ioapic_read, ioapic_write);
}

/// Shared override-aware unmask transaction used by [`unmask`] and host
/// register fixtures.
pub(crate) fn unmask_using(
    global_irq: u32,
    base: u32,
    read: impl FnMut(u32) -> u32,
    mut write: impl FnMut(u32, u32),
) {
    if snapshot_overrides().lookup(global_irq) == RouteOverride::Refused {
        crate::kprintln!(
            "[APIC] ERROR: refusing IOAPIC unmask for GSI {global_irq} (conflicting or overflowed MADT override)"
        );
        return;
    }
    let Some(reg_lo) = redir_lo_reg_for_base(global_irq, base) else {
        return;
    };
    let (lo, hi) = read_redirection_using(global_irq, base, read);
    write(reg_lo, lo & !REDIR_MASKED);
    let _ = hi;
}

/// Return the 8-bit low redirection register selector (`0x10..=0xfe`) for
/// `global_irq` relative to `base`, or `None` when `global_irq < base` or
/// `index > 119` (matching the 8-bit `IOREGSEL` limit in `max_pin_from_version`).
fn redir_lo_reg_for_base(global_irq: u32, base: u32) -> Option<u32> {
    let index = global_irq.checked_sub(base)?;
    if index > 119 {
        return None;
    }
    Some(0x10 + 2 * index)
}

/// The IRQ handler for our I/O APIC test vector: bump the counter.
pub fn on_test_irq() {
    TEST_IRQ_COUNT.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
}

/// Number of I/O APIC test IRQs received so far.
pub fn test_irq_count() -> u64 {
    TEST_IRQ_COUNT.load(core::sync::atomic::Ordering::Relaxed)
}
