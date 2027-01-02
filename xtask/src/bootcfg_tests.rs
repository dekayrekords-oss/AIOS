//! Host tests for the boot mode the machine asks for (DESKTOP-boot).
//!
//! `kernel/src/bootcfg.rs` is pure apart from the two `fw_cfg` ports, which
//! are compiled for x86_64 only, so the whole read — directory scan,
//! selector, value — is driven here against a fake port. The fake serves
//! exactly what QEMU serves: a file directory at selector `0x19`, an item per
//! selector, and zeros past the end of an item.
//!
//! The point of the fake is that it can be wrong in the ways a real machine
//! is wrong — no item at all, an empty directory, a name that merely ends
//! with ours, a stride this kernel does not assume — and the boot that comes
//! out is still the safe one: the battery.

#![allow(dead_code)]

#[path = "../../kernel/src/bootcfg.rs"]
pub mod bootcfg;

use bootcfg::{BootMode, FwCfgPort, BOOT_ITEM, DESKTOP_TOKEN, FILE_DIR_SELECT};

/// One entry of a fake `fw_cfg`: a name, the selector that reads it, and the
/// bytes it holds.
struct Item {
    name: String,
    select: u16,
    data: Vec<u8>,
}

impl Item {
    fn new(name: &str, select: u16, data: &[u8]) -> Self {
        Item {
            name: name.to_string(),
            select,
            data: data.to_vec(),
        }
    }
}

/// A fake `fw_cfg` port. It records every key it was asked to select, so a
/// test can prove what a reader did *not* touch.
struct FakePort {
    directory: Vec<u8>,
    items: Vec<Item>,
    /// What key `0x0000` answers with. A real `fw_cfg` answers `QEMU`; a port
    /// built without a signature stands for hardware that has no such device.
    signature: Option<[u8; 4]>,
    current: Vec<u8>,
    offset: usize,
    selects: Vec<u16>,
}

impl FakePort {
    /// A port serving `items` in a directory whose entries are `stride` bytes
    /// apart. The entry QEMU documents is 64 bytes: the item's size (four
    /// bytes, big-endian), its selector (two), two reserved bytes and a
    /// 56-byte NUL-padded name. The scan must not depend on the stride.
    fn new(items: Vec<Item>, stride: usize) -> Self {
        let mut directory = Vec::new();
        directory.extend_from_slice(&(items.len() as u32).to_be_bytes());
        for item in &items {
            let mut entry = vec![0u8; stride];
            entry[0..4].copy_from_slice(&(item.data.len() as u32).to_be_bytes());
            entry[4..6].copy_from_slice(&item.select.to_be_bytes());
            let name = item.name.as_bytes();
            entry[8..8 + name.len()].copy_from_slice(name);
            directory.extend_from_slice(&entry);
        }
        FakePort {
            directory,
            items,
            signature: Some(bootcfg::SIGNATURE),
            current: Vec::new(),
            offset: 0,
            selects: Vec::new(),
        }
    }

    /// The same port on a machine that has no `fw_cfg` at all.
    fn without_signature(mut self) -> Self {
        self.signature = None;
        self
    }

    /// Every key this port was asked to select, in order.
    fn selects(&self) -> &[u16] {
        &self.selects
    }

    /// A port carrying the items a real OVMF machine carries, plus ours.
    fn with_boot_item(value: &[u8]) -> Self {
        Self::new(
            vec![
                Item::new("etc/reserved/endianness", 0x20, b"little"),
                Item::new("etc/e820", 0x21, &[0u8; 8]),
                Item::new(BOOT_ITEM, 0x22, value),
                Item::new("opt/org.qemu/boot", 0x23, b"ok"),
            ],
            64,
        )
    }
}

impl FwCfgPort for FakePort {
    fn select(&mut self, key: u16) {
        self.selects.push(key);
        self.offset = 0;
        self.current = if key == bootcfg::SIGNATURE_SELECT {
            self.signature.map(|s| s.to_vec()).unwrap_or_default()
        } else if key == FILE_DIR_SELECT {
            self.directory.clone()
        } else {
            self.items
                .iter()
                .find(|item| item.select == key)
                .map(|item| item.data.clone())
                .unwrap_or_default()
        };
    }

    fn read_byte(&mut self) -> u8 {
        let byte = self.current.get(self.offset).copied().unwrap_or(0);
        self.offset += 1;
        byte
    }
}

/// Hardware that has no `fw_cfg` is left alone: one select for the signature,
/// four reads, and nothing else. A reader that went on to walk a directory
/// would be poking ports that belong to something else on a real machine.
#[test]
fn a_port_without_the_qemu_signature_is_never_walked() {
    let mut port = FakePort::with_boot_item(b"desktop").without_signature();
    assert_eq!(bootcfg::read_mode(&mut port), BootMode::Selftest);
    assert_eq!(
        port.selects(),
        &[bootcfg::SIGNATURE_SELECT],
        "a machine with no fw_cfg must be touched exactly once"
    );
}

/// A signature that is not QEMU's is as good as none: the port belongs to
/// something else, whatever it answers with.
#[test]
fn a_signature_that_is_not_qemus_stops_the_read() {
    for other in [*b"qemu", *b"BIOS", [0u8; 4]] {
        let mut port = FakePort::with_boot_item(b"desktop");
        port.signature = Some(other);
        assert_eq!(
            bootcfg::read_mode(&mut port),
            BootMode::Selftest,
            "{other:?} must stop the read"
        );
        assert_eq!(port.selects(), &[bootcfg::SIGNATURE_SELECT]);
    }
}

/// The signature is read before anything else, so a real machine's first and
/// only select is the one that cannot disturb it.
#[test]
fn the_signature_is_read_before_the_directory() {
    let mut port = FakePort::with_boot_item(b"desktop");
    assert_eq!(bootcfg::read_mode(&mut port), BootMode::Desktop);
    assert_eq!(port.selects()[0], bootcfg::SIGNATURE_SELECT);
    assert!(port.selects().contains(&FILE_DIR_SELECT));
    assert!(bootcfg::has_signature(&mut port));
}

/// The item the guest reads is the item the harness writes: one name, one
/// token, on both sides of the QEMU command line.
#[test]
fn the_kernel_and_the_harness_name_the_same_item() {
    assert_eq!(BOOT_ITEM, crate::qemu::BOOT_FW_CFG_NAME);
    assert_eq!(DESKTOP_TOKEN, crate::qemu::BOOT_FW_CFG_DESKTOP);
}

/// A machine that was never asked boots the battery: the item is absent, and
/// so is every other way of asking.
#[test]
fn a_machine_that_was_never_asked_boots_the_battery() {
    let mut port = FakePort::new(
        vec![
            Item::new("etc/reserved/endianness", 0x20, b"little"),
            Item::new("opt/org.qemu/boot", 0x21, b"ok"),
        ],
        64,
    );
    assert_eq!(bootcfg::read_mode(&mut port), BootMode::Selftest);
}

/// A directory with no entries at all is not a desktop boot.
#[test]
fn an_empty_directory_boots_the_battery() {
    let mut port = FakePort::new(Vec::new(), 64);
    assert_eq!(bootcfg::read_mode(&mut port), BootMode::Selftest);
}

/// The item is found among the entries a real machine carries, and its value
/// asks for the desktop boot.
#[test]
fn the_desktop_item_is_found_among_the_machines_own_entries() {
    let mut port = FakePort::with_boot_item(b"desktop");
    assert_eq!(bootcfg::read_mode(&mut port), BootMode::Desktop);
}

/// The scan takes the bytes in front of the name, so it does not care how
/// wide an entry is: the documented 64 bytes and a build that pads an entry
/// wider read the same item.
#[test]
fn the_scan_does_not_assume_the_entry_stride() {
    for stride in [64usize, 72, 128] {
        let mut port = FakePort::new(
            vec![
                Item::new("etc/e820", 0x20, &[0u8; 4]),
                Item::new(BOOT_ITEM, 0x21, b"desktop"),
                Item::new("opt/org.qemu/boot", 0x22, b"ok"),
            ],
            stride,
        );
        assert_eq!(
            bootcfg::read_mode(&mut port),
            BootMode::Desktop,
            "stride {stride} must read the same boot"
        );
    }
}

/// A directory that holds a name which merely *ends* with ours must not stop
/// the scan: the bytes in front of that name belong to another entry, so its
/// head is not an entry's, and the real item follows it.
#[test]
fn a_name_that_merely_ends_with_ours_does_not_hide_the_real_item() {
    let mut port = FakePort::new(
        vec![
            Item::new("xopt/aios.boot", 0x20, b"desktop"),
            Item::new(BOOT_ITEM, 0x21, b"desktop"),
        ],
        64,
    );
    assert_eq!(bootcfg::read_mode(&mut port), BootMode::Desktop);
}

/// An entry whose head cannot be an entry — a selector below the first file
/// selector, or a size longer than any boot mode — is never read.
#[test]
fn an_entry_that_cannot_be_an_entry_is_never_read() {
    let mut port = FakePort::new(
        vec![
            // select 0x10 is below FW_CFG_FILE_FIRST; the head belongs to the
            // previous entry's name padding.
            Item::new(BOOT_ITEM, 0x10, b"desktop"),
        ],
        64,
    );
    assert_eq!(bootcfg::read_mode(&mut port), BootMode::Selftest);

    let mut port = FakePort::new(vec![Item::new(BOOT_ITEM, 0x20, &vec![b'd'; 200])], 64);
    assert_eq!(bootcfg::read_mode(&mut port), BootMode::Selftest);
}

/// A directory claiming more entries than any machine carries is refused
/// rather than walked: the count is the only thing bounding the scan.
#[test]
fn a_directory_with_too_many_entries_is_refused() {
    let mut port = FakePort::with_boot_item(b"desktop");
    port.directory[0..4].copy_from_slice(&(bootcfg::MAX_FILES + 1).to_be_bytes());
    assert_eq!(bootcfg::read_mode(&mut port), BootMode::Selftest);
}

/// A selector the directory names but no item serves reads zeros, which is
/// not a boot mode.
#[test]
fn an_item_that_reads_back_empty_boots_the_battery() {
    let mut port = FakePort::new(vec![Item::new(BOOT_ITEM, 0x21, b"")], 64);
    assert_eq!(bootcfg::read_mode(&mut port), BootMode::Selftest);
}

/// Only the word `desktop` asks for a desktop boot. Anything else — another
/// mode's name, a truncated word, a longer word, a value with no token at all
/// — keeps the battery, because a machine that was not clearly asked must
/// boot exactly as it did before.
#[test]
fn only_the_desktop_token_asks_for_a_desktop_boot() {
    for value in [
        &b""[..],
        b"selftest",
        b"deskt",
        b"desktopx",
        b"desk top",
        b"selftest desktop",
        b"\xff\xfe",
    ] {
        let mut port = FakePort::with_boot_item(value);
        assert_eq!(
            bootcfg::read_mode(&mut port),
            BootMode::Selftest,
            "{value:?} must not ask for a desktop boot"
        );
    }
}

/// The token is read the way a machine writes it: padded with NULs, wrapped
/// in whitespace, in either ASCII case.
#[test]
fn the_token_is_read_through_its_padding() {
    for value in [
        &b"desktop"[..],
        b"desktop\0",
        b"\0desktop\0",
        b"  desktop\n",
        b"DESKTOP",
        b"Desktop",
    ] {
        let mut port = FakePort::with_boot_item(value);
        assert_eq!(
            bootcfg::read_mode(&mut port),
            BootMode::Desktop,
            "{value:?} must ask for a desktop boot"
        );
    }
}

/// The mode reports itself the way the boot path uses it.
#[test]
fn the_mode_reports_itself_the_way_the_boot_path_uses_it() {
    assert!(BootMode::Selftest.runs_the_battery());
    assert!(!BootMode::Desktop.runs_the_battery());
    assert_eq!(BootMode::Selftest.name(), "selftest");
    assert_eq!(BootMode::Desktop.name(), "desktop");
    assert_eq!(BootMode::parse(b"desktop"), BootMode::Desktop);
    assert_eq!(BootMode::parse(b"selftest"), BootMode::Selftest);
}

/// Normal QEMU without `opt/aios.boot` (or with an empty directory) produces
/// `BootSelector::Normal`, which selects desktop under unified-desktop while
/// keeping selftest under the legacy default.
#[test]
fn normal_qemu_without_boot_item_follows_caller_default() {
    let mut port = FakePort::new(
        vec![
            Item::new("etc/reserved/endianness", 0x20, b"little"),
            Item::new("opt/org.qemu/boot", 0x21, b"ok"),
        ],
        64,
    );
    assert_eq!(bootcfg::read_selector(&mut port), bootcfg::BootSelector::Normal);
    assert_eq!(
        bootcfg::read_mode_with_default(&mut port, BootMode::Desktop),
        BootMode::Desktop
    );
    assert_eq!(
        bootcfg::read_mode_with_default(&mut port, BootMode::Selftest),
        BootMode::Selftest
    );

    let mut empty = FakePort::new(Vec::new(), 64);
    assert_eq!(
        bootcfg::read_selector(&mut empty),
        bootcfg::BootSelector::Normal
    );
    assert_eq!(
        bootcfg::read_mode_with_default(&mut empty, BootMode::Desktop),
        BootMode::Desktop
    );
    assert_eq!(bootcfg::read_mode(&mut empty), BootMode::Selftest);
}

/// Hardware without QEMU's `fw_cfg` signature is still touched only once (for
/// the signature) and resolves as a normal boot without walking the directory.
#[test]
fn selector_without_qemu_signature_stops_after_signature_and_uses_default() {
    let mut port = FakePort::with_boot_item(b"selftest").without_signature();
    assert_eq!(
        bootcfg::read_mode_with_default(&mut port, BootMode::Desktop),
        BootMode::Desktop
    );
    assert_eq!(port.selects(), &[bootcfg::SIGNATURE_SELECT]);

    for other in [*b"qemu", *b"BIOS", [0u8; 4]] {
        let mut port = FakePort::with_boot_item(b"selftest");
        port.signature = Some(other);
        assert_eq!(
            bootcfg::read_selector(&mut port),
            bootcfg::BootSelector::Normal
        );
        assert_eq!(port.selects(), &[bootcfg::SIGNATURE_SELECT]);
        assert_eq!(bootcfg::read_mode(&mut port), BootMode::Selftest);
    }
}

/// Explicit `desktop` and `selftest` tokens always override the normal default
/// regardless of ASCII case, padding, or entry stride.
#[test]
fn explicit_desktop_and_selftest_override_normal_default() {
    for value in [
        &b"desktop"[..],
        b"desktop\0",
        b"\0desktop\0",
        b"  desktop\n",
        b"DESKTOP",
        b"Desktop",
    ] {
        let mut port = FakePort::with_boot_item(value);
        assert_eq!(
            bootcfg::read_selector(&mut port),
            bootcfg::BootSelector::Explicit(BootMode::Desktop),
            "{value:?} must parse as explicit desktop"
        );
        assert_eq!(
            bootcfg::read_mode_with_default(&mut port, BootMode::Desktop),
            BootMode::Desktop
        );
        assert_eq!(
            bootcfg::read_mode_with_default(&mut port, BootMode::Selftest),
            BootMode::Desktop
        );
    }

    for value in [
        &b"selftest"[..],
        b"selftest\0",
        b"\0selftest\0",
        b"  selftest\n",
        b"SELFTEST",
        b"Selftest",
    ] {
        let mut port = FakePort::with_boot_item(value);
        assert_eq!(
            bootcfg::read_selector(&mut port),
            bootcfg::BootSelector::Explicit(BootMode::Selftest),
            "{value:?} must parse as explicit selftest"
        );
        assert_eq!(
            bootcfg::read_mode_with_default(&mut port, BootMode::Desktop),
            BootMode::Selftest
        );
        assert_eq!(
            bootcfg::read_mode_with_default(&mut port, BootMode::Selftest),
            BootMode::Selftest
        );
    }

    for stride in [64usize, 72, 128] {
        let mut port = FakePort::new(
            vec![
                Item::new("etc/e820", 0x20, &[0u8; 4]),
                Item::new(BOOT_ITEM, 0x21, b"selftest"),
                Item::new("opt/org.qemu/boot", 0x22, b"ok"),
            ],
            stride,
        );
        assert_eq!(
            bootcfg::read_mode_with_default(&mut port, BootMode::Desktop),
            BootMode::Selftest,
            "stride {stride} must preserve explicit selftest"
        );
    }
}

/// Unknown, empty, truncated, or malformed explicit selectors always fail
/// closed to `BootMode::Selftest`, even when the normal default is `Desktop`.
#[test]
fn unknown_explicit_or_unreadable_selector_fails_closed_to_selftest() {
    for value in [
        &b""[..],
        b"   \0\n",
        b"deskt",
        b"desktopx",
        b"selftestx",
        b"desk top",
        b"selftest desktop",
        b"unknown",
        b"\xff\xfe",
    ] {
        let mut port = FakePort::with_boot_item(value);
        assert_eq!(
            bootcfg::read_selector(&mut port),
            bootcfg::BootSelector::Invalid,
            "{value:?} must classify as invalid"
        );
        assert_eq!(
            bootcfg::read_mode_with_default(&mut port, BootMode::Desktop),
            BootMode::Selftest,
            "{value:?} must fail closed to selftest"
        );
        assert_eq!(bootcfg::read_mode(&mut port), BootMode::Selftest);
    }

    // Unreadable directory (> MAX_FILES) fails closed even under desktop default.
    let mut too_many = FakePort::with_boot_item(b"desktop");
    too_many.directory[0..4].copy_from_slice(&(bootcfg::MAX_FILES + 1).to_be_bytes());
    assert_eq!(
        bootcfg::read_selector(&mut too_many),
        bootcfg::BootSelector::Invalid
    );
    assert_eq!(
        bootcfg::read_mode_with_default(&mut too_many, BootMode::Desktop),
        BootMode::Selftest
    );

    // Oversized explicit `opt/aios.boot` entry is never read and fails closed.
    let mut oversized = FakePort::new(vec![Item::new(BOOT_ITEM, 0x20, &vec![b'd'; 200])], 64);
    assert_eq!(
        bootcfg::read_selector(&mut oversized),
        bootcfg::BootSelector::Invalid
    );
    assert!(!oversized.selects().contains(&0x20));
    assert_eq!(
        bootcfg::read_mode_with_default(&mut oversized, BootMode::Desktop),
        BootMode::Selftest
    );
}

/// Suffix-only names never impersonate `opt/aios.boot` or hide a real selector.
#[test]
fn suffix_only_name_does_not_trigger_invalid_or_hide_explicit_selftest() {
    let mut suffix_only = FakePort::new(vec![Item::new("xopt/aios.boot", 0x20, b"desktop")], 64);
    assert_eq!(
        bootcfg::read_selector(&mut suffix_only),
        bootcfg::BootSelector::Normal
    );
    assert_eq!(
        bootcfg::read_mode_with_default(&mut suffix_only, BootMode::Desktop),
        BootMode::Desktop
    );

    let mut suffix_empty = FakePort::new(vec![Item::new("xopt/aios.boot", 0x20, b"")], 64);
    assert_eq!(
        bootcfg::read_selector(&mut suffix_empty),
        bootcfg::BootSelector::Normal
    );
    assert_eq!(
        bootcfg::read_mode_with_default(&mut suffix_empty, BootMode::Desktop),
        BootMode::Desktop
    );

    let mut followed = FakePort::new(
        vec![
            Item::new("xopt/aios.boot", 0x20, b"desktop"),
            Item::new(BOOT_ITEM, 0x21, b"selftest"),
        ],
        64,
    );
    assert_eq!(
        bootcfg::read_selector(&mut followed),
        bootcfg::BootSelector::Explicit(BootMode::Selftest)
    );
    assert_eq!(
        bootcfg::read_mode_with_default(&mut followed, BootMode::Desktop),
        BootMode::Selftest
    );
}

/// Resolution table for `BootSelector`.
#[test]
fn boot_selector_resolve_table() {
    use bootcfg::BootSelector;
    assert_eq!(BootSelector::Normal.resolve(BootMode::Desktop), BootMode::Desktop);
    assert_eq!(BootSelector::Normal.resolve(BootMode::Selftest), BootMode::Selftest);
    assert_eq!(
        BootSelector::Explicit(BootMode::Desktop).resolve(BootMode::Selftest),
        BootMode::Desktop
    );
    assert_eq!(
        BootSelector::Explicit(BootMode::Selftest).resolve(BootMode::Desktop),
        BootMode::Selftest
    );
    assert_eq!(BootSelector::Invalid.resolve(BootMode::Desktop), BootMode::Selftest);
    assert_eq!(BootSelector::Invalid.resolve(BootMode::Selftest), BootMode::Selftest);
}
