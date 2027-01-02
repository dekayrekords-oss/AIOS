//! Which boot the machine asked for (DESKTOP-boot).
//!
//! A desktop boot skips the self-test battery and starts the session right
//! after init; every other boot is exactly today's, battery first. The switch
//! is QEMU's `fw_cfg`: `xtask` adds
//! `-fw_cfg name=opt/aios.boot,string=desktop` for a profile whose `boot` is
//! `desktop`, and adds nothing at all for every other profile — so a machine
//! that was never asked keeps a byte-identical command line and the battery.
//!
//! The read is a pure function of a byte port ([`FwCfgPort`]), so the host
//! tests drive the whole path — signature, directory scan, selector, value —
//! against a fake port with no device and no guest. [`IoPort`] is the only part
//! that touches hardware, and it is compiled for x86_64 only.
//!
//! **Real hardware is left alone.** Ports `0x510`/`0x511` are QEMU's, and on a
//! machine that has no `fw_cfg` they belong to something else. The reader
//! therefore spends one select and four reads on QEMU's four-byte signature
//! first and stops there when it is absent, so a bare-metal boot is never
//! poked past that one select.
//!
//! Rules for this file, because it is compiled into the host test crate
//! through `#[path]` and it runs on the boot path *before* the battery:
//!
//! * no `crate::` item and no allocator — the host tests compile it as-is;
//! * no test marker of any kind: the tree guard that prices the battery's
//!   tally seed counts the literal windows opened by every module the boot
//!   path names before the battery, and a marker here would move that count;
//! * an unreadable, absent, truncated or unrecognised item means
//!   [`BootMode::Selftest`], because a machine that was not clearly asked must
//!   boot exactly as it did before.

/// Which boot the machine asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BootMode {
    /// The self-test battery, then the desktop session. Every profile today.
    Selftest,
    /// No battery: the desktop session starts right after init.
    Desktop,
}

impl BootMode {
    /// The name this mode prints on serial.
    pub const fn name(self) -> &'static str {
        match self {
            BootMode::Selftest => "selftest",
            BootMode::Desktop => "desktop",
        }
    }

    /// Whether the self-test battery runs on this boot.
    pub const fn runs_the_battery(self) -> bool {
        matches!(self, BootMode::Selftest)
    }

    /// Read a mode out of the bytes of the `fw_cfg` item.
    ///
    /// `desktop` — in any ASCII case, with surrounding whitespace and NUL
    /// padding ignored — asks for a desktop boot. Everything else keeps the
    /// battery: an empty item, a truncated one, or one that says something
    /// this kernel does not know.
    #[allow(dead_code)]
    pub fn parse(bytes: &[u8]) -> BootMode {
        if trim_blanks(bytes).eq_ignore_ascii_case(DESKTOP_TOKEN.as_bytes()) {
            BootMode::Desktop
        } else {
            BootMode::Selftest
        }
    }
}

/// Result of inspecting QEMU `fw_cfg` for `opt/aios.boot`.
///
/// Separates normal absence (no `opt/aios.boot` item, or hardware without QEMU
/// `fw_cfg`) from an explicit token or an unreadable/invalid selector so builds
/// with a desktop normal boot still preserve explicit `selftest` and fail
/// closed on unknown or malformed selectors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BootSelector {
    /// No `opt/aios.boot` item was supplied. Resolves to the caller's normal mode.
    Normal,
    /// An explicit `opt/aios.boot` item requested a recognised mode (`desktop` or `selftest`).
    Explicit(BootMode),
    /// An unreadable `fw_cfg` directory, an oversized `opt/aios.boot` item, or
    /// an explicit `opt/aios.boot` with an empty or unknown token. Always fails
    /// closed to [`BootMode::Selftest`].
    Invalid,
}

impl BootSelector {
    /// Parse the raw bytes of an explicit `opt/aios.boot` item.
    pub fn parse_explicit(bytes: &[u8]) -> Self {
        let token = trim_blanks(bytes);
        if token.eq_ignore_ascii_case(DESKTOP_TOKEN.as_bytes()) {
            Self::Explicit(BootMode::Desktop)
        } else if token.eq_ignore_ascii_case(SELFTEST_TOKEN.as_bytes()) {
            Self::Explicit(BootMode::Selftest)
        } else {
            Self::Invalid
        }
    }

    /// Resolve this selector against `normal` (the mode used when no explicit
    /// `opt/aios.boot` item was supplied).
    pub const fn resolve(self, normal: BootMode) -> BootMode {
        match self {
            Self::Normal => normal,
            Self::Explicit(mode) => mode,
            Self::Invalid => BootMode::Selftest,
        }
    }
}

/// Trim NUL and ASCII whitespace padding from a `fw_cfg` token.
fn trim_blanks(bytes: &[u8]) -> &[u8] {
    let mut start = 0usize;
    let mut end = bytes.len();
    while start < end && is_blank(bytes[start]) {
        start += 1;
    }
    while end > start && is_blank(bytes[end - 1]) {
        end -= 1;
    }
    &bytes[start..end]
}

/// Whether a byte is padding around the token.
const fn is_blank(byte: u8) -> bool {
    byte == 0 || byte == b' ' || byte == b'\t' || byte == b'\r' || byte == b'\n'
}

/// The `fw_cfg` item that carries the boot mode. `xtask` writes the same name
/// into the QEMU command line; a host test holds the two together.
pub const BOOT_ITEM: &str = "opt/aios.boot";

/// The value that asks for a desktop boot.
pub const DESKTOP_TOKEN: &str = "desktop";

/// The value that explicitly asks for the self-test battery.
pub const SELFTEST_TOKEN: &str = "selftest";

/// The key that answers with QEMU's four-byte signature. Reading it is the
/// whole of the presence check: a machine that is not QEMU answers with
/// something else, and the reader stops there without touching the port again.
pub const SIGNATURE_SELECT: u16 = 0x0000;

/// What a real `fw_cfg` answers with at [`SIGNATURE_SELECT`].
pub const SIGNATURE: [u8; 4] = *b"QEMU";

/// QEMU's `fw_cfg` file directory.
pub const FILE_DIR_SELECT: u16 = 0x19;

/// The lowest selector a file entry can carry (`FW_CFG_FILE_FIRST`).
pub const FILE_SELECT_FIRST: u32 = 0x20;

/// The longest item value this reader will look at. The boot item is one
/// word; anything longer is not a boot mode.
pub const MAX_VALUE_LEN: u32 = 64;

/// The most directory entries this reader will walk.
pub const MAX_FILES: u32 = 256;

/// An upper bound on one directory entry, so the scan is bounded whatever
/// stride a QEMU build uses for the fixed part of an entry.
pub const MAX_STRIDE: u32 = 128;

/// How long a run of zero bytes has to be before the scan decides it is past
/// the end of the directory. Longer than any entry's padding can be, and
/// longer than a whole entry of zeros, so a wide entry is still walked to its
/// end; short enough that a machine without the item costs a bounded number of
/// port reads rather than the whole budget.
const ZERO_RUN_LIMIT: usize = 2 * MAX_STRIDE as usize;

/// Bytes in front of a name in a directory entry: the item's size (four
/// bytes), its selector (two) and two reserved bytes. The entry QEMU
/// documents is 64 bytes in all -- 4 + 2 + 2 + a 56-byte NUL-padded name.
const HEAD: usize = 8;

/// The documented length of the name field.
const NAME_FIELD: usize = 56;

/// The sliding window: the head bytes, the longest name, and its NUL.
const WINDOW: usize = HEAD + NAME_FIELD + 1;

/// One entry of the `fw_cfg` file directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FwCfgFile {
    /// The selector that reads this item's bytes.
    pub select: u32,
    /// How many bytes the item holds.
    pub size: u32,
}

/// The byte port behind `fw_cfg`: select a key, then read its bytes in order.
pub trait FwCfgPort {
    /// Latch the key the following reads come from.
    fn select(&mut self, key: u16);
    /// The next byte of the selected item. Past the end, QEMU reads zeros.
    fn read_byte(&mut self) -> u8;
}

/// Read a big-endian `u32` from the port.
fn read_be32<P: FwCfgPort>(port: &mut P) -> u32 {
    let mut value = 0u32;
    for _ in 0..4 {
        value = (value << 8) | u32::from(port.read_byte());
    }
    value
}

/// A big-endian `u32` out of a byte slice.
fn be32(bytes: &[u8]) -> u32 {
    let mut value = 0u32;
    for byte in bytes.iter().take(4) {
        value = (value << 8) | u32::from(*byte);
    }
    value
}

/// A big-endian `u16` out of a byte slice, as a `u32` for comparisons.
fn be16(bytes: &[u8]) -> u32 {
    let mut value = 0u32;
    for byte in bytes.iter().take(2) {
        value = (value << 8) | u32::from(*byte);
    }
    value
}

enum FileScan {
    Found(FwCfgFile),
    Absent,
    Invalid,
}

fn scan_file<P: FwCfgPort>(port: &mut P, name: &str) -> FileScan {
    let want = name.as_bytes();
    if want.is_empty() || want.len() > NAME_FIELD {
        return FileScan::Invalid;
    }

    port.select(FILE_DIR_SELECT);
    let count = read_be32(port);
    if count == 0 {
        return FileScan::Absent;
    }
    if count > MAX_FILES {
        return FileScan::Invalid;
    }

    let mut window = [0u8; WINDOW];
    let mut filled = 0usize;
    let mut zeros = 0usize;
    let mut saw_oversized = false;
    let budget = count * MAX_STRIDE;
    for _ in 0..budget {
        let byte = port.read_byte();
        if byte == 0 {
            zeros += 1;
        } else {
            zeros = 0;
        }
        if zeros >= ZERO_RUN_LIMIT {
            // Past the end of the directory. An entry's head is never all
            // zeros -- its selector is at least FILE_SELECT_FIRST -- so a run
            // this long is the padding after the last name, or the zeros QEMU
            // reads once an item is exhausted. Either way there is nothing
            // left to find, and reading on would only cost port accesses.
            break;
        }
        if filled < WINDOW {
            window[filled] = byte;
            filled += 1;
        } else {
            window.copy_within(1.., 0);
            window[WINDOW - 1] = byte;
            filled += 1;
        }

        // The newest byte is the candidate NUL that ends a name; the name
        // sits in front of it and the entry's head in front of that. Before
        // the window is full the indices are positions in the directory, so a
        // directory shorter than the window is read the same way.
        let nul_at = core::cmp::min(filled, WINDOW) - 1;
        if nul_at < want.len() + HEAD {
            continue;
        }
        let name_at = nul_at - want.len();
        let head_at = name_at - HEAD;
        if &window[name_at..nul_at] != want || window[nul_at] != 0 {
            continue;
        }

        let size = be32(&window[head_at..head_at + 4]);
        let select = be16(&window[head_at + 4..head_at + 6]);
        let reserved = be16(&window[head_at + 6..head_at + 8]);
        if select < FILE_SELECT_FIRST || reserved != 0 {
            continue;
        }
        if size > MAX_VALUE_LEN {
            saw_oversized = true;
            continue;
        }
        return FileScan::Found(FwCfgFile { select, size });
    }
    if saw_oversized {
        FileScan::Invalid
    } else {
        FileScan::Absent
    }
}

/// Find `name` in the `fw_cfg` file directory.
///
/// The directory is a count followed by entries of `size` (four bytes),
/// `select` (two), two reserved bytes and a NUL-padded name — 64 bytes an
/// entry as QEMU documents it. The stride between entries is *not* assumed:
/// the scan looks for the name itself and takes the bytes in front of it, so a
/// build that pads an entry wider reads the same. That is why this walks a
/// sliding window instead of parsing fixed-size records.
///
/// A name whose head is out of range is not this item — a directory can hold
/// an entry whose name merely ends with ours, and the bytes in front of it
/// then belong to another entry — so the scan keeps looking instead of
/// guessing a selector.
#[allow(dead_code)]
pub fn find_file<P: FwCfgPort>(port: &mut P, name: &str) -> Option<FwCfgFile> {
    match scan_file(port, name) {
        FileScan::Found(file) => Some(file),
        FileScan::Absent | FileScan::Invalid => None,
    }
}

/// Whether this port is QEMU's `fw_cfg`.
///
/// One select and four reads, and nothing else: on hardware that has no such
/// device the answer is not `QEMU`, and the caller must not go on to walk a
/// directory that is not there.
pub fn has_signature<P: FwCfgPort>(port: &mut P) -> bool {
    port.select(SIGNATURE_SELECT);
    let mut signature = [0u8; 4];
    for byte in signature.iter_mut() {
        *byte = port.read_byte();
    }
    signature == SIGNATURE
}

/// Inspect `fw_cfg` for `opt/aios.boot`, distinguishing normal absence from an
/// explicit selector or an unreadable/invalid directory or item.
pub fn read_selector<P: FwCfgPort>(port: &mut P) -> BootSelector {
    if !has_signature(port) {
        return BootSelector::Normal;
    }
    let file = match scan_file(port, BOOT_ITEM) {
        FileScan::Found(file) => file,
        FileScan::Absent => return BootSelector::Normal,
        FileScan::Invalid => return BootSelector::Invalid,
    };
    port.select(file.select as u16);
    let mut value = [0u8; MAX_VALUE_LEN as usize];
    let len = file.size as usize;
    for slot in value.iter_mut().take(len) {
        *slot = port.read_byte();
    }
    BootSelector::parse_explicit(&value[..len])
}

/// The boot mode this machine asked for, using `normal` when no `opt/aios.boot`
/// item was supplied.
///
/// Explicit `desktop` or `selftest` overrides `normal`. Any unknown or empty
/// explicit selector, oversized item, or unreadable directory fails closed to
/// [`BootMode::Selftest`].
#[allow(dead_code)]
pub fn read_mode_with_default<P: FwCfgPort>(port: &mut P, normal: BootMode) -> BootMode {
    read_selector(port).resolve(normal)
}

/// The boot mode this machine asked for.
///
/// A machine that carries no [`BOOT_ITEM`], one whose `fw_cfg` is not QEMU's,
/// or one that cannot be read, boots the battery exactly as before.
#[allow(dead_code)]
pub fn read_mode<P: FwCfgPort>(port: &mut P) -> BootMode {
    read_mode_with_default(port, BootMode::Selftest)
}

/// The real `fw_cfg` ports: QEMU's legacy I/O interface.
#[cfg(target_arch = "x86_64")]
pub struct IoPort;

#[cfg(target_arch = "x86_64")]
impl FwCfgPort for IoPort {
    fn select(&mut self, key: u16) {
        // SAFETY: port 0x510 is QEMU's fw_cfg selector. A 16-bit write latches
        // the key and nothing else; the kernel owns the port from here on.
        unsafe {
            core::arch::asm!(
                "out dx, ax",
                in("dx") 0x510u16,
                in("ax") key,
                options(nomem, nostack, preserves_flags)
            );
        }
    }

    fn read_byte(&mut self) -> u8 {
        let value: u8;
        // SAFETY: port 0x511 is QEMU's fw_cfg data port. A byte read returns
        // the next byte of the selected item.
        unsafe {
            core::arch::asm!(
                "in al, dx",
                out("al") value,
                in("dx") 0x511u16,
                options(nomem, nostack, preserves_flags)
            );
        }
        value
    }
}

/// The boot mode of this machine, read from QEMU's `fw_cfg`.
#[cfg(target_arch = "x86_64")]
#[allow(dead_code)]
pub fn boot_mode() -> BootMode {
    read_mode(&mut IoPort)
}

/// The normal-vs-explicit `fw_cfg` boot selector of this machine.
#[cfg(target_arch = "x86_64")]
#[allow(dead_code)]
pub fn boot_selector() -> BootSelector {
    read_selector(&mut IoPort)
}
