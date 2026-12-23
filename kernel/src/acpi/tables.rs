//! Bounded, fallible ACPI SDT validation and secondary-table parsers.
//!
//! Pure `no_std` + `alloc` module shared directly with host tests. Every table
//! header length is bounded by [`MAX_TABLE_BYTES`] and verified against its
//! ACPI checksum before any records are walked, every output `Vec` reserves
//! fallibly before pushing, and validation errors carry no heap strings.

use alloc::vec::Vec;
use core::fmt;

/// Size of the common ACPI System Description Table header in bytes.
pub const ACPI_HEADER_LEN: usize = 36;

/// Largest table this walker will inspect or copy. Every length it reads a
/// table by comes from firmware, so the bound is applied before any map check,
/// copy, or record walk.
pub const MAX_TABLE_BYTES: usize = 1024 * 1024;

/// Maximum distinct AMD-Vi IVHD hardware units admitted from one IVRS table.
/// Bounds deduplication to O(1) work per record while far exceeding real hardware.
pub const MAX_IVHD_UNITS: usize = 128;

/// The two header fields the walk needs, decoded from bytes rather than by
/// dereferencing a packed header struct.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SdtHead {
    pub signature: [u8; 4],
    pub length: usize,
}

/// Zero-allocation refusal reason for ACPI table validation and walks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TableCheckError {
    RootSnapshotUnavailable,
    HeaderTooShort { name: &'static str },
    BadSignature { name: &'static str, found: [u8; 4] },
    TableTooLarge { name: &'static str, declared: usize },
    InvalidLength { name: &'static str, declared: usize, available: usize },
    BadChecksum { name: &'static str, length: usize },
    NoUsableEntries { name: &'static str },
    AllocationRefused { name: &'static str },
    TableUnmapped { name: &'static str, addr: u64, length: usize },
    MissingMadt { entries: usize, skipped: usize },
}

impl fmt::Display for TableCheckError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::RootSnapshotUnavailable => f.write_str("ACPI root snapshot is unavailable"),
            Self::HeaderTooShort { name } => write!(f, "{name}: shorter than its header"),
            Self::BadSignature { name, found } => match core::str::from_utf8(&found) {
                Ok(sig) => write!(f, "{name}: signature is {sig:?}"),
                Err(_) => write!(f, "{name}: signature is \"not-ascii\""),
            },
            Self::TableTooLarge { name, declared } => {
                write!(f, "{name}: declares {declared} bytes, exceeds limit {MAX_TABLE_BYTES}")
            }
            Self::InvalidLength { name, declared, available } => {
                write!(f, "{name}: declares {declared} bytes, copy holds {available}")
            }
            Self::BadChecksum { name, length } => {
                write!(f, "{name}: checksum over {length} bytes is not zero")
            }
            Self::NoUsableEntries { name } => write!(f, "{name}: no usable entries"),
            Self::AllocationRefused { name } => write!(f, "{name}: allocation refused"),
            Self::TableUnmapped { name, addr, length } => {
                write!(f, "{name} at 0x{addr:x} declares {length} unreadable bytes")
            }
            Self::MissingMadt { entries, skipped } => {
                write!(f, "no MADT (APIC) among {entries} XSDT entries, {skipped} unreadable")
            }
        }
    }
}

/// What the RSDP -> XSDT -> MADT walk proved, for the boot log and the test.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AcpiProof {
    pub rsdp: u64,
    pub xsdt: u64,
    pub xsdt_len: usize,
    pub entries: usize,
    pub madt: u64,
    pub madt_len: usize,
}

/// PCIe ECAM region for segment 0 from the ACPI MCFG table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct McfgRegion {
    pub base: u64,
    pub start_bus: u8,
    pub end_bus: u8,
}

/// ACPI FADT (`FACP`) `IAPC_BOOT_ARCH` bit 1 (`8042`) controller presence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FadtI8042 {
    /// ACPI 2.0+ FADT (`revision >= 3`, `length >= 111`) sets `IAPC_BOOT_ARCH` bit 1.
    Present,
    /// ACPI 2.0+ FADT (`revision >= 3`, `length >= 111`) clears `IAPC_BOOT_ARCH` bit 1.
    Absent,
    /// FADT is ACPI 1.0 (`revision < 3`), shorter than `IAPC_BOOT_ARCH`, or unavailable.
    Unknown,
}

/// A DRHD (DMA Remapping Hardware Unit Definition) entry from the DMAR table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DmarDrhd {
    pub register_base: u64,
    pub segment_number: u16,
    pub include_all: bool,
    pub device_scopes: Vec<DmarDeviceScope>,
}

/// A PCI device scope nested in a DMAR DRHD entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DmarDeviceScope {
    pub scope_type: u8,
    pub start_bus: u8,
    pub device: u8,
    pub function: u8,
}

/// An AMD-Vi IVHD (I/O Virtualization Hardware Definition) entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IvrsIvhd {
    pub register_base: u64,
    pub segment_number: u16,
    pub device_id: u16,
}

/// Growth point kind for fallible DMAR vector reservations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DmarReservation {
    Drhd,
    DeviceScope,
}

pub fn parse_head(bytes: &[u8]) -> Option<SdtHead> {
    if bytes.len() < ACPI_HEADER_LEN {
        return None;
    }
    Some(SdtHead {
        signature: [bytes[0], bytes[1], bytes[2], bytes[3]],
        length: u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) as usize,
    })
}

/// Copy a bounded firmware byte slice with an injectable reservation hook.
pub fn copy_bytes_with_reserve(
    bytes: &[u8],
    mut reserve: impl FnMut(&mut Vec<u8>, usize) -> Result<(), ()>,
) -> Option<Vec<u8>> {
    if bytes.is_empty() || bytes.len() > MAX_TABLE_BYTES {
        return None;
    }
    let mut out = Vec::new();
    reserve(&mut out, bytes.len()).ok()?;
    if out.capacity() < bytes.len() {
        return None;
    }
    out.extend_from_slice(bytes);
    Some(out)
}

/// Fallibly copy a bounded firmware byte slice into the kernel heap.
pub fn try_copy_bytes(bytes: &[u8]) -> Option<Vec<u8>> {
    copy_bytes_with_reserve(bytes, |out, len| out.try_reserve_exact(len).map_err(|_| ()))
}

/// Validate a bounded SDT slice: signature, declared length within
/// `ACPI_HEADER_LEN..=MAX_TABLE_BYTES` and `bytes.len()`, then ACPI checksum.
pub fn check_sdt(
    bytes: &[u8],
    signature: &[u8; 4],
    name: &'static str,
) -> Result<usize, TableCheckError> {
    let head = parse_head(bytes).ok_or(TableCheckError::HeaderTooShort { name })?;
    if head.signature != *signature {
        return Err(TableCheckError::BadSignature {
            name,
            found: head.signature,
        });
    }
    if head.length > MAX_TABLE_BYTES {
        return Err(TableCheckError::TableTooLarge {
            name,
            declared: head.length,
        });
    }
    if head.length < ACPI_HEADER_LEN || head.length > bytes.len() {
        return Err(TableCheckError::InvalidLength {
            name,
            declared: head.length,
            available: bytes.len(),
        });
    }
    if !super::root::checksum_ok(&bytes[..head.length]) {
        return Err(TableCheckError::BadChecksum {
            name,
            length: head.length,
        });
    }
    Ok(head.length)
}

fn decode_root_entry(chunk: &[u8], entry_bytes: usize) -> u64 {
    if entry_bytes == 4 {
        u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]) as u64
    } else {
        u64::from_le_bytes([
            chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
        ])
    }
}

/// Validate a root table (XSDT or RSDT) and collect its non-null entries using
/// an injectable exact-capacity reservation hook.
pub fn check_xsdt_with_reserve(
    bytes: &[u8],
    mut reserve: impl FnMut(&mut Vec<u64>, usize) -> Result<(), ()>,
) -> Result<Vec<u64>, TableCheckError> {
    let head = parse_head(bytes).ok_or(TableCheckError::HeaderTooShort { name: "root table" })?;
    let (signature, name, entry_bytes) = if head.signature == *b"XSDT" {
        (*b"XSDT", "XSDT", 8usize)
    } else if head.signature == *b"RSDT" {
        (*b"RSDT", "RSDT", 4usize)
    } else {
        return Err(TableCheckError::BadSignature {
            name: "root table",
            found: head.signature,
        });
    };
    let len = check_sdt(bytes, &signature, name)?;
    let body = &bytes[ACPI_HEADER_LEN..len];
    let count = body
        .chunks_exact(entry_bytes)
        .filter(|chunk| decode_root_entry(chunk, entry_bytes) != 0)
        .count();
    if count == 0 {
        return Err(TableCheckError::NoUsableEntries { name });
    }
    let mut entries = Vec::new();
    reserve(&mut entries, count).map_err(|_| TableCheckError::AllocationRefused { name })?;
    if entries.capacity() < count {
        return Err(TableCheckError::AllocationRefused { name });
    }
    for chunk in body.chunks_exact(entry_bytes) {
        let addr = decode_root_entry(chunk, entry_bytes);
        if addr != 0 {
            entries.push(addr);
        }
    }
    Ok(entries)
}

/// Validate a copied or mapped root table (XSDT or RSDT) and return its non-null entries.
pub fn check_xsdt(bytes: &[u8]) -> Result<Vec<u64>, TableCheckError> {
    check_xsdt_with_reserve(bytes, |entries, count| {
        entries.try_reserve_exact(count).map_err(|_| ())
    })
}

/// Walk and validate RSDP -> XSDT/RSDT -> MADT using a bounded slice reader and
/// injectable entry-vector reservation hook.
pub fn check_tables_with_reader_and_reserve<'a>(
    rsdp: u64,
    xsdt: u64,
    mut read_slice: impl FnMut(u64, usize) -> Option<&'a [u8]>,
    reserve: impl FnMut(&mut Vec<u64>, usize) -> Result<(), ()>,
) -> Result<AcpiProof, TableCheckError> {
    let xhead_slice = read_slice(xsdt, ACPI_HEADER_LEN).ok_or(TableCheckError::TableUnmapped {
        name: "XSDT",
        addr: xsdt,
        length: ACPI_HEADER_LEN,
    })?;
    let xhead = parse_head(xhead_slice).ok_or(TableCheckError::HeaderTooShort { name: "XSDT" })?;
    let root_name = match &xhead.signature {
        b"XSDT" => "XSDT",
        b"RSDT" => "RSDT",
        found => {
            return Err(TableCheckError::BadSignature {
                name: "root table",
                found: *found,
            });
        }
    };
    let xsdt_len = xhead.length;
    if xsdt_len > MAX_TABLE_BYTES {
        return Err(TableCheckError::TableTooLarge {
            name: root_name,
            declared: xsdt_len,
        });
    }
    if xsdt_len < ACPI_HEADER_LEN {
        return Err(TableCheckError::InvalidLength {
            name: root_name,
            declared: xsdt_len,
            available: ACPI_HEADER_LEN,
        });
    }
    let xsdt_slice = read_slice(xsdt, xsdt_len).ok_or(TableCheckError::TableUnmapped {
        name: root_name,
        addr: xsdt,
        length: xsdt_len,
    })?;
    let entries = check_xsdt_with_reserve(xsdt_slice, reserve)?;

    let mut madt = 0u64;
    let mut madt_len = 0usize;
    let mut skipped = 0usize;
    for &entry in &entries {
        let Some(hdr_slice) = read_slice(entry, ACPI_HEADER_LEN) else {
            skipped += 1;
            continue;
        };
        let Some(head) = parse_head(hdr_slice) else {
            continue;
        };
        if head.signature != *b"APIC" {
            continue;
        }
        madt = entry;
        if head.length > MAX_TABLE_BYTES {
            return Err(TableCheckError::TableTooLarge {
                name: "MADT",
                declared: head.length,
            });
        }
        if head.length < ACPI_HEADER_LEN {
            return Err(TableCheckError::InvalidLength {
                name: "MADT",
                declared: head.length,
                available: ACPI_HEADER_LEN,
            });
        }
        let body = read_slice(madt, head.length).ok_or(TableCheckError::TableUnmapped {
            name: "MADT",
            addr: madt,
            length: head.length,
        })?;
        madt_len = check_sdt(body, b"APIC", "MADT")?;
        break;
    }
    if madt == 0 {
        return Err(TableCheckError::MissingMadt {
            entries: entries.len(),
            skipped,
        });
    }

    Ok(AcpiProof {
        rsdp,
        xsdt,
        xsdt_len,
        entries: entries.len(),
        madt,
        madt_len,
    })
}

/// Walk and validate RSDP -> XSDT/RSDT -> MADT using the real fallible reserve.
pub fn check_tables_with_reader<'a>(
    rsdp: u64,
    xsdt: u64,
    read_slice: impl FnMut(u64, usize) -> Option<&'a [u8]>,
) -> Result<AcpiProof, TableCheckError> {
    check_tables_with_reader_and_reserve(rsdp, xsdt, read_slice, |entries, count| {
        entries.try_reserve_exact(count).map_err(|_| ())
    })
}

/// Validate an identity-mappable 4 KiB-aligned lower-half canonical MMIO window.
fn mmio_window_valid(base: u64, size: u64) -> bool {
    const CANONICAL_LOW_LIMIT: u64 = 1u64 << 47;
    base != 0
        && base & 0xfff == 0
        && base
            .checked_add(size)
            .is_some_and(|end| end <= CANONICAL_LOW_LIMIT)
}

/// Validate and compute the 1 MiB identity-mappable ECAM bus window for `bus`.
/// Refuses unaligned, wrapping, non-canonical, out-of-range, or RAM-overlapping windows.
pub fn ecam_bus_window(
    base: u64,
    start_bus: u8,
    end_bus: u8,
    bus: u32,
    mem_top: u64,
) -> Option<u64> {
    const ECAM_BUS_WINDOW: u64 = 1 << 20;
    const CANONICAL_LOW_LIMIT: u64 = 1u64 << 47;
    if base == 0 || base & (ECAM_BUS_WINDOW - 1) != 0 || start_bus > end_bus {
        return None;
    }
    if bus < u32::from(start_bus) || bus > u32::from(end_bus) {
        return None;
    }
    let window = base.checked_add((bus as u64) << 20)?;
    let window_end = window.checked_add(ECAM_BUS_WINDOW)?;
    if window_end > CANONICAL_LOW_LIMIT || window < mem_top {
        return None;
    }
    Some(window)
}

/// Validate a complete FADT (`FACP`) slice (signature, length cap, checksum)
/// and decode `IAPC_BOOT_ARCH` bit 1 (`8042`, byte offset 109..111).
///
/// Per ACPI 2.0–6.5 (FADT major revision `>= 3`), `IAPC_BOOT_ARCH` is only
/// defined starting at revision 3; ACPI 1.0 FADTs (`revision < 3`, e.g.
/// QEMU `-machine pc`) or tables shorter than 111 bytes return
/// [`FadtI8042::Unknown`] so callers fall back to probing ports `0x60`/`0x64`.
pub fn parse_fadt_i8042_bytes(bytes: &[u8]) -> Option<FadtI8042> {
    const FADT_IAPC_BOOT_ARCH_OFFSET: usize = 109;
    const FADT_IAPC_BOOT_ARCH_END: usize = FADT_IAPC_BOOT_ARCH_OFFSET + 2;
    const FADT_IAPC_BOOT_ARCH_8042: u16 = 1 << 1;
    let total_len = check_sdt(bytes, b"FACP", "FADT").ok()?;
    let revision = bytes[8];
    if revision < 3 || total_len < FADT_IAPC_BOOT_ARCH_END {
        return Some(FadtI8042::Unknown);
    }
    let boot_arch = u16::from_le_bytes([
        bytes[FADT_IAPC_BOOT_ARCH_OFFSET],
        bytes[FADT_IAPC_BOOT_ARCH_OFFSET + 1],
    ]);
    Some(if boot_arch & FADT_IAPC_BOOT_ARCH_8042 != 0 {
        FadtI8042::Present
    } else {
        FadtI8042::Absent
    })
}

/// Validate a complete MCFG table slice (signature, length cap, checksum) and
/// return the first valid segment-0 ECAM region.
pub fn parse_mcfg_bytes(bytes: &[u8]) -> Option<McfgRegion> {
    let total_len = check_sdt(bytes, b"MCFG", "MCFG").ok()?;
    // PCI Firmware Spec: 36-byte SDT header + 8-byte reserved field.
    if total_len < ACPI_HEADER_LEN + 8 {
        return None;
    }
    for chunk in bytes[ACPI_HEADER_LEN + 8..total_len].chunks_exact(16) {
        let base = u64::from_le_bytes([
            chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
        ]);
        let segment = u16::from_le_bytes([chunk[8], chunk[9]]);
        let start_bus = chunk[10];
        let end_bus = chunk[11];
        if segment == 0 && ecam_bus_window(base, start_bus, end_bus, u32::from(end_bus), 0).is_some()
        {
            return Some(McfgRegion {
                base,
                start_bus,
                end_bus,
            });
        }
    }
    None
}

/// Validate a complete IVRS table slice (signature, length cap, checksum) and
/// decode structured IVHD blocks starting at the spec 48-byte header offset.
pub fn parse_ivrs_bytes_with_reserve(
    bytes: &[u8],
    mut reserve: impl FnMut() -> Result<(), ()>,
) -> Option<Vec<IvrsIvhd>> {
    let table_len = check_sdt(bytes, b"IVRS", "IVRS").ok()?;
    let table_data = &bytes[ACPI_HEADER_LEN..table_len];
    // AMD IOMMU Spec IVRS header: 36-byte SDT header + 4-byte IVinfo + 8-byte Reserved.
    if table_data.len() < 12 {
        return None;
    }
    let mut offset = 12usize;
    let mut ivhds: Vec<IvrsIvhd> = Vec::new();
    while offset < table_data.len() {
        if offset + 4 > table_data.len() {
            return None;
        }
        let entry_type = table_data[offset];
        let entry_length =
            u16::from_le_bytes([table_data[offset + 2], table_data[offset + 3]]) as usize;
        let entry_end = offset.checked_add(entry_length)?;
        if entry_length < 4 || entry_end > table_data.len() {
            return None;
        }
        if matches!(entry_type, 0x10 | 0x11 | 0x40) {
            let min_len = if entry_type == 0x10 { 24 } else { 40 };
            if entry_length < min_len {
                return None;
            }
            let device_id = u16::from_le_bytes([table_data[offset + 4], table_data[offset + 5]]);
            let register_base = u64::from_le_bytes([
                table_data[offset + 8],
                table_data[offset + 9],
                table_data[offset + 10],
                table_data[offset + 11],
                table_data[offset + 12],
                table_data[offset + 13],
                table_data[offset + 14],
                table_data[offset + 15],
            ]);
            let segment_number =
                u16::from_le_bytes([table_data[offset + 16], table_data[offset + 17]]);
            if register_base != 0 {
                if !mmio_window_valid(register_base, 0x3000) {
                    return None;
                }
                if !ivhds.iter().any(|existing| {
                    existing.segment_number == segment_number
                        && existing.register_base == register_base
                }) {
                    if ivhds.len() >= MAX_IVHD_UNITS {
                        return None;
                    }
                    if ivhds.len() == ivhds.capacity() {
                        reserve().ok()?;
                    }
                    ivhds.try_reserve(1).ok()?;
                    if ivhds.capacity() <= ivhds.len() {
                        return None;
                    }
                    ivhds.push(IvrsIvhd {
                        register_base,
                        segment_number,
                        device_id,
                    });
                }
            }
        }
        offset = entry_end;
    }
    if ivhds.is_empty() { None } else { Some(ivhds) }
}

/// Validate and decode a complete IVRS table slice using fallible reservations.
pub fn parse_ivrs_bytes(bytes: &[u8]) -> Option<Vec<IvrsIvhd>> {
    parse_ivrs_bytes_with_reserve(bytes, || Ok(()))
}

/// Validate a complete DMAR table slice (signature, length cap, checksum) and
/// decode structured DRHD units and their PCI device scopes fallibly.
pub fn parse_dmar_bytes_with_reserve(
    bytes: &[u8],
    mut reserve: impl FnMut(DmarReservation) -> Result<(), ()>,
) -> Option<Vec<DmarDrhd>> {
    let table_len = check_sdt(bytes, b"DMAR", "DMAR").ok()?;
    let table_data = &bytes[ACPI_HEADER_LEN..table_len];
    // Intel VT-d DMAR header: 36-byte SDT header + 1B HAW + 1B Flags + 10B Reserved.
    if table_data.len() < 12 {
        return None;
    }
    let mut offset = 12usize;
    let mut drhds: Vec<DmarDrhd> = Vec::new();
    while offset < table_data.len() {
        if offset + 4 > table_data.len() {
            return None;
        }
        let entry_type = u16::from_le_bytes([table_data[offset], table_data[offset + 1]]);
        let entry_length =
            u16::from_le_bytes([table_data[offset + 2], table_data[offset + 3]]) as usize;
        let entry_end = offset.checked_add(entry_length)?;
        if entry_length < 4 || entry_end > table_data.len() {
            return None;
        }
        if entry_type == 0 {
            if entry_length < 16 {
                return None;
            }
            let flags = table_data[offset + 4];
            let segment = u16::from_le_bytes([table_data[offset + 6], table_data[offset + 7]]);
            let include_all = flags & 0x01 != 0;
            let register_base = u64::from_le_bytes([
                table_data[offset + 8],
                table_data[offset + 9],
                table_data[offset + 10],
                table_data[offset + 11],
                table_data[offset + 12],
                table_data[offset + 13],
                table_data[offset + 14],
                table_data[offset + 15],
            ]);
            if !mmio_window_valid(register_base, 0x1000) {
                return None;
            }
            let mut scopes: Vec<DmarDeviceScope> = Vec::new();
            let mut scope_offset = offset + 16;
            while scope_offset < entry_end {
                if scope_offset + 6 > entry_end {
                    return None;
                }
                let scope_type = table_data[scope_offset];
                let scope_length = table_data[scope_offset + 1] as usize;
                let scope_end = scope_offset.checked_add(scope_length)?;
                if scope_length < 6 || scope_end > entry_end {
                    return None;
                }
                if scope_type == 1 && scope_length >= 8 {
                    if scopes.len() == scopes.capacity() {
                        reserve(DmarReservation::DeviceScope).ok()?;
                    }
                    scopes.try_reserve(1).ok()?;
                    if scopes.capacity() <= scopes.len() {
                        return None;
                    }
                    scopes.push(DmarDeviceScope {
                        scope_type,
                        start_bus: table_data[scope_offset + 5],
                        device: table_data[scope_offset + 6],
                        function: table_data[scope_offset + 7],
                    });
                }
                scope_offset = scope_end;
            }
            if drhds.len() == drhds.capacity() {
                reserve(DmarReservation::Drhd).ok()?;
            }
            drhds.try_reserve(1).ok()?;
            if drhds.capacity() <= drhds.len() {
                return None;
            }
            drhds.push(DmarDrhd {
                register_base,
                segment_number: segment,
                include_all,
                device_scopes: scopes,
            });
        }
        offset = entry_end;
    }
    if drhds.is_empty() { None } else { Some(drhds) }
}

/// Validate and decode a complete DMAR table slice using fallible reservations.
pub fn parse_dmar_bytes(bytes: &[u8]) -> Option<Vec<DmarDrhd>> {
    parse_dmar_bytes_with_reserve(bytes, |_| Ok(()))
}
