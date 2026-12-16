//! Pure admission policy for non-executable page mappings on x86-64.

/// Return EFER with NXE enabled only when the extended feature leaf exists
/// and its NX bit is set. Preserve every other EFER bit.
pub fn efer_with_nxe(max_extended_leaf: u32, extended_edx: u32, efer: u64) -> Option<u64> {
    const EXTENDED_FEATURES: u32 = 0x8000_0001;
    const CPU_NX: u32 = 1 << 20;
    const EFER_NXE: u64 = 1 << 11;
    if max_extended_leaf < EXTENDED_FEATURES || extended_edx & CPU_NX == 0 {
        return None;
    }
    Some(efer | EFER_NXE)
}
