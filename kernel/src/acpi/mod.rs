//! ACPI table parsing: RSDP → XSDT → MADT/X/FADT/MCFG.
//!
//! The RSDP is obtained from the UEFI configuration table (ACPI 2.0 GUID).
//! We then walk the XSDT to locate the tables needed for SMP bringup and
//! PCI interrupt routing.

use alloc::string::String;
use alloc::vec::Vec;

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

/// Root System Description Pointer (ACPI 2.0+).
#[repr(C, packed)]
pub struct Rsdp {
    pub signature: [u8; 8], // "RSD PTR "
    pub checksum: u8,
    pub oem_id: [u8; 6],
    pub revision: u8,
    pub rsdt_address: u32, // ACPI 1.0
    pub length: u32,       // ACPI 2.0+: length of RSDP (minimum 36)
    pub xsdt_address: u64, // ACPI 2.0+ 64-bit RSDT address
    pub extended_checksum: u8,
    pub reserved: [u8; 3],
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
    let hdr_len = core::mem::size_of::<AcpiHeader>();
    // The XSDT is firmware memory: refuse the walk unless the identity map
    // covers it, first the header (the length comes from it) and then the
    // whole declared table (every entry read below lands inside it).
    if !crate::mm::identity_covers(xsdt_phys, hdr_len as u64) {
        return None;
    }
    let length = unsafe { core::ptr::read_unaligned((xsdt_phys + 4) as *const u32) } as usize;
    if length < hdr_len {
        return None;
    }
    if !crate::mm::identity_covers(xsdt_phys, length as u64) {
        return None;
    }
    let mut entries = Vec::new();
    let mut off = hdr_len;
    while off + 8 <= length {
        let bytes: [u8; 8] =
            unsafe { core::ptr::read_unaligned((xsdt_phys as usize + off) as *const [u8; 8]) };
        entries.push(u64::from_le_bytes(bytes));
        off += 8;
    }
    Some(entries)
}

/// Find the RSDP through the UEFI configuration table.
///
/// The UEFI crate reads the system table and configuration-table array here.
/// Those root reads rely on their retained mappings and lifetime; they are
/// not covered by the parsers' explicit checks on the returned RSDP pointer.
pub fn find_rsdp() -> Option<u64> {
    let mut result: u64 = 0;
    let ptr = &mut result as *mut u64;
    uefi::system::with_config_table(|entries| {
        for entry in entries {
            if entry.guid == uefi::table::cfg::ACPI2_GUID {
                // SAFETY: ptr is valid for the duration of this closure.
                unsafe {
                    *ptr = entry.address as u64;
                }
                break;
            }
        }
    });
    if result != 0 {
        Some(result)
    } else {
        None
    }
}

/// Parsed MADT (Multiple APIC Description Table) data.
pub struct MadtInfo {
    pub local_apic_addr: u64,
    pub processors: Vec<MadtProcessor>,
    pub io_apics: Vec<IoApicEntry>,
    pub interrupt_overrides: Vec<InterruptOverride>,
}

#[derive(Clone, Debug)]
pub struct MadtProcessor {
    pub acpi_processor_uid: u8,
    pub apic_id: u8,
    pub enabled: bool,
}

#[derive(Clone, Debug)]
pub struct IoApicEntry {
    pub io_apic_id: u8,
    pub io_apic_address: u32,
    pub interrupt_base: u32,
}

#[derive(Clone, Debug)]
pub struct InterruptOverride {
    pub bus: u8,
    pub source: u8,
    pub global_vector: u32,
    pub flags: u16,
}

/// Simplified MADT result consumed by the SMP bring-up code.
pub struct Madt {
    pub lapic_base: u32,
    pub lapics: Vec<LocalApicEntry>,
    pub ioapics: Vec<IoApicInfo>,
    /// Interrupt-source overrides: how each ISA IRQ maps onto a global system
    /// interrupt, and the polarity/trigger mode of that line. Consumed by the
    /// I/O APIC driver, which must program redirection entries to match.
    pub interrupt_overrides: Vec<InterruptOverride>,
}

/// A local APIC entry from the MADT.
pub struct LocalApicEntry {
    pub apic_id: u32,
}

/// An I/O APIC entry from the MADT.
pub struct IoApicInfo {
    pub io_apic_id: u8,
    pub address: u32,
    pub global_irq_base: u32,
}

/// Discover ACPI MADT topology (used by SMP init).
pub fn discover() -> Result<Madt, &'static str> {
    let info = parse_madt().ok_or("MADT not found")?;
    let lapics = info
        .processors
        .iter()
        .map(|p| LocalApicEntry {
            apic_id: p.apic_id as u32,
        })
        .collect();
    let ioapics = info
        .io_apics
        .iter()
        .map(|io| IoApicInfo {
            io_apic_id: io.io_apic_id,
            address: io.io_apic_address,
            global_irq_base: io.interrupt_base,
        })
        .collect();
    Ok(Madt {
        lapic_base: info.local_apic_addr as u32,
        lapics,
        ioapics,
        interrupt_overrides: info.interrupt_overrides,
    })
}

#[derive(Clone, Copy, Debug)]
pub struct McfgRegion {
    pub base: u64,
    pub start_bus: u8,
    pub end_bus: u8,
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

fn parse_mcfg_region() -> Option<McfgRegion> {
    let rsdp = find_rsdp()?;
    if !table_identity_covers("MCFG RSDP", rsdp, core::mem::size_of::<Rsdp>() as u64) {
        return None;
    }
    let rsdp_ref = unsafe { &*(rsdp as *const Rsdp) };
    if rsdp_ref.xsdt_address == 0 {
        return None;
    }
    let entries = parse_xsdt(rsdp_ref.xsdt_address)?;
    for &entry_addr in entries.iter() {
        if entry_addr == 0 {
            continue;
        }
        if !table_identity_covers("MCFG candidate header", entry_addr, core::mem::size_of::<AcpiHeader>() as u64) {
            continue;
        }
        let hdr = unsafe { &*(entry_addr as *const AcpiHeader) };
        if &hdr.signature != b"MCFG" {
            continue;
        }
        let total_len = hdr.length as usize;
        if !table_identity_covers("MCFG", entry_addr, total_len as u64) {
            continue;
        }
        let mut off = core::mem::size_of::<AcpiHeader>() + 8; // header + reserved
        while off + 16 <= total_len {
            let p = entry_addr as usize + off;
            let base = unsafe { core::ptr::read_unaligned(p as *const u64) };
            let segment = unsafe { core::ptr::read_unaligned((p + 8) as *const u16) };
            let start_bus = unsafe { core::ptr::read_unaligned((p + 10) as *const u8) };
            let end_bus = unsafe { core::ptr::read_unaligned((p + 11) as *const u8) };
            off += 16;
            if base != 0 && segment == 0 {
                return Some(McfgRegion {
                    base,
                    start_bus,
                    end_bus,
                });
            }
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
pub fn parse_madt() -> Option<MadtInfo> {
    let rsdp = find_rsdp()?;
    if !crate::mm::identity_covers(rsdp, core::mem::size_of::<Rsdp>() as u64) {
        return None;
    }
    let rsdp_ref = unsafe { &*(rsdp as *const Rsdp) };

    // Validate signature.
    if &rsdp_ref.signature != b"RSD PTR " {
        return None;
    }

    let xsdt_addr = rsdp_ref.xsdt_address;
    if xsdt_addr == 0 {
        return None;
    }

    let entries = parse_xsdt(xsdt_addr)?;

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

    if madt_addr == 0 {
        crate::kprintln!("acpi: MADT not found in XSDT");
        return None;
    }

    let madt_hdr = unsafe { &*(madt_addr as *const AcpiHeader) };
    let madt_len = madt_hdr.length as u64;
    let madt_hdr_len = core::mem::size_of::<AcpiHeader>() as u64;
    if madt_len < madt_hdr_len {
        return None;
    }
    if !crate::mm::identity_covers(madt_addr, madt_len) {
        return None;
    }
    let madt_data_start = madt_addr + madt_hdr_len;
    let madt_data_len = madt_len - madt_hdr_len;

    let table_data = unsafe {
        core::slice::from_raw_parts(madt_data_start as *const u8, madt_data_len as usize)
    };

    // Parse the first 8 bytes: LocalInterruptControllerAddress + Flags.
    if table_data.len() < 8 {
        return None;
    }
    let local_apic_addr = u32::from_le_bytes(table_data[0..4].try_into().unwrap()) as u64;
    let flags = u32::from_le_bytes(table_data[4..8].try_into().unwrap());
    let pc_at_mode = flags & (1 << 0) != 0;

    let mut processors = Vec::new();
    let mut io_apics = Vec::new();
    let mut interrupt_overrides = Vec::new();

    let mut offset = 8usize;
    while offset + 2 <= table_data.len() {
        let entry_type = table_data[offset];
        let entry_length = table_data[offset + 1] as usize;
        if entry_length < 2 || offset + entry_length > table_data.len() {
            break;
        }
        let entry_data = &table_data[offset..offset + entry_length];

        match entry_type {
            0 => {
                // Processor Local APIC
                if entry_length >= 8 && !entry_data.is_empty() {
                    let acpi_uid = entry_data[2];
                    let apic_id = entry_data[3];
                    let enabled = entry_data[4] & (1 << 0) != 0;
                    if !enabled {
                        // Skip disabled processors.
                    } else {
                        processors.push(MadtProcessor {
                            acpi_processor_uid: acpi_uid,
                            apic_id,
                            enabled,
                        });
                    }
                }
            }
            1 => {
                // I/O APIC: bytes 2=id, 3=reserved, 4..8=address, 8..12=GSI base.
                if entry_length >= 12 {
                    let io_apic_id = entry_data[2];
                    let io_apic_address = u32::from_le_bytes(entry_data[4..8].try_into().unwrap());
                    let interrupt_base = u32::from_le_bytes(entry_data[8..12].try_into().unwrap());
                    io_apics.push(IoApicEntry {
                        io_apic_id,
                        io_apic_address,
                        interrupt_base,
                    });
                }
            }
            2 => {
                // Interrupt Override
                if entry_length >= 12 {
                    let bus = entry_data[2];
                    let source = entry_data[3];
                    let global_vector = u32::from_le_bytes(entry_data[4..8].try_into().unwrap());
                    let override_flags = u16::from_le_bytes(entry_data[10..12].try_into().unwrap());
                    interrupt_overrides.push(InterruptOverride {
                        bus,
                        source,
                        global_vector,
                        flags: override_flags,
                    });
                }
            }
            _ => {}
        }

        offset += entry_length;
    }

    crate::kprintln!(
        "acpi: MADT parsed — {} CPU(s), {} I/O APIC(s), PC/AT mode: {}",
        processors.len(),
        io_apics.len(),
        pc_at_mode
    );
    for p in &processors {
        crate::kprintln!(
            "acpi: CPU uid={} apic_id=0x{:02x} enabled={}",
            p.acpi_processor_uid,
            p.apic_id,
            p.enabled
        );
    }
    for io in &io_apics {
        crate::kprintln!(
            "acpi: IOAPIC id=0x{:02x} addr=0x{:08x} base={}",
            io.io_apic_id,
            io.io_apic_address,
            io.interrupt_base
        );
    }

    Some(MadtInfo {
        local_apic_addr,
        processors,
        io_apics,
        interrupt_overrides,
    })
}

/// Largest table this walker will copy. Every length it reads a table by comes
/// from firmware, so the bound is applied before the read, not after it.
const MAX_TABLE_BYTES: usize = 1024 * 1024;

/// The ACPI 1.0 RSDP prefix whose checksum is always present, and the ACPI 2.0
/// layout this kernel requires.
const RSDP_V1_BYTES: usize = 20;
const RSDP_V2_BYTES: usize = 36;

/// ACPI's checksum rule: the unsigned byte-sum over a table is 0.
fn checksum_ok(bytes: &[u8]) -> bool {
    bytes.iter().fold(0u8, |acc, b| acc.wrapping_add(*b)) == 0
}

/// Copy `len` bytes of firmware memory into the kernel heap, refusing when the
/// request is absurd or when the kernel's own map does not cover it.
///
/// This is the only place the report walk *copies* firmware memory; the table
/// parsers check returned table spans before reading them in place. The UEFI
/// system/configuration-table root in `find_rsdp` is a separate, ungated read.
/// Table checks use an explicit `identity_covers` refusal
/// (`parse_xsdt`, `parse_madt`, `parse_mcfg_region`, `parse_ivrs` and
/// `parse_dmar`). Before it, `report()` dereferenced a chain of
/// firmware-supplied addresses while running
/// on the kernel's page tables: an unmapped one faulted the boot with a bare
/// CR2 (register 1.25), and an over-long `length` field read past the end of a
/// table into whatever followed it. Both now come back as `None`, and the
/// caller turns that into a named refusal.
pub fn read_firmware_bytes(addr: u64, len: usize) -> Option<Vec<u8>> {
    if len == 0 || len > MAX_TABLE_BYTES {
        return None;
    }
    if !crate::mm::identity_covers(addr, len as u64) {
        return None;
    }
    // SAFETY: `identity_covers` just proved the live page tables map
    // `[addr, addr + len)`, and `len` is bounded above.
    let bytes = unsafe { core::slice::from_raw_parts(addr as *const u8, len) };
    Some(Vec::from(bytes))
}

/// The two header fields the walk needs, taken from bytes rather than by
/// dereferencing the packed [`AcpiHeader`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SdtHead {
    pub signature: [u8; 4],
    pub length: usize,
}

fn parse_head(bytes: &[u8]) -> Option<SdtHead> {
    let sig = bytes.get(0..4)?;
    let len = bytes.get(4..8)?;
    Some(SdtHead {
        signature: [sig[0], sig[1], sig[2], sig[3]],
        length: u32::from_le_bytes([len[0], len[1], len[2], len[3]]) as usize,
    })
}

/// Validate an already-copied table: signature, declared length inside the
/// copy, then the checksum over exactly that length. `name` labels the failure.
pub fn check_sdt(bytes: &[u8], signature: &[u8; 4], name: &'static str) -> Result<usize, String> {
    let hdr_size = core::mem::size_of::<AcpiHeader>();
    let Some(head) = parse_head(bytes) else {
        return Err(alloc::format!("{name}: shorter than its header"));
    };
    if head.signature != *signature {
        return Err(alloc::format!(
            "{name}: signature is {:?}",
            core::str::from_utf8(&head.signature).unwrap_or("not-ascii")
        ));
    }
    if head.length < hdr_size || head.length > bytes.len() {
        return Err(alloc::format!(
            "{name}: declares {length} bytes, copy holds {have}",
            length = head.length,
            have = bytes.len()
        ));
    }
    if !checksum_ok(&bytes[..head.length]) {
        return Err(alloc::format!(
            "{name}: checksum over {n} bytes is not zero",
            n = head.length
        ));
    }
    Ok(head.length)
}

/// Validate RSDP bytes and return the XSDT address it publishes.
pub fn check_rsdp(bytes: &[u8]) -> Result<u64, String> {
    if bytes.len() < RSDP_V2_BYTES {
        return Err(alloc::format!(
            "RSDP: only {n} bytes readable, ACPI 2.0 needs {need}",
            n = bytes.len(),
            need = RSDP_V2_BYTES
        ));
    }
    // SAFETY: length checked immediately above, and `Rsdp` is `packed`, so the
    // 36-byte layout matches the copy that was just bounded.
    let rsdp = unsafe { &*(bytes.as_ptr() as *const Rsdp) };
    if rsdp.signature != *b"RSD PTR " {
        return Err(String::from("RSDP: signature is not \"RSD PTR \""));
    }
    if !checksum_ok(&bytes[..RSDP_V1_BYTES]) {
        return Err(String::from(
            "RSDP: the always-present checksum does not balance",
        ));
    }
    if rsdp.revision < 2 {
        return Err(alloc::format!(
            "RSDP: revision {} publishes no XSDT",
            rsdp.revision
        ));
    }
    let len = rsdp.length as usize;
    if len < RSDP_V2_BYTES || len > bytes.len() {
        return Err(alloc::format!(
            "RSDP: declared length {len} outside the {have}-byte copy",
            have = bytes.len()
        ));
    }
    if !checksum_ok(&bytes[..len]) {
        return Err(alloc::format!(
            "RSDP: extended checksum over {len} bytes does not balance"
        ));
    }
    if rsdp.xsdt_address == 0 {
        return Err(String::from("RSDP: null XSDT address"));
    }
    Ok(rsdp.xsdt_address)
}

/// Validate XSDT bytes and return its non-null entry addresses.
pub fn check_xsdt(bytes: &[u8]) -> Result<Vec<u64>, String> {
    let len = check_sdt(bytes, b"XSDT", "XSDT")?;
    let body = &bytes[core::mem::size_of::<AcpiHeader>()..len];
    let entries: Vec<u64> = body
        .chunks_exact(8)
        .map(|c| u64::from_le_bytes([c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7]]))
        .filter(|addr| *addr != 0)
        .collect();
    if entries.is_empty() {
        return Err(String::from("XSDT: no usable entries"));
    }
    Ok(entries)
}

/// What the RSDP -> XSDT -> MADT walk proved, for the boot log and the test.
#[derive(Clone, Copy, Debug)]
pub struct AcpiProof {
    pub rsdp: u64,
    pub xsdt: u64,
    pub xsdt_len: usize,
    pub entries: usize,
    pub madt: u64,
    pub madt_len: usize,
}

/// Walk the ACPI table chain and validate it, instead of trusting it.
///
/// Before this, `report()` read the pointers and printed whatever came back, so
/// a table the kernel had no mapping for faulted the whole boot with a bare
/// CR2, and a table that was present but corrupt produced a confident wrong
/// answer about the CPU count. Every failure here is a name, and every read is
/// bounded by a copy that checks the map first.
pub fn check_tables() -> Result<AcpiProof, String> {
    let rsdp_addr =
        find_rsdp().ok_or_else(|| String::from("no RSDP in the UEFI configuration table"))?;
    let rsdp_bytes = read_firmware_bytes(rsdp_addr, RSDP_V2_BYTES)
        .ok_or_else(|| alloc::format!("RSDP at 0x{rsdp_addr:x} is not mapped"))?;
    let xsdt = check_rsdp(&rsdp_bytes)?;

    let hdr_size = core::mem::size_of::<AcpiHeader>();
    let xhead = read_firmware_bytes(xsdt, hdr_size)
        .ok_or_else(|| alloc::format!("XSDT at 0x{xsdt:x} is not mapped"))?;
    let xsdt_len = parse_head(&xhead).map(|h| h.length).unwrap_or(0);
    let xsdt_bytes = read_firmware_bytes(xsdt, xsdt_len)
        .ok_or_else(|| alloc::format!("XSDT at 0x{xsdt:x} declares {xsdt_len} unreadable bytes"))?;
    let entries = check_xsdt(&xsdt_bytes)?;

    let mut madt = 0u64;
    let mut madt_len = 0usize;
    let mut skipped = 0usize;
    for entry in &entries {
        let Some(hdr) = read_firmware_bytes(*entry, hdr_size) else {
            skipped += 1;
            continue;
        };
        let Some(head) = parse_head(&hdr) else {
            continue;
        };
        if head.signature != *b"APIC" {
            continue;
        }
        madt = *entry;
        let body = read_firmware_bytes(madt, head.length).ok_or_else(|| {
            alloc::format!(
                "MADT at 0x{madt:x} declares {} unreadable bytes",
                head.length
            )
        })?;
        madt_len = check_sdt(&body, b"APIC", "MADT")?;
        break;
    }
    if madt == 0 {
        return Err(alloc::format!(
            "no MADT (APIC) among {n} XSDT entries, {skipped} unreadable",
            n = entries.len()
        ));
    }

    Ok(AcpiProof {
        rsdp: rsdp_addr,
        xsdt,
        xsdt_len,
        entries: entries.len(),
        madt,
        madt_len,
    })
}

/// A DRHD (DMA Remapping Hardware Unit Definition) entry from the DMAR table.
#[derive(Clone, Debug)]
pub struct DmarDrhd {
    pub register_base: u64,
    pub segment_number: u16,
    pub include_all: bool,
    pub device_scopes: Vec<DmarDeviceScope>,
}

/// A PCI device scope nested in a DMAR DRHD entry.
#[derive(Clone, Debug)]
pub struct DmarDeviceScope {
    pub scope_type: u8,
    pub start_bus: u8,
    pub device: u8,
    pub function: u8,
}

/// An AMD-Vi IVHD (I/O Virtualization Hardware Definition) entry.
#[derive(Clone, Debug)]
pub struct IvrsIvhd {
    pub register_base: u64,
    pub segment_number: u16,
    pub device_id: u16,
}

/// Parse the IVRS (AMD I/O Virtualization Reporting Structure) table.
pub fn parse_ivrs() -> Option<Vec<IvrsIvhd>> {
    let rsdp = find_rsdp()?;
    if !table_identity_covers("IVRS RSDP", rsdp, core::mem::size_of::<Rsdp>() as u64) {
        return None;
    }
    let rsdp_ref = unsafe { &*(rsdp as *const Rsdp) };
    let xsdt_addr = rsdp_ref.xsdt_address;
    if xsdt_addr == 0 { return None; }
    let entries = parse_xsdt(xsdt_addr)?;
    let mut ivrs_addr = 0;
    for &entry_addr in entries.iter() {
        if entry_addr == 0 { continue; }
        if !table_identity_covers("IVRS candidate header", entry_addr, core::mem::size_of::<AcpiHeader>() as u64) {
            continue;
        }
        let hdr = unsafe { &*(entry_addr as *const AcpiHeader) };
        if &hdr.signature == b"IVRS" { ivrs_addr = entry_addr; break; }
    }
    if ivrs_addr == 0 { return None; }
    let table_hdr = unsafe { &*(ivrs_addr as *const AcpiHeader) };
    let header_len = core::mem::size_of::<AcpiHeader>();
    let table_len = table_hdr.length as usize;
    if table_len < header_len {
        return None;
    }
    if !table_identity_covers("IVRS", ivrs_addr, table_len as u64) {
        return None;
    }
    let table_data = unsafe { core::slice::from_raw_parts((ivrs_addr + header_len as u64) as *const u8, table_len - header_len) };
    if table_data.len() < 8 { return None; }
    let mut offset = 8usize;
    let mut ivhds = Vec::new();
    while offset + 4 <= table_data.len() {
        let entry_type = table_data[offset];
        let entry_length = u16::from_le_bytes([table_data[offset + 2], table_data[offset + 3]]) as usize;
        if entry_length < 4 || offset + entry_length > table_data.len() { break; }
        if matches!(entry_type, 0x10 | 0x11 | 0x40) && entry_length >= 24 {
            let device_id = u16::from_le_bytes([table_data[offset + 4], table_data[offset + 5]]);
            let register_base = u64::from_le_bytes(table_data[offset + 8..offset + 16].try_into().unwrap());
            let segment_number = if entry_length >= 20 { u16::from_le_bytes([table_data[offset + 16], table_data[offset + 17]]) } else { 0 };
            ivhds.push(IvrsIvhd { register_base, segment_number, device_id });
        }
        offset += entry_length;
    }
    if ivhds.is_empty() {
        for candidate in 0..table_data.len().saturating_sub(24) {
            let entry_type = table_data[candidate];
            let entry_length = u16::from_le_bytes([table_data[candidate + 2], table_data[candidate + 3]]) as usize;
            if matches!(entry_type, 0x10 | 0x11 | 0x40) && entry_length >= 24 && candidate + entry_length <= table_data.len() {
                let register_base = u64::from_le_bytes(table_data[candidate + 8..candidate + 16].try_into().unwrap());
                if register_base != 0 {
                    let device_id = u16::from_le_bytes([table_data[candidate + 4], table_data[candidate + 5]]);
                    let segment_number = u16::from_le_bytes([table_data[candidate + 16], table_data[candidate + 17]]);
                    ivhds.push(IvrsIvhd { register_base, segment_number, device_id });
                    break;
                }
            }
        }
    }
    if ivhds.is_empty() { None } else { Some(ivhds) }
}

/// Parse the DMAR (Intel VT-d) table and return the list of DRHD units.
pub fn parse_dmar() -> Option<Vec<DmarDrhd>> {
    let rsdp = find_rsdp()?;
    if !table_identity_covers("DMAR RSDP", rsdp, core::mem::size_of::<Rsdp>() as u64) {
        return None;
    }
    let rsdp_ref = unsafe { &*(rsdp as *const Rsdp) };
    let xsdt_addr = rsdp_ref.xsdt_address;
    if xsdt_addr == 0 {
        return None;
    }
    let entries = parse_xsdt(xsdt_addr)?;
    let mut dmar_addr: u64 = 0;
    for &entry_addr in entries.iter() {
        if entry_addr == 0 {
            continue;
        }
        if !table_identity_covers("DMAR candidate header", entry_addr, core::mem::size_of::<AcpiHeader>() as u64) {
            continue;
        }
        let hdr = unsafe { &*(entry_addr as *const AcpiHeader) };
        if &hdr.signature == b"DMAR" {
            dmar_addr = entry_addr;
            break;
        }
    }
    if dmar_addr == 0 {
        return None;
    }
    let dmar_hdr = unsafe { &*(dmar_addr as *const AcpiHeader) };
    let data_start = dmar_addr + core::mem::size_of::<AcpiHeader>() as u64;
    let header_len = core::mem::size_of::<AcpiHeader>();
    let table_len = dmar_hdr.length as usize;
    if table_len < header_len {
        return None;
    }
    if !table_identity_covers("DMAR", dmar_addr, table_len as u64) {
        return None;
    }
    let data_len = table_len - header_len;
    let table_data = unsafe { core::slice::from_raw_parts(data_start as *const u8, data_len) };

    if table_data.len() < 12 {
        return None;
    }
    let mut offset = 12usize;
    let mut drhds = Vec::new();
    while offset + 4 <= table_data.len() {
        let entry_type = u16::from_le_bytes([table_data[offset], table_data[offset + 1]]);
        let entry_length = u16::from_le_bytes([table_data[offset + 2], table_data[offset + 3]]) as usize;
        if entry_length < 4 || offset + entry_length > table_data.len() {
            break;
        }
        if entry_type == 0 {
            if entry_length >= 16 {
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
                let mut scopes = Vec::new();
                let mut scope_offset = offset + 16;
                while scope_offset + 6 <= offset + entry_length {
                    let scope_type = table_data[scope_offset];
                    let scope_length = table_data[scope_offset + 1] as usize;
                    if scope_length < 6 || scope_offset + scope_length > offset + entry_length {
                        break;
                    }
                    if scope_type == 1 && scope_length >= 8 {
                        scopes.push(DmarDeviceScope {
                            scope_type,
                            start_bus: table_data[scope_offset + 5],
                            device: table_data[scope_offset + 6],
                            function: table_data[scope_offset + 7],
                        });
                    }
                    scope_offset += scope_length;
                }
                drhds.push(DmarDrhd {
                    register_base,
                    segment_number: segment,
                    include_all,
                    device_scopes: scopes,
                });
            }
        }
        offset += entry_length;
    }
    if drhds.is_empty() {
        None
    } else {
        Some(drhds)
    }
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
            if let Some(info) = parse_madt() {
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
