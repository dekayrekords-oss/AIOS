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
    let mut interrupt_overrides = Vec::new();
    let mut offset = 44usize;
    while offset + 2 <= madt.len() {
        let entry_length = madt[offset + 1] as usize;
        if entry_length < 2 || offset + entry_length > madt.len() { return Ok(None); }
        let entry = &madt[offset..offset + entry_length];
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
                if interrupt_overrides.len() == interrupt_overrides.capacity() { reserve(Reservation::Overrides)?; }
                interrupt_overrides.try_reserve(1).map_err(|_| ())?;
                interrupt_overrides.push(InterruptOverride { bus, source, global_vector, flags });
            },
            _ => {}
        }
        offset += entry_length;
    }
    Ok(Some(MadtInfo { local_apic_addr, processors, io_apics, interrupt_overrides }))
}
