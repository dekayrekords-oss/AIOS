//! Exercise the same NX admission policy used before BSP paging initialization.

#[path = "../../kernel/src/arch/x86_64/nx_policy.rs"]
mod nx_policy;

#[test]
fn nx_absent_refuses_even_if_firmware_nxe_is_set() {
    let efer = (1 << 11) | (1 << 10) | (1 << 8) | 1;
    assert_eq!(nx_policy::efer_with_nxe(0x8000_0001, 0, efer), None);
    // Do not trust an NX bit from a leaf the CPU does not implement.
    assert_eq!(nx_policy::efer_with_nxe(0x8000_0000, 1 << 20, efer), None);
}

#[test]
fn nx_supported_with_nxe_clear_enables_only_nxe() {
    let before = 0xa5a5_0000_0000_0501u64;
    let enabled = nx_policy::efer_with_nxe(0x8000_0001, 1 << 20, before).unwrap();
    assert_eq!(enabled, before | (1 << 11));
    assert_eq!(enabled ^ before, 1 << 11);
}

#[test]
fn nx_supported_with_nxe_set_preserves_efer() {
    let before = 0x5a5a_0000_0000_0d01u64;
    assert_eq!(
        nx_policy::efer_with_nxe(0x8000_0008, 1 << 20, before),
        Some(before)
    );
}
