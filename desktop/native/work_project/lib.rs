//! Connected unified-desktop project volume and local assistant admission.
//!
//! Parses QEMU `fw_cfg` strictly in two passes, enforces desktop-only service
//! admission, verifies a sole modern `virtio-blk` controller at PCI `00:05.0`,
//! and leak-reserves every attached controller so DMA buffers are never reused
//! on refusal or teardown. No unsafe code, no formatting, no generic probing.
#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

use alloc::boxed::Box;
use alloc::vec::Vec;
use aios_storage_block::{BlockDevice, BlockError, BlockInfo, BoxBlockDevice, SyncError};
use work_path::Firmware;
use work_runtime::{Project, Session};
use work_store::{Fault, Owner, Store, SECTORS};

/// The sole PCI bus 0 device slot (`00:05.0`) authorized for a project volume.
pub const SLOT: u32 = 5;

const MODERN: u32 = 0x1042_1af4;
const OLD: u32 = 0x1001_1af4;
const SECTOR_SIZE: u32 = 512;

const SIGNATURE_SELECT: u16 = 0x0000;
const DIR_SELECT: u16 = 0x0019;
const FIRST_FILE_SELECT: u16 = 0x0020;
const SELECT_LIMIT: u16 = 0x4000;
const MAX_FILES: usize = 256;
const MAX_BOOT_VALUE: usize = 64;

const BOOT_KEY: &[u8] = b"opt/aios.boot";
const WORKSPACE_KEY: &[u8] = b"opt/meow.workspace";
const ASSISTANT_KEY: &[u8] = b"opt/aios.assistant";
const OPT_PREFIX: &[u8] = b"opt/";

const DESKTOP_VALUE: &[u8] = b"desktop";
const SELFTEST_VALUE: &[u8] = b"selftest";
const WORKSPACE_PREFIX: &[u8; 11] = b"project-v1-";
const WORKSPACE_LEN: u32 = WORKSPACE_PREFIX.len() as u32 + 32;
const ASSISTANT_VALUE: &[u8; 8] = b"local-v1";
const ASSISTANT_LEN: u32 = ASSISTANT_VALUE.len() as u32;

/// Reason why service admission or durable project opening was refused.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum Refusal {
    /// Malformed `fw_cfg` directory, selector, name, size, payload, or unexpected `opt/` key.
    Firmware,
    /// Service requested outside an approved desktop boot or contradicting `opt/aios.boot`.
    Mode,
    /// `fw_cfg` changed or failed to validate between the two admission passes.
    Changed,
    /// Bus 0 inventory did not match a sole modern `virtio-blk` function at `00:05.0`.
    Inventory,
    /// Attaching the checked `00:05.0` controller failed.
    Attach,
    /// The attached project device is read-only.
    ReadOnly,
    /// Missing flush capability or geometry other than 346 sectors of 512 bytes.
    Features,
    /// Volume identity, label, checksum, I/O, or integrity check failed in `work_store`.
    Volume(Fault),
}

/// Bus zero PCI identification and fixed-slot controller attachment seam.
///
/// Reads identification dwords only until attach. The trusted adapter must
/// enforce the same fixed function (`00:05.0`) and modern device ID at attach
/// time.
pub trait Bus {
    type Unit: BlockDevice + 'static;

    fn identity(&mut self, device: u32, function: u32) -> u32;
    fn attach_slot(&mut self) -> Option<(Self::Unit, bool)>;
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
enum BootTag {
    Absent,
    ExactDesktop,
    ExactSelftest,
    LegacyDesktop,
    LegacySelftest,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
enum BootRaw {
    Absent,
    Bytes { len: u8, data: [u8; MAX_BOOT_VALUE] },
    Oversized(u32),
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
struct BootState {
    tag: BootTag,
    raw: BootRaw,
}

#[derive(Eq, PartialEq)]
struct Snapshot {
    qemu: bool,
    entries: Vec<[u8; 64]>,
    workspace: Option<[u8; 16]>,
    assistant: bool,
    boot: BootState,
}

impl Snapshot {
    fn non_qemu() -> Self {
        Self {
            qemu: false,
            entries: Vec::new(),
            workspace: None,
            assistant: false,
            boot: BootState {
                tag: BootTag::Absent,
                raw: BootRaw::Absent,
            },
        }
    }
}

fn word<const N: usize>(port: &mut impl Firmware) -> [u8; N] {
    core::array::from_fn(|_| port.byte())
}

fn nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
}

const fn is_blank(byte: u8) -> bool {
    matches!(byte, 0 | b' ' | b'\t' | b'\r' | b'\n')
}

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

fn parse_boot(
    port: &mut impl Firmware,
    key: u16,
    size: u32,
    requesting_services: bool,
) -> Result<BootState, Refusal> {
    if requesting_services {
        if size != DESKTOP_VALUE.len() as u32 && size != SELFTEST_VALUE.len() as u32 {
            return Err(Refusal::Firmware);
        }
        port.select(key);
        let len = size as usize;
        let mut data = [0u8; MAX_BOOT_VALUE];
        for slot in &mut data[..len] {
            *slot = port.byte();
        }
        let slice = &data[..len];
        let tag = if slice == DESKTOP_VALUE {
            BootTag::ExactDesktop
        } else if slice == SELFTEST_VALUE {
            BootTag::ExactSelftest
        } else {
            return Err(Refusal::Firmware);
        };
        return Ok(BootState {
            tag,
            raw: BootRaw::Bytes {
                len: len as u8,
                data,
            },
        });
    }

    if size > MAX_BOOT_VALUE as u32 {
        return Ok(BootState {
            tag: BootTag::LegacySelftest,
            raw: BootRaw::Oversized(size),
        });
    }
    port.select(key);
    let len = size as usize;
    let mut data = [0u8; MAX_BOOT_VALUE];
    for slot in &mut data[..len] {
        *slot = port.byte();
    }
    let slice = &data[..len];
    let tag = if slice == DESKTOP_VALUE {
        BootTag::ExactDesktop
    } else if slice == SELFTEST_VALUE {
        BootTag::ExactSelftest
    } else if trim_blanks(slice).eq_ignore_ascii_case(DESKTOP_VALUE) {
        BootTag::LegacyDesktop
    } else {
        BootTag::LegacySelftest
    };
    Ok(BootState {
        tag,
        raw: BootRaw::Bytes {
            len: len as u8,
            data,
        },
    })
}

fn scan(port: &mut impl Firmware) -> Result<Snapshot, Refusal> {
    port.select(SIGNATURE_SELECT);
    if word::<4>(port) != *b"QEMU" {
        return Ok(Snapshot::non_qemu());
    }

    port.select(DIR_SELECT);
    let count_u32 = u32::from_be_bytes(word::<4>(port));
    if count_u32 > MAX_FILES as u32 {
        return Err(Refusal::Firmware);
    }
    let count = count_u32 as usize;

    let mut entries: Vec<[u8; 64]> = Vec::new();
    entries
        .try_reserve_exact(count)
        .map_err(|_| Refusal::Firmware)?;

    let mut workspace: Option<(u16, u32)> = None;
    let mut assistant: Option<(u16, u32)> = None;
    let mut boot: Option<(u16, u32)> = None;
    let mut other_opt = false;

    for _ in 0..count {
        let raw = word::<64>(port);
        let size = u32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]);
        let key = u16::from_be_bytes([raw[4], raw[5]]);
        if !(FIRST_FILE_SELECT..SELECT_LIMIT).contains(&key) || raw[6] != 0 || raw[7] != 0 {
            return Err(Refusal::Firmware);
        }

        let field = &raw[8..64];
        let Some(at) = field.iter().position(|&b| b == 0) else {
            return Err(Refusal::Firmware);
        };
        let name = &field[..at];
        if name.is_empty()
            || !name.iter().all(u8::is_ascii_graphic)
            || field[at..].iter().any(|&b| b != 0)
        {
            return Err(Refusal::Firmware);
        }
        if entries
            .iter()
            .any(|prev| prev[4..6] == raw[4..6] || prev[8..64] == raw[8..64])
        {
            return Err(Refusal::Firmware);
        }

        match name {
            WORKSPACE_KEY => {
                if workspace.replace((key, size)).is_some() {
                    return Err(Refusal::Firmware);
                }
            }
            ASSISTANT_KEY => {
                if assistant.replace((key, size)).is_some() {
                    return Err(Refusal::Firmware);
                }
            }
            BOOT_KEY => {
                if boot.replace((key, size)).is_some() {
                    return Err(Refusal::Firmware);
                }
            }
            _ if name.eq_ignore_ascii_case(WORKSPACE_KEY)
                || name.eq_ignore_ascii_case(ASSISTANT_KEY)
                || name.eq_ignore_ascii_case(BOOT_KEY) =>
            {
                return Err(Refusal::Firmware);
            }
            _ if name.starts_with(OPT_PREFIX) => {
                other_opt = true;
            }
            _ => {}
        }

        entries.push(raw);
    }

    let requesting_services = workspace.is_some() || assistant.is_some();
    if requesting_services && other_opt {
        return Err(Refusal::Firmware);
    }

    let workspace_id = match workspace {
        None => None,
        Some((key, size)) => {
            if size != WORKSPACE_LEN {
                return Err(Refusal::Firmware);
            }
            port.select(key);
            if word::<11>(port) != *WORKSPACE_PREFIX {
                return Err(Refusal::Firmware);
            }
            let mut label = [0u8; 16];
            for slot in &mut label {
                let hi = nibble(port.byte()).ok_or(Refusal::Firmware)?;
                let lo = nibble(port.byte()).ok_or(Refusal::Firmware)?;
                *slot = (hi << 4) | lo;
            }
            if label == [0u8; 16] {
                return Err(Refusal::Firmware);
            }
            Some(label)
        }
    };

    let assistant_on = match assistant {
        None => false,
        Some((key, size)) => {
            if size != ASSISTANT_LEN {
                return Err(Refusal::Firmware);
            }
            port.select(key);
            if word::<8>(port) != *ASSISTANT_VALUE {
                return Err(Refusal::Firmware);
            }
            true
        }
    };

    let boot_state = match boot {
        None => BootState {
            tag: BootTag::Absent,
            raw: BootRaw::Absent,
        },
        Some((key, size)) => parse_boot(port, key, size, requesting_services)?,
    };

    Ok(Snapshot {
        qemu: true,
        entries,
        workspace: workspace_id,
        assistant: assistant_on,
        boot: boot_state,
    })
}

/// First-pass firmware observation awaiting mode confirmation and second-pass
/// stability verification. Move-only.
pub struct Pending(Snapshot);

impl core::fmt::Debug for Pending {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Pending")
            .field("mounted", &self.0.workspace.is_some())
            .field("assistant", &self.0.assistant)
            .finish()
    }
}

/// Move-only one-shot admission ticket for an approved unified desktop boot.
pub struct Ticket {
    workspace: Option<[u8; 16]>,
    assistant: bool,
}

impl core::fmt::Debug for Ticket {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Ticket")
            .field("mounted", &self.mounted())
            .field("assistant", &self.assistant())
            .finish()
    }
}

impl Pending {
    /// Pass 1: parse the QEMU `fw_cfg` directory and service selectors strictly.
    /// Non-QEMU hardware or absence of `opt/` service selectors yields no services.
    pub fn inspect(port: &mut impl Firmware) -> Result<Self, Refusal> {
        scan(port).map(Self)
    }

    /// Pass 2: re-read `fw_cfg` to verify stability and enforce desktop-only
    /// service admission.
    ///
    /// Returns `Ok(Some(Ticket))` for an approved desktop boot, `Ok(None)` for
    /// a selftest boot with no new services requested, or `Err(Refusal)` when
    /// firmware changed, a service was requested outside desktop mode, or the
    /// resolved boot mode contradicted an explicit `opt/aios.boot` selector.
    pub fn confirm(
        self,
        port: &mut impl Firmware,
        desktop: bool,
    ) -> Result<Option<Ticket>, Refusal> {
        let second = scan(port).map_err(|_| Refusal::Changed)?;
        if second != self.0 {
            return Err(Refusal::Changed);
        }

        let requesting_services = self.0.workspace.is_some() || self.0.assistant;
        if requesting_services {
            if !desktop || !matches!(self.0.boot.tag, BootTag::Absent | BootTag::ExactDesktop) {
                return Err(Refusal::Mode);
            }
            return Ok(Some(Ticket {
                workspace: self.0.workspace,
                assistant: self.0.assistant,
            }));
        }

        match (self.0.boot.tag, desktop) {
            (BootTag::Absent | BootTag::ExactDesktop | BootTag::LegacyDesktop, true) => {
                Ok(Some(Ticket {
                    workspace: None,
                    assistant: false,
                }))
            }
            (BootTag::Absent | BootTag::ExactSelftest | BootTag::LegacySelftest, false) => Ok(None),
            _ => Err(Refusal::Mode),
        }
    }
}

fn check(bus: &mut impl Bus) -> Result<(), Refusal> {
    for dev in 0..32 {
        for fun in 0..8 {
            let id = bus.identity(dev, fun);
            let selected = dev == SLOT && fun == 0;
            if (selected && id != MODERN) || (!selected && matches!(id, MODERN | OLD)) {
                return Err(Refusal::Inventory);
            }
        }
    }
    Ok(())
}

/// Leak-reserve an attached controller for the lifetime of the boot, even on
/// refusal or teardown, so DMA buffers are never recycled back to the kernel.
struct Reserved<T: BlockDevice + 'static>(&'static mut T);

impl<T: BlockDevice + 'static> BlockDevice for Reserved<T> {
    fn info(&self) -> BlockInfo {
        self.0.info()
    }

    fn read_only(&self) -> bool {
        self.0.read_only()
    }

    fn flush(&mut self) -> Result<(), SyncError> {
        self.0.flush()
    }

    fn read_sector(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), BlockError> {
        self.0.read_sector(lba, buf)
    }

    fn write_sector(&mut self, lba: u64, buf: &[u8]) -> Result<(), BlockError> {
        self.0.write_sector(lba, buf)
    }

    fn read(&mut self, start: u64, buf: &mut [u8]) -> Result<(), BlockError> {
        self.0.read(start, buf)
    }

    fn write(&mut self, start: u64, buf: &[u8]) -> Result<(), BlockError> {
        self.0.write(start, buf)
    }
}

impl Ticket {
    /// Whether this boot authorized a durable project volume.
    pub fn mounted(&self) -> bool {
        self.workspace.is_some()
    }

    /// Whether this boot authorized the optional independent local assistant.
    pub fn assistant(&self) -> bool {
        self.assistant
    }

    /// Consume the one-shot ticket and open the authorized project volume.
    ///
    /// Returns `Ok(None)` without touching the PCI bus when no project volume
    /// was requested. When a project volume was requested, performs repeated
    /// bus-0 inventory checks, attaches `00:05.0`, leak-reserves the attached
    /// controller immediately, enforces writable/flush/geometry requirements,
    /// and validates the `work_store` volume label and contents without ever
    /// formatting or writing.
    pub fn open(self, bus: &mut impl Bus) -> Result<Option<Project>, Refusal> {
        let Some(id) = self.workspace else {
            return Ok(None);
        };
        let owner = Owner::new(id, Session::workspace_user()).map_err(Refusal::Volume)?;
        check(bus)?;
        check(bus)?;
        let (unit, flush) = bus.attach_slot().ok_or(Refusal::Attach)?;
        let device = Reserved(Box::leak(Box::new(unit)));
        if device.read_only() {
            return Err(Refusal::ReadOnly);
        }
        let info = device.info();
        if !flush || info.sector_count != SECTORS || info.sector_size != SECTOR_SIZE {
            return Err(Refusal::Features);
        }
        check(bus)?;
        let boxed: BoxBlockDevice = Box::new(device);
        let store = Store::open(boxed, owner).map_err(Refusal::Volume)?;
        if !store.writable() {
            return Err(Refusal::ReadOnly);
        }
        check(bus)?;
        Ok(Some(store))
    }
}
