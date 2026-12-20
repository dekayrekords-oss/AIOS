//! Admission policy for the existing xAPIC MMIO driver.

/// Admit only a handoff for which the existing xAPIC MMIO driver is valid.
/// Bit 10 is x2APIC enable, not the BSP flag (bit 8). Refuse it even in a
/// malformed handoff with the global-enable bit clear; never switch modes.
pub fn xapic_handoff(apic_base: u64) -> Result<(), &'static [u8]> {
    if apic_base & (1u64 << 10) != 0 {
        Err(b"[BOOT] ERROR: x2APIC firmware handoff unsupported; xAPIC MMIO unavailable; halting\n")
    } else {
        Ok(())
    }
}
