//! Pure PCI configuration-space word-merge and Command/Status masking helpers.
//!
//! PCI configuration offset `0x04` pairs the 16-bit Command register
//! (bits `15..0`) with the 16-bit Status register (bits `31..16`). Status bits
//! are write-one-to-clear (RW1C), so any 32-bit read-modify-write that updates
//! Command must write zero to the upper 16 bits rather than replaying the
//! Status bits read back from hardware.
//!
//! Keeping these pure bit operations here — with no `crate::` dependencies and
//! no device I/O — lets both the kernel (`arch/x86_64/pci.rs`,
//! `hardware/pci.rs`, `storage/virtio_pci.rs`) and host tests execute the
//! exact same arithmetic.

/// PCI Command register bit 0: I/O Space decode enable.
pub const CMD_IO_SPACE: u32 = 1 << 0;
/// PCI Command register bit 1: Memory Space decode enable.
pub const CMD_MEM_SPACE: u32 = 1 << 1;
/// PCI Command register bit 2: Bus Master enable.
pub const CMD_BUS_MASTER: u32 = 1 << 2;

/// Merge a 16-bit write at `offset` into the enclosing aligned 32-bit PCI
/// configuration dword `current`.
///
/// For the Command/Status dword (`offset & !3 == 0x04`), the existing upper
/// 16-bit RW1C Status half is cleared before merging:
/// - a Command-word write (`0x04`) writes `value` to bits `15..0` and `0` to
///   bits `31..16`, avoiding accidental RW1C Status clears;
/// - a Status-word write (`0x06`) preserves bits `15..0` (Command) and writes
///   the caller's explicit `value` to bits `31..16`.
///
/// All other dwords perform a normal 16-bit read-modify-write.
#[inline]
pub const fn merge_config_u16(current: u32, offset: u32, value: u16) -> u32 {
    // Do not replay write-one-to-clear status bits when writing the command word.
    // A status-word write still uses the caller's explicit value below.
    let current = if offset & !3 == 0x04 {
        current & 0x0000_ffff
    } else {
        current
    };
    let shift = 8 * (offset & 2);
    (current & !(0xFFFF << shift)) | ((value as u32) << shift)
}

/// Prepare a 32-bit write to offset `0x04` that disables I/O and Memory Space
/// decode during BAR sizing while writing zero to the upper RW1C Status half.
#[inline]
pub const fn command_disable_io_mem(cmd_status: u32) -> u32 {
    (cmd_status & 0x0000_ffff) & !(CMD_IO_SPACE | CMD_MEM_SPACE)
}

/// Prepare a 32-bit write to offset `0x04` that restores the saved Command
/// word after BAR sizing while writing zero to the upper RW1C Status half.
#[inline]
pub const fn command_restore(cmd_status: u32) -> u32 {
    cmd_status & 0x0000_ffff
}

/// Prepare a 32-bit write to offset `0x04` that disables Memory Space decode
/// while preserving other Command bits and writing zero to the upper RW1C
/// Status half.
#[inline]
pub const fn command_disable_mem(cmd_status: u32) -> u32 {
    (cmd_status & 0x0000_ffff) & !CMD_MEM_SPACE
}

/// Prepare a 32-bit write to offset `0x04` that enables Memory Space decode
/// and Bus Mastering while preserving other Command bits and writing zero to
/// the upper RW1C Status half.
#[inline]
pub const fn command_enable_mem_bus_master(cmd_status: u32) -> u32 {
    (cmd_status & 0x0000_ffff) | CMD_MEM_SPACE | CMD_BUS_MASTER
}
