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

/// Set only IA32_APIC_BASE's global-enable bit (11), preserving the readback.
/// The caller must first admit this CPU with `xapic_handoff`: this is not an
/// x2APIC transition or a validator for arbitrary software-generated MSR bits.
/// Keep BSP/BSC (bit 8) and the full implemented base address unchanged.
pub fn xapic_enable_value(apic_base: u64) -> u64 {
    const APIC_GLOBAL_ENABLE: u64 = 1 << 11;
    apic_base | APIC_GLOBAL_ENABLE
}
