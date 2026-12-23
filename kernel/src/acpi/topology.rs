//! Allocation-aware decoding of already validated MADT records.
use alloc::vec::Vec;

pub struct MadtInfo {
    pub local_apic_addr: u64,
    pub processors: Vec<MadtProcessor>,
    pub io_apics: Vec<IoApicEntry>,
    pub interrupt_overrides: Vec<InterruptOverride>,
}
#[derive(Clone, Debug)]
pub struct MadtProcessor {
    pub acpi_processor_uid: u8,
    pub apic_id: u8,
    pub enabled: bool,
}
#[derive(Clone, Debug)]
pub struct IoApicEntry {
    pub io_apic_id: u8,
    pub io_apic_address: u32,
    pub interrupt_base: u32,
}
#[derive(Clone, Debug)]
pub struct InterruptOverride {
    pub bus: u8,
    pub source: u8,
    pub global_vector: u32,
    pub flags: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reservation { Processors, IoApics, Overrides }

/// Maximum distinct GSI overrides retained in the allocation-free I/O APIC table.
pub const MAX_OVERRIDES: usize = 16;

/// Maximum distinct high GSIs (`>= 32`) tracked individually as refused before
/// failing closed on any further unlisted high GSI.
pub const MAX_REFUSED_HIGH: usize = 16;

/// Resolved MADT override state for a single Global System Interrupt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RouteOverride {
    /// No MADT override recorded; use ISA defaults (active-high, edge).
    Default,
    /// Unambiguous MADT override flags for this GSI.
    Flags(u16),
    /// Conflicting or capacity-overflowed MADT override; refuse only this GSI route.
    Refused,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OverrideSlot {
    pub gsi: u32,
    pub flags: u16,
    pub refused: bool,
}

/// Fixed-capacity MADT interrupt-source override table shared by `topology`,
/// `ioapic`, and host tests.
///
/// Updates run in O(1) bounded work per record (at most
/// `2 * (MAX_OVERRIDES + MAX_REFUSED_HIGH)` = 64 comparisons across compound
/// helper scans) with no early truncation: exact duplicates
/// are dropped, distinct consistent overrides are retained, and conflicts or
/// overflow isolate affected GSIs as [`RouteOverride::Refused`] (exact for all
/// low GSIs `< 32` and up to `MAX_REFUSED_HIGH` distinct high GSIs `>= 32`;
/// exceeding `MAX_REFUSED_HIGH` additional refused high GSIs sets
/// `refused_high_overflow` to fail closed on further unlisted high GSIs while
/// keeping stored slots and unaffected low GSIs usable).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OverrideTable {
    pub slots: [OverrideSlot; MAX_OVERRIDES],
    pub count: usize,
    pub refused_low: u32,
    pub refused_high: [u32; MAX_REFUSED_HIGH],
    pub refused_high_count: usize,
    pub refused_high_overflow: bool,
}

impl OverrideTable {
    pub const fn empty() -> Self {
        Self {
            slots: [OverrideSlot { gsi: u32::MAX, flags: 0, refused: false }; MAX_OVERRIDES],
            count: 0,
            refused_low: 0,
            refused_high: [u32::MAX; MAX_REFUSED_HIGH],
            refused_high_count: 0,
            refused_high_overflow: false,
        }
    }

    pub fn from_overrides(overrides: &[InterruptOverride]) -> Self {
        let mut table = Self::empty();
        let mut by_source: [Option<(u32, u16)>; 16] = [None; 16];
        for o in overrides {
            table.push_record(&mut by_source, o);
        }
        table
    }

    /// Fold one MADT override record into the bounded state in O(1) work.
    /// Returns `true` iff `o` changed `by_source` or `self`.
    pub fn push_record(
        &mut self,
        by_source: &mut [Option<(u32, u16)>; 16],
        o: &InterruptOverride,
    ) -> bool {
        let mut source_added = false;
        if o.bus == 0 && o.source < 16 {
            if let Some((prev_gsi, prev_flags)) = by_source[o.source as usize] {
                if prev_gsi == o.global_vector && prev_flags == o.flags {
                    return false;
                }
                let a = self.mark_refused(prev_gsi);
                let b = self.mark_refused(o.global_vector);
                return a || b;
            }
            by_source[o.source as usize] = Some((o.global_vector, o.flags));
            source_added = true;
        }
        let gsi_changed = self.record_gsi(o.global_vector, o.flags);
        source_added || gsi_changed
    }

    fn mark_refused(&mut self, gsi: u32) -> bool {
        let mut changed = false;
        if gsi < 32 {
            let bit = 1u32 << gsi;
            if self.refused_low & bit == 0 {
                self.refused_low |= bit;
                changed = true;
            }
        }
        for slot in &mut self.slots[..self.count] {
            if slot.gsi == gsi {
                if !slot.refused {
                    slot.refused = true;
                    changed = true;
                }
                return changed;
            }
        }
        if gsi >= 32 {
            if self.refused_high[..self.refused_high_count].contains(&gsi) {
                return changed;
            }
            if self.refused_high_count < MAX_REFUSED_HIGH {
                self.refused_high[self.refused_high_count] = gsi;
                self.refused_high_count += 1;
                return true;
            }
            if !self.refused_high_overflow {
                self.refused_high_overflow = true;
                return true;
            }
        }
        changed
    }

    fn record_gsi(&mut self, gsi: u32, flags: u16) -> bool {
        if gsi < 32 && (self.refused_low & (1u32 << gsi)) != 0 {
            return false;
        }
        for slot in &mut self.slots[..self.count] {
            if slot.gsi == gsi {
                if !slot.refused && slot.flags != flags {
                    slot.refused = true;
                    if gsi < 32 {
                        self.refused_low |= 1u32 << gsi;
                    }
                    return true;
                }
                return false;
            }
        }
        if gsi >= 32
            && (self.refused_high[..self.refused_high_count].contains(&gsi)
                || self.refused_high_overflow)
        {
            return false;
        }
        if self.count < MAX_OVERRIDES {
            self.slots[self.count] = OverrideSlot { gsi, flags, refused: false };
            self.count += 1;
            return true;
        }
        self.mark_refused(gsi)
    }

    pub fn lookup(&self, global_irq: u32) -> RouteOverride {
        if global_irq < 32 && (self.refused_low & (1u32 << global_irq)) != 0 {
            return RouteOverride::Refused;
        }
        for slot in &self.slots[..self.count] {
            if slot.gsi == global_irq {
                return if slot.refused {
                    RouteOverride::Refused
                } else {
                    RouteOverride::Flags(slot.flags)
                };
            }
        }
        if global_irq >= 32
            && (self.refused_high[..self.refused_high_count].contains(&global_irq)
                || self.refused_high_overflow)
        {
            RouteOverride::Refused
        } else {
            RouteOverride::Default
        }
    }
}

/// `madt` has been admitted by the same checksum and topology validator used
/// by boot. The hook injects refusals only at real capacity growth points.
pub fn parse_records_with_reserve(
    madt: &[u8],
    local_apic_addr: u64,
    interrupt_override: impl Fn(&[u8]) -> Option<(u8, u8, u32, u16)>,
    mut reserve: impl FnMut(Reservation) -> Result<(), ()>,
) -> Result<Option<MadtInfo>, ()> {
    if madt.len() < 44 { return Ok(None); }
    let mut processors = Vec::new();
    let mut io_apics = Vec::new();
    let mut interrupt_overrides: Vec<InterruptOverride> = Vec::new();
    let mut seen_overrides = OverrideTable::empty();
    let mut by_source: [Option<(u32, u16)>; 16] = [None; 16];
    let mut offset = 44usize;
    while offset < madt.len() {
        if madt.len() - offset < 2 { return Ok(None); }
        let entry_length = madt[offset + 1] as usize;
        let Some(next) = offset.checked_add(entry_length) else { return Ok(None); };
        if entry_length < 2 || next > madt.len() { return Ok(None); }
        let entry = &madt[offset..next];
        match entry[0] {
            0 if entry_length >= 8 && entry[4] & 1 != 0 => {
                if processors.len() == processors.capacity() { reserve(Reservation::Processors)?; }
                processors.try_reserve(1).map_err(|_| ())?;
                processors.push(MadtProcessor { acpi_processor_uid: entry[2], apic_id: entry[3], enabled: true });
            }
            1 if entry_length >= 12 => {
                if io_apics.len() == io_apics.capacity() { reserve(Reservation::IoApics)?; }
                io_apics.try_reserve(1).map_err(|_| ())?;
                io_apics.push(IoApicEntry {
                    io_apic_id: entry[2],
                    io_apic_address: u32::from_le_bytes([entry[4], entry[5], entry[6], entry[7]]),
                    interrupt_base: u32::from_le_bytes([entry[8], entry[9], entry[10], entry[11]]),
                });
            }
            2 => if let Some((bus, source, global_vector, flags)) = interrupt_override(entry) {
                let record = InterruptOverride { bus, source, global_vector, flags };
                if seen_overrides.push_record(&mut by_source, &record) {
                    if interrupt_overrides.len() == interrupt_overrides.capacity() { reserve(Reservation::Overrides)?; }
                    interrupt_overrides.try_reserve(1).map_err(|_| ())?;
                    interrupt_overrides.push(record);
                }
            },
            _ => {}
        }
        offset = next;
    }
    Ok(Some(MadtInfo { local_apic_addr, processors, io_apics, interrupt_overrides }))
}
