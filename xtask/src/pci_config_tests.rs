//! Host regression tests for PCI configuration-space 16-bit word merging and
//! RW1C Status masking (`kernel/src/hardware/pci_config.rs`).
//!
//! `pci_config.rs` is the exact pure module compiled into the kernel and called
//! by `arch/x86_64/pci.rs::write_config_u16`, `hardware/pci.rs::read_device`
//! (BAR sizing), `hardware/pci.rs::enable_memory_bus_master`, and
//! `storage/virtio_pci.rs::VirtioPciDevice::resolve`.

#[path = "../../kernel/src/hardware/pci_config.rs"]
mod pci_config;

use pci_config::{
    command_disable_io_mem, command_disable_mem, command_enable_mem_bus_master, command_restore,
    merge_config_u16, CMD_BUS_MASTER, CMD_IO_SPACE, CMD_MEM_SPACE,
};

/// Standard PCI Status register RW1C bits (offset `0x06`):
/// bit 8 (Master Data Parity Error), bits 11..=15 (Signaled/Received Target
/// Abort, Received Master Abort, Signaled System Error, Detected Parity Error).
const PCI_STATUS_RW1C_STD: u16 = 0xF900;
/// PCI Status bit 4 (Capabilities List, read-only).
const PCI_STATUS_CAP_LIST: u16 = 1 << 4;
/// PCI Command bit 10 (Interrupt Disable / INTx Disable).
const PCI_CMD_INTX_DISABLE: u16 = 1 << 10;

/// Minimal 4 KiB PCIe configuration-space fixture with hardware RW1C semantics
/// on the Status half of dword `0x04`.
struct FakePciConfigSpace {
    dwords: [u32; 1024],
    rw1c_status_mask: u16,
    writes: Vec<(u32, u32)>,
}

impl FakePciConfigSpace {
    fn new(rw1c_status_mask: u16) -> Self {
        Self {
            dwords: [0; 1024],
            rw1c_status_mask,
            writes: Vec::new(),
        }
    }

    fn set_raw_dword(&mut self, offset: u32, value: u32) {
        assert_eq!(offset & 3, 0, "raw seed offset must be dword-aligned");
        self.dwords[(offset / 4) as usize] = value;
    }

    fn read_u32(&self, offset: u32) -> u32 {
        self.dwords[((offset & !3) / 4) as usize]
    }

    fn read_u16(&self, offset: u32) -> u16 {
        (self.read_u32(offset & !3) >> (8 * (offset & 2))) as u16
    }

    fn write_u32(&mut self, offset: u32, value: u32) {
        assert_eq!(offset & 3, 0, "PCI config u32 write must be dword-aligned");
        self.writes.push((offset, value));
        let idx = (offset / 4) as usize;
        if offset == 0x04 {
            let old_status = (self.dwords[idx] >> 16) as u16;
            let written_status = (value >> 16) as u16;
            // RW1C: writing 1 clears the bit, writing 0 leaves it unchanged.
            let new_status = old_status & !(written_status & self.rw1c_status_mask);
            let new_cmd = value & 0x0000_ffff;
            self.dwords[idx] = ((new_status as u32) << 16) | new_cmd;
        } else {
            self.dwords[idx] = value;
        }
    }

    /// Mirrors `kernel/src/arch/x86_64/pci.rs::write_config_u16`.
    fn write_u16(&mut self, offset: u32, value: u16) {
        let aligned = offset & !3;
        let current = self.read_u32(aligned);
        let new_val = merge_config_u16(current, offset, value);
        self.write_u32(aligned, new_val);
    }
}

#[test]
fn command_word_write_0x04_zeroes_status_half_and_preserves_rw1c_status() {
    let initial_status: u16 = PCI_STATUS_RW1C_STD | PCI_STATUS_CAP_LIST;
    let initial_cmd: u16 = 0x0007;
    let initial_dword: u32 = ((initial_status as u32) << 16) | (initial_cmd as u32);
    let updated_cmd: u16 = initial_cmd | PCI_CMD_INTX_DISABLE;

    // Direct helper check: upper 16 bits must be 0, never replaying status.
    assert_eq!(
        merge_config_u16(initial_dword, 0x04, updated_cmd),
        updated_cmd as u32
    );
    assert_eq!(merge_config_u16(0xFFFF_1234, 0x04, 0x0000), 0x0000_0000);
    assert_eq!(merge_config_u16(0xFFFF_0000, 0x04, 0xABCD), 0x0000_ABCD);

    // Fixture check with standard RW1C status bits + RO Capabilities List bit.
    let mut cfg = FakePciConfigSpace::new(PCI_STATUS_RW1C_STD);
    cfg.set_raw_dword(0x04, initial_dword);

    cfg.write_u16(0x04, updated_cmd);
    assert_eq!(cfg.writes, vec![(0x04, updated_cmd as u32)]);
    assert_eq!(cfg.read_u16(0x04), updated_cmd);
    assert_eq!(
        cfg.read_u16(0x06),
        initial_status,
        "command write at 0x04 must not clear any RW1C status bits"
    );

    // Restoring INTx Disable must also leave all RW1C status bits intact.
    cfg.write_u16(0x04, initial_cmd);
    assert_eq!(
        cfg.writes,
        vec![(0x04, updated_cmd as u32), (0x04, initial_cmd as u32)]
    );
    assert_eq!(cfg.read_u16(0x04), initial_cmd);
    assert_eq!(cfg.read_u16(0x06), initial_status);

    // Adversarial fixture where every status bit is RW1C.
    let mut all_rw1c = FakePciConfigSpace::new(0xFFFF);
    all_rw1c.set_raw_dword(0x04, 0xFFFF_0003);
    all_rw1c.write_u16(0x04, 0x0007);
    assert_eq!(all_rw1c.writes, vec![(0x04, 0x0000_0007)]);
    assert_eq!(all_rw1c.read_u16(0x04), 0x0007);
    assert_eq!(all_rw1c.read_u16(0x06), 0xFFFF);
}

#[test]
fn fixture_rw1c_negative_control_unmasked_write_clears_status() {
    // Proves the fixture catches an unmasked RMW that replays status bits.
    let initial_status: u16 = PCI_STATUS_RW1C_STD | PCI_STATUS_CAP_LIST;
    let initial_dword: u32 = ((initial_status as u32) << 16) | 0x0007;
    let mut cfg = FakePciConfigSpace::new(PCI_STATUS_RW1C_STD);
    cfg.set_raw_dword(0x04, initial_dword);

    let naive_unmasked = (initial_dword & !0xFFFF) | 0x0407;
    cfg.write_u32(0x04, naive_unmasked);
    assert_eq!(cfg.read_u16(0x04), 0x0407);
    assert_eq!(
        cfg.read_u16(0x06),
        PCI_STATUS_CAP_LIST,
        "unmasked write must wipe all RW1C status bits in the fixture"
    );
}

#[test]
fn status_word_write_0x06_preserves_command_and_writes_caller_value() {
    let initial_status: u16 = PCI_STATUS_RW1C_STD | PCI_STATUS_CAP_LIST;
    let initial_cmd: u16 = 0x0407;
    let initial_dword: u32 = ((initial_status as u32) << 16) | (initial_cmd as u32);
    let clear_master_abort: u16 = 1 << 13; // 0x2000

    // Direct helper checks.
    assert_eq!(
        merge_config_u16(initial_dword, 0x06, clear_master_abort),
        ((clear_master_abort as u32) << 16) | (initial_cmd as u32)
    );
    assert_eq!(merge_config_u16(0xFFFF_1234, 0x06, 0x0000), 0x0000_1234);
    assert_eq!(
        merge_config_u16(0x0000_5678, 0x06, PCI_STATUS_RW1C_STD),
        ((PCI_STATUS_RW1C_STD as u32) << 16) | 0x5678
    );

    // Fixture checks: explicit status write clears only the requested bit and
    // leaves Command and every other status bit untouched.
    let mut cfg = FakePciConfigSpace::new(PCI_STATUS_RW1C_STD);
    cfg.set_raw_dword(0x04, initial_dword);

    cfg.write_u16(0x06, clear_master_abort);
    assert_eq!(
        cfg.writes,
        vec![(0x04, ((clear_master_abort as u32) << 16) | (initial_cmd as u32))]
    );
    assert_eq!(cfg.read_u16(0x04), initial_cmd);
    assert_eq!(cfg.read_u16(0x06), initial_status & !clear_master_abort);

    // Explicit zero status write preserves Command and clears no further bits.
    cfg.write_u16(0x06, 0x0000);
    assert_eq!(cfg.writes.last().copied(), Some((0x04, initial_cmd as u32)));
    assert_eq!(cfg.read_u16(0x04), initial_cmd);
    assert_eq!(cfg.read_u16(0x06), initial_status & !clear_master_abort);

    // Clearing all RW1C bits leaves Command intact and only the RO bit set.
    cfg.write_u16(0x06, PCI_STATUS_RW1C_STD);
    assert_eq!(
        cfg.writes.last().copied(),
        Some((0x04, ((PCI_STATUS_RW1C_STD as u32) << 16) | (initial_cmd as u32)))
    );
    assert_eq!(cfg.read_u16(0x04), initial_cmd);
    assert_eq!(cfg.read_u16(0x06), PCI_STATUS_CAP_LIST);
}

#[test]
fn non_command_status_offsets_preserve_normal_16bit_rmw() {
    // Low and high halves at offset 0x00 / 0x02.
    assert_eq!(merge_config_u16(0xDEAD_BEEF, 0x00, 0x1234), 0xDEAD_1234);
    assert_eq!(merge_config_u16(0xDEAD_BEEF, 0x02, 0x5678), 0x5678_BEEF);

    // Bridge control / interrupt dword at 0x3C / 0x3E.
    assert_eq!(merge_config_u16(0xA55A_010B, 0x3C, 0x020C), 0xA55A_020C);
    assert_eq!(merge_config_u16(0xA55A_010B, 0x3E, 0x0040), 0x0040_010B);

    // MSI-X Message Control at capability offset 0x52 preserves cap ID + next.
    assert_eq!(merge_config_u16(0x000F_6011, 0x52, 0xC00F), 0xC00F_6011);

    // Extended ECAM offset 0x104 shares low byte 0x04, but offset & !3 != 0x04,
    // so it must keep normal RMW rather than zeroing the upper half.
    assert_eq!(merge_config_u16(0xF910_0001, 0x104, 0x0002), 0xF910_0002);
    assert_eq!(merge_config_u16(0xF910_0001, 0x106, 0x2000), 0x2000_0001);
    assert_eq!(merge_config_u16(0xCAFE_BABE, 0xFFC, 0x1111), 0xCAFE_1111);
    assert_eq!(merge_config_u16(0xCAFE_BABE, 0xFFE, 0x2222), 0x2222_BABE);

    let mut cfg = FakePciConfigSpace::new(PCI_STATUS_RW1C_STD);
    cfg.set_raw_dword(0x50, 0x000F_6011);
    cfg.set_raw_dword(0x104, 0xF910_0001);

    cfg.write_u16(0x52, 0x800F);
    assert_eq!(cfg.read_u32(0x50), 0x800F_6011);
    assert_eq!(cfg.writes.last().copied(), Some((0x50, 0x800F_6011)));

    cfg.write_u16(0x104, 0x0002);
    assert_eq!(cfg.read_u32(0x104), 0xF910_0002);
    assert_eq!(cfg.writes.last().copied(), Some((0x104, 0xF910_0002)));
}

#[test]
fn odd_offsets_follow_aligned_halfword_selection() {
    // 0x05 maps to dword 0x04, low half (shift 0): zeroes status half.
    assert_eq!(merge_config_u16(0xF910_0007, 0x05, 0x0407), 0x0000_0407);
    // 0x07 maps to dword 0x04, high half (shift 16): preserves command word.
    assert_eq!(merge_config_u16(0xF910_0407, 0x07, 0x2000), 0x2000_0407);
    // Non-0x04 odd offsets perform normal RMW on their halfword.
    assert_eq!(merge_config_u16(0x1234_5678, 0x51, 0xABCD), 0x1234_ABCD);
    assert_eq!(merge_config_u16(0x1234_5678, 0x53, 0xABCD), 0xABCD_5678);
}

#[test]
fn bar_sizing_command_masks_disable_restore_and_preserve_rw1c_status() {
    let initial_status: u16 = PCI_STATUS_RW1C_STD | PCI_STATUS_CAP_LIST;
    let initial_cmd: u16 = 0x0407; // IO + Mem + Bus Master + INTx Disable
    let initial_dword: u32 = ((initial_status as u32) << 16) | (initial_cmd as u32);

    // Exact mask equivalence with `hardware/pci.rs:90` (`cmd & 0x0000_fffc`)
    // and `hardware/pci.rs:159` (`cmd & 0x0000_ffff`).
    assert_eq!(command_disable_io_mem(initial_dword), 0x0000_0404);
    assert_eq!(command_disable_io_mem(0xFFFF_FFFF), 0x0000_FFFC);
    assert_eq!(command_restore(initial_dword), 0x0000_0407);
    assert_eq!(command_restore(0xFFFF_FFFF), 0x0000_FFFF);

    // End-to-end BAR-sizing sequence on a fixture where all status bits are RW1C.
    let mut cfg = FakePciConfigSpace::new(0xFFFF);
    cfg.set_raw_dword(0x04, initial_dword);
    cfg.set_raw_dword(0x10, 0xFE00_0000);

    let saved = cfg.read_u32(0x04);
    cfg.write_u32(0x04, command_disable_io_mem(saved));
    assert_eq!(cfg.writes.last().copied(), Some((0x04, 0x0000_0404)));
    assert_eq!(cfg.read_u32(0x04) & (CMD_IO_SPACE | CMD_MEM_SPACE), 0);
    assert_eq!(cfg.read_u16(0x04), 0x0404);
    assert_eq!(
        cfg.read_u16(0x06),
        initial_status,
        "BAR-sizing disable write must not clear RW1C status bits"
    );

    // Simulate BAR0 probe & restore while decode is disabled.
    let bar0 = cfg.read_u32(0x10);
    cfg.write_u32(0x10, 0xFFFF_FFFF);
    cfg.write_u32(0x10, bar0);

    cfg.write_u32(0x04, command_restore(saved));
    assert_eq!(cfg.writes.last().copied(), Some((0x04, 0x0000_0407)));
    assert_eq!(cfg.read_u16(0x04), initial_cmd);
    assert_eq!(
        cfg.read_u16(0x06),
        initial_status,
        "BAR-sizing restore write must not clear RW1C status bits"
    );
}

#[test]
fn enable_memory_bus_master_and_virtio_bar_masks_zero_status_half() {
    let initial_status: u16 = PCI_STATUS_RW1C_STD | PCI_STATUS_CAP_LIST;
    let initial_cmd: u16 = 0x0403; // IO + Mem + INTx Disable (Bus Master off)
    let initial_dword: u32 = ((initial_status as u32) << 16) | (initial_cmd as u32);

    // Direct helper checks matching `storage/virtio_pci.rs:196,218` and
    // `hardware/pci.rs:257`.
    assert_eq!(command_disable_mem(initial_dword), 0x0000_0401);
    assert_eq!(command_disable_mem(0xFFFF_FFFF), 0x0000_FFFD);
    assert_eq!(command_enable_mem_bus_master(initial_dword), 0x0000_0407);
    assert_eq!(command_enable_mem_bus_master(0xFFFF_0000), 0x0000_0006);

    // End-to-end VirtioPciDevice::resolve command sequence.
    let mut cfg = FakePciConfigSpace::new(PCI_STATUS_RW1C_STD);
    cfg.set_raw_dword(0x04, initial_dword);

    let cmd = cfg.read_u32(0x04);
    assert_ne!((cmd >> 16) & (PCI_STATUS_CAP_LIST as u32), 0);

    cfg.write_u32(0x04, command_disable_mem(cmd));
    assert_eq!(cfg.writes.last().copied(), Some((0x04, 0x0000_0401)));
    assert_eq!(cfg.read_u32(0x04) & CMD_MEM_SPACE, 0);
    assert_ne!(cfg.read_u32(0x04) & CMD_IO_SPACE, 0);
    assert_eq!(cfg.read_u16(0x06), initial_status);

    cfg.write_u32(0x04, command_enable_mem_bus_master(cmd));
    assert_eq!(cfg.writes.last().copied(), Some((0x04, 0x0000_0407)));
    assert_eq!(
        cfg.read_u32(0x04) & (CMD_MEM_SPACE | CMD_BUS_MASTER),
        CMD_MEM_SPACE | CMD_BUS_MASTER
    );
    assert_eq!(cfg.read_u16(0x04), 0x0407);
    assert_eq!(cfg.read_u16(0x06), initial_status);
}

#[test]
fn upper_status_patterns_never_leak_across_command_helpers() {
    assert_eq!(CMD_IO_SPACE, 1 << 0);
    assert_eq!(CMD_MEM_SPACE, 1 << 1);
    assert_eq!(CMD_BUS_MASTER, 1 << 2);

    let statuses: [u16; 9] = [
        0x0000,
        0x0001,
        PCI_STATUS_CAP_LIST,
        0x0100,
        0x8000,
        PCI_STATUS_RW1C_STD,
        PCI_STATUS_RW1C_STD | PCI_STATUS_CAP_LIST,
        0xA55A,
        0xFFFF,
    ];
    let commands: [u16; 8] = [
        0x0000, 0x0001, 0x0002, 0x0003, 0x0004, 0x0007, 0x0407, 0xFFFF,
    ];
    let replacements: [u16; 4] = [0x0000, 0x0007, 0x0407, 0xFFFF];

    for status in statuses {
        for cmd in commands {
            let dword = ((status as u32) << 16) | (cmd as u32);

            let disabled_io_mem = command_disable_io_mem(dword);
            assert_eq!(disabled_io_mem >> 16, 0);
            assert_eq!(disabled_io_mem, (cmd as u32) & 0x0000_fffc);

            let restored = command_restore(dword);
            assert_eq!(restored >> 16, 0);
            assert_eq!(restored, cmd as u32);

            let disabled_mem = command_disable_mem(dword);
            assert_eq!(disabled_mem >> 16, 0);
            assert_eq!(disabled_mem, (cmd as u32) & !CMD_MEM_SPACE);

            let enabled = command_enable_mem_bus_master(dword);
            assert_eq!(enabled >> 16, 0);
            assert_eq!(enabled, (cmd as u32) | CMD_MEM_SPACE | CMD_BUS_MASTER);

            for val in replacements {
                let merged_cmd = merge_config_u16(dword, 0x04, val);
                assert_eq!(merged_cmd >> 16, 0);
                assert_eq!(merged_cmd, val as u32);

                let merged_status = merge_config_u16(dword, 0x06, val);
                assert_eq!(merged_status, ((val as u32) << 16) | (cmd as u32));
            }
        }
    }
}
