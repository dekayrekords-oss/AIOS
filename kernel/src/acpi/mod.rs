//! ACPI table parsing: RSDP → XSDT (RSDT on revision 0) → MADT/X/FADT/MCFG.
//!
//! The validated RSDP and root-table addresses are captured before ExitBootServices.
//! We then walk that table to locate the tables needed for SMP bringup and
//! PCI interrupt routing.

use alloc::vec::Vec;

mod root;
mod tables;
mod topology;
pub use root::check_rsdp;
use root::RootSnapshot;
pub use tables::{
    check_xsdt, ecam_bus_window, AcpiProof, DmarDrhd, FadtI8042, IvrsIvhd, McfgRegion,
    TableCheckError,
};
use tables::{parse_head, ACPI_HEADER_LEN, MAX_TABLE_BYTES};
pub use topology::{
    InterruptOverride, IoApicEntry, MadtInfo, MadtProcessor, OverrideSlot, OverrideTable,
    RouteOverride, MAX_OVERRIDES, MAX_REFUSED_HIGH,
};

static ROOT: RootSnapshot = RootSnapshot::new();

/// ACPI table header (common to all SDTs).
#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct AcpiHeader {
    pub signature: [u8; 4],
    pub length: u32,
    pub revision: u8,
    pub checksum: u8,
    pub oem_id: [u8; 6],
    pub oem_table_id: [u8; 8],
    pub oem_revision: u32,
    pub creator_id: u32,
    pub creator_revision: u32,
}

/// XSDT entries: 64-bit physical addresses, read as validated byte chunks.
///
/// The XSDT header is 36 bytes, so the entry array starts at header+36 — a
/// 4-mod-8 address whenever the table itself is 8-byte aligned. Handing that
/// address to `from_raw_parts::<u64>` breaks the slice-alignment precondition
/// even on x86, so each entry is instead read as eight bytes and assembled
/// with `from_le_bytes`. The table length is read unaligned and checked
/// before the entry count is derived: a length below the header size used to
/// underflow the subtraction and describe an oversized slice.
fn parse_xsdt(xsdt_phys: u64) -> Option<Vec<u64>> {
    // Keep the walker self-contained: the held host fixture extracts only
    // this function. The same nested body is extracted for admission tests.
    fn walk_root_with_reserve(
        xsdt_phys: u64,
        mut reserve: impl FnMut(&mut Vec<u64>, usize) -> Result<(), ()>,
    ) -> Option<Vec<u64>> {
        let hdr_len = core::mem::size_of::<AcpiHeader>();
        // The root table is firmware memory: refuse the walk unless the identity
        // map covers it, first the header (the length comes from it) and then the
        // whole declared table (every entry read below lands inside it).
        if !crate::mm::identity_covers(xsdt_phys, hdr_len as u64) {
            return None;
        }
        // Revision 0 publishes an RSDT with 32-bit entries; 2.0+ publishes an
        // XSDT with 64-bit entries. The signature in the covered header is the
        // only discriminator needed after the address was snapshotted pre-exit.
        let signature: [u8; 4] =
            unsafe { core::ptr::read_unaligned(xsdt_phys as *const [u8; 4]) };
        let entry_bytes = match &signature {
            b"RSDT" => 4usize,
            b"XSDT" => 8usize,
            _ => return None,
        };
        let length = unsafe { core::ptr::read_unaligned((xsdt_phys + 4) as *const u32) } as usize;
        // Kept local because the host fixture extracts this function on its own.
        const ROOT_LIMIT: usize = 1024 * 1024;
        if length < hdr_len || length > ROOT_LIMIT {
            return None;
        }
        if !crate::mm::identity_covers(xsdt_phys, length as u64) {
            return None;
        }
        let mut entries = Vec::new();
        let count = (length - hdr_len) / entry_bytes;
        reserve(&mut entries, count).ok()?;
        if entries.capacity() < count {
            return None;
        }
        let mut off = hdr_len;
        while off + entry_bytes <= length {
            let addr = if entry_bytes == 4 {
                let bytes: [u8; 4] =
                    unsafe { core::ptr::read_unaligned((xsdt_phys as usize + off) as *const [u8; 4]) };
                u32::from_le_bytes(bytes) as u64
            } else {
                let bytes: [u8; 8] =
                    unsafe { core::ptr::read_unaligned((xsdt_phys as usize + off) as *const [u8; 8]) };
                u64::from_le_bytes(bytes)
            };
            entries.push(addr);
            off += entry_bytes;
        }
        Some(entries)
    }

    walk_root_with_reserve(xsdt_phys, |entries, count| {
        entries.try_reserve_exact(count).map_err(|_| ())
    })
}

/// Firmware still owns the active mappings here. Bound root reads to data RAM
/// from the preliminary map, before touching either the header or declared body.
fn root_span_covered(db: &crate::memory::MemoryDb, addr: u64, len: usize) -> bool {
    // The descriptor admission policy is a pure helper in `root`, shared with
    // the host tests so the exact five-type classification is executed there,
    // not pinned as source text. `MemoryType.0` is its public raw discriminant.
    let ranges = root::readable_ranges(
        db.entries()
            .iter()
            .map(|d| (d.ty.0, d.phys_start, d.page_count)),
    );
    root::span_covered(addr, len, ranges)
}

/// The sole configuration-table lookup, called before the final map/exit pair.
/// Keep validated bytes and addresses in image-backed storage; no firmware slice or
/// configuration-table reference survives this call. Table pages stay reserved.
pub fn capture_root(db: &crate::memory::MemoryDb) -> Result<(), &'static str> {
    let addr = uefi::system::with_config_table(|entries| {
        // ACPI 2.0 publishes the RSDP under ACPI2_GUID; ACPI 1.0 firmware
        // publishes the same pointer under the original ACPI_GUID instead.
        // One configuration-table walk, so no firmware reference survives.
        entries.iter().find(|entry| entry.guid == uefi::table::cfg::ACPI2_GUID)
            .or_else(|| entries.iter().find(|entry| entry.guid == uefi::table::cfg::ACPI_GUID))
            .map(|entry| entry.address as u64)
    }).ok_or("RSDP: no ACPI 2.0 configuration-table entry")?;
    let len = root::capture_length(
        |len| root_span_covered(db, addr, len),
        // SAFETY: capture_length checks this prefix's coverage before invoking
        // the reader. Firmware boot mappings are still active here.
        |len| unsafe { core::slice::from_raw_parts(addr as *const u8, len) },
    )?;
    // SAFETY: capture_length checked the complete declared span before success.
    let bytes = unsafe { core::slice::from_raw_parts(addr as *const u8, len) };
    ROOT.capture(addr, bytes)
}

/// Firmware address retained for diagnostics, never a new firmware lookup.
pub fn find_rsdp() -> Option<u64> {
    ROOT.get().map(|root| root.rsdp)
}

/// Owned bytes for the shell's checksum negative controls, including any
/// validated extension. This never rereads the firmware RSDP after exit.
pub fn rsdp_snapshot_bytes() -> Option<Vec<u8>> {
    ROOT.bytes().map(Vec::from)
}

/// Every post-exit parser takes its root address from the validated snapshot.
fn find_xsdt() -> Option<u64> {
    ROOT.get().map(|root| root.xsdt)
}

/// Refusal while constructing the firmware interrupt topology.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiscoverError {
    MissingOrMalformed,
    AllocationRefused,
}

/// Simplified MADT result consumed by SMP; the parsed vectors are moved here.
pub struct Madt {
    pub lapic_base: u32,
    pub lapics: Vec<MadtProcessor>,
    pub ioapics: Vec<IoApicEntry>,
    pub interrupt_overrides: Vec<InterruptOverride>,
}

pub fn discover() -> Result<Madt, DiscoverError> {
    let info = parse_madt()?.ok_or(DiscoverError::MissingOrMalformed)?;
    Ok(Madt {
        lapic_base: info.local_apic_addr as u32,
        lapics: info.processors,
        ioapics: info.io_apics,
        interrupt_overrides: info.interrupt_overrides,
    })
}

static MCFG_STATE: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(0); // 0=uninit,1=none,2=ready
static mut MCFG_REGION: McfgRegion = McfgRegion {
    base: 0,
    start_bus: 0,
    end_bus: 0,
};

/// Name a refused table span without reading from the uncovered address.
fn table_identity_covers(table: &str, addr: u64, len: u64) -> bool {
    if crate::mm::identity_covers(addr, len) {
        return true;
    }
    crate::kprintln!(
        "ACPI: {table} read refused: addr=0x{addr:x} len={len} (identity coverage)"
    );
    false
}

/// Return a bounded, identity-mapped slice for a firmware byte range without
/// allocating. Refuses null addresses, zero length, and lengths above
/// [`MAX_TABLE_BYTES`] before touching page tables or raw pointers.
fn mapped_firmware_slice(addr: u64, len: usize) -> Option<&'static [u8]> {
    if addr == 0 || len == 0 || len > MAX_TABLE_BYTES {
        return None;
    }
    if !crate::mm::identity_covers(addr, len as u64) {
        return None;
    }
    // SAFETY: `identity_covers` proved the live page tables map `[addr, addr + len)`,
    // `addr != 0`, and `len` is bounded by `1..=MAX_TABLE_BYTES`.
    Some(unsafe { core::slice::from_raw_parts(addr as *const u8, len) })
}

/// Admit a candidate SDT header and bounded table span before checksum and
/// record parsing. Logs identity-coverage and bounds refusals without allocating.
fn mapped_named_table(
    table: &str,
    candidate_label: &str,
    addr: u64,
    signature: &[u8; 4],
) -> Option<&'static [u8]> {
    if addr == 0 {
        return None;
    }
    if !table_identity_covers(candidate_label, addr, ACPI_HEADER_LEN as u64) {
        return None;
    }
    // SAFETY: `table_identity_covers` proved `[addr, addr + ACPI_HEADER_LEN)` is mapped
    // and `addr != 0`.
    let hdr = unsafe { core::slice::from_raw_parts(addr as *const u8, ACPI_HEADER_LEN) };
    let head = parse_head(hdr)?;
    if head.signature != *signature {
        return None;
    }
    if head.length < ACPI_HEADER_LEN || head.length > MAX_TABLE_BYTES {
        crate::kprintln!(
            "ACPI: {table} read refused: addr=0x{addr:x} len={} (bounds)",
            head.length
        );
        return None;
    }
    if !table_identity_covers(table, addr, head.length as u64) {
        return None;
    }
    // SAFETY: `table_identity_covers` proved `[addr, addr + head.length)` is mapped,
    // `addr != 0`, and `head.length` is bounded by `ACPI_HEADER_LEN..=MAX_TABLE_BYTES`.
    Some(unsafe { core::slice::from_raw_parts(addr as *const u8, head.length) })
}

/// Validate the saved root table's signature, bounded span, identity mapping,
/// and ACPI checksum before walking its entries.
fn parse_checked_xsdt(xsdt_phys: u64) -> Option<Vec<u64>> {
    let hdr = mapped_firmware_slice(xsdt_phys, ACPI_HEADER_LEN)?;
    let head = parse_head(hdr)?;
    let (sig, name) = match &head.signature {
        b"XSDT" => (b"XSDT", "XSDT"),
        b"RSDT" => (b"RSDT", "RSDT"),
        _ => return None,
    };
    let full = mapped_firmware_slice(xsdt_phys, head.length)?;
    tables::check_sdt(full, sig, name).ok()?;
    parse_xsdt(xsdt_phys)
}

/// Query ACPI FADT (`FACP`) `IAPC_BOOT_ARCH` bit 1 (`8042`) from the saved
/// root snapshot. Returns [`FadtI8042::Unknown`] when no valid ACPI 2.0+
/// FADT is present so callers fall back to probing ports `0x60`/`0x64`.
pub fn fadt_i8042() -> FadtI8042 {
    let Some(root) = find_xsdt() else {
        return FadtI8042::Unknown;
    };
    let Some(entries) = parse_checked_xsdt(root) else {
        return FadtI8042::Unknown;
    };
    for &entry_addr in entries.iter() {
        let Some(table) =
            mapped_named_table("FADT", "FADT candidate header", entry_addr, b"FACP")
        else {
            continue;
        };
        return tables::parse_fadt_i8042_bytes(table).unwrap_or(FadtI8042::Unknown);
    }
    FadtI8042::Unknown
}

fn parse_mcfg_region() -> Option<McfgRegion> {
    let entries = parse_checked_xsdt(find_xsdt()?)?;
    for &entry_addr in entries.iter() {
        let Some(table) = mapped_named_table("MCFG", "MCFG candidate header", entry_addr, b"MCFG")
        else {
            continue;
        };
        if let Some(region) = tables::parse_mcfg_bytes(table) {
            return Some(region);
        }
    }
    None
}

/// Parsed MCFG region for segment 0, cached on first use.
pub fn mcfg_region() -> Option<McfgRegion> {
    use core::sync::atomic::Ordering;
    match MCFG_STATE.load(Ordering::Acquire) {
        2 => return Some(unsafe { MCFG_REGION }),
        1 => return None,
        _ => {}
    }
    let parsed = parse_mcfg_region();
    unsafe {
        MCFG_REGION = parsed.unwrap_or(McfgRegion {
            base: 0,
            start_bus: 0,
            end_bus: 0,
        });
    }
    MCFG_STATE.store(if parsed.is_some() { 2 } else { 1 }, Ordering::Release);
    parsed
}

/// Parse the MADT to discover CPU and interrupt-controller topology.
pub fn parse_madt() -> Result<Option<MadtInfo>, DiscoverError> {
    let Some(root) = find_xsdt() else { return Ok(None) };
    let Some(entries) = parse_checked_xsdt(root) else { return Ok(None) };

    let mut madt_addr: u64 = 0;
    for &entry_addr in entries.iter() {
        if entry_addr == 0 {
            continue;
        }
        if !crate::mm::identity_covers(entry_addr, core::mem::size_of::<AcpiHeader>() as u64) {
            continue;
        }
        let hdr = unsafe { &*(entry_addr as *const AcpiHeader) };
        if &hdr.signature == b"APIC" {
            madt_addr = entry_addr;
            break;
        }
    }

    let mapped = if madt_addr == 0 {
        None
    } else {
        let hdr = unsafe { &*(madt_addr as *const AcpiHeader) };
        let len = hdr.length as usize;
        if len < core::mem::size_of::<AcpiHeader>() || len > MAX_TABLE_BYTES
            || !crate::mm::identity_covers(madt_addr, len as u64)
        {
            return Ok(None);
        }
        // SAFETY: the complete, bounded byte span is mapped. Topology is not
        // consumed until the shared checksum/record validator admits it.
        Some(unsafe { core::slice::from_raw_parts(madt_addr as *const u8, len) })
    };
    let Some(madt) = crate::arch::x86_64::boot_policy::madt_bytes(mapped).ok() else { return Ok(None) };
    // Effective LAPIC base: validated type-5 override when present, else the
    // validated 32-bit header field. This is the address actually consumed.
    let Some(local_apic_addr) = crate::arch::x86_64::boot_policy::madt_lapic_base(madt).ok() else { return Ok(None) };
    let Some(info) = topology::parse_records_with_reserve(
        madt, local_apic_addr, crate::arch::x86_64::boot_policy::interrupt_override,
        |_| Ok(()),
    ).map_err(|_| DiscoverError::AllocationRefused)? else { return Ok(None) };
    crate::kprintln!(
        "acpi: MADT parsed — {} CPU(s), {} I/O APIC(s), PC/AT mode: {}",
        info.processors.len(), info.io_apics.len(), madt[40] & 1 != 0
    );
    for p in &info.processors {
        crate::kprintln!("acpi: CPU uid={} apic_id=0x{:02x} enabled={}",
            p.acpi_processor_uid, p.apic_id, p.enabled);
    }
    for io in &info.io_apics {
        crate::kprintln!("acpi: IOAPIC id=0x{:02x} addr=0x{:08x} base={}",
            io.io_apic_id, io.io_apic_address, io.interrupt_base);
    }
    Ok(Some(info))
}

/// Fallibly copy `len` bytes of firmware memory into the kernel heap, refusing
/// when the address is null, the length is absurd (`0` or `> MAX_TABLE_BYTES`),
/// the kernel's identity map does not cover it, or heap reservation fails.
///
/// The UEFI root addresses are validated and captured before exit; no parser
/// rereads the UEFI system/configuration tables or the original RSDP.
/// Table checks enforce `identity_covers`, [`MAX_TABLE_BYTES`], and ACPI
/// checksums (`parse_xsdt`, `parse_madt`, `parse_mcfg_region`, `parse_ivrs`,
/// `parse_dmar`, and `check_tables`).
pub fn read_firmware_bytes(addr: u64, len: usize) -> Option<Vec<u8>> {
    let bytes = mapped_firmware_slice(addr, len)?;
    tables::try_copy_bytes(bytes)
}

/// Walk the ACPI table chain and validate it, instead of trusting it.
///
/// Every failure is returned as a zero-allocation [`TableCheckError`], and
/// every read is bounded by [`MAX_TABLE_BYTES`] and `identity_covers` before
/// any signature, checksum, or entry walk runs.
pub fn check_tables() -> Result<AcpiProof, TableCheckError> {
    let rsdp_addr = find_rsdp().ok_or(TableCheckError::RootSnapshotUnavailable)?;
    let xsdt = find_xsdt().ok_or(TableCheckError::RootSnapshotUnavailable)?;
    tables::check_tables_with_reader(rsdp_addr, xsdt, mapped_firmware_slice)
}

/// Parse the IVRS (AMD I/O Virtualization Reporting Structure) table.
pub fn parse_ivrs() -> Option<Vec<IvrsIvhd>> {
    let entries = parse_checked_xsdt(find_xsdt()?)?;
    for &entry_addr in entries.iter() {
        let Some(table) = mapped_named_table("IVRS", "IVRS candidate header", entry_addr, b"IVRS")
        else {
            continue;
        };
        return tables::parse_ivrs_bytes(table);
    }
    None
}

/// Parse the DMAR (Intel VT-d) table and return the list of DRHD units.
pub fn parse_dmar() -> Option<Vec<DmarDrhd>> {
    let entries = parse_checked_xsdt(find_xsdt()?)?;
    for &entry_addr in entries.iter() {
        let Some(table) = mapped_named_table("DMAR", "DMAR candidate header", entry_addr, b"DMAR")
        else {
            continue;
        };
        return tables::parse_dmar_bytes(table);
    }
    None
}

/// Find, validate and report the RSDP + key tables.
pub fn report() {
    match check_tables() {
        Ok(p) => {
            crate::kprintln!("ACPI: RSDP at 0x{:016x}", p.rsdp);
            crate::kprintln!(
                "ACPI: XSDT at 0x{:016x} ({} entries), MADT at 0x{:016x} ({} bytes)",
                p.xsdt,
                p.entries,
                p.madt,
                p.madt_len
            );
            if let Ok(Some(info)) = parse_madt() {
                crate::kprintln!(
                    "ACPI: {} processor(s), local APIC at 0x{:016x}",
                    info.processors.len(),
                    info.local_apic_addr
                );
            }
            if let Some(drhds) = parse_dmar() {
                for d in &drhds {
                    crate::kprintln!(
                        "ACPI: DMAR DRHD register_base=0x{:016x} segment={} include_all={}",
                        d.register_base,
                        d.segment_number,
                        d.include_all
                    );
                }
            }
            if let Some(ivhds) = parse_ivrs() {
                for ivhd in &ivhds {
                    crate::kprintln!(
                        "ACPI: IVRS IVHD register_base=0x{:016x} segment={} device=0x{:04x}",
                        ivhd.register_base,
                        ivhd.segment_number,
                        ivhd.device_id
                    );
                }
            }
        }
        Err(e) => crate::kprintln!("ACPI: table walk refused: {e}"),
    }
}
