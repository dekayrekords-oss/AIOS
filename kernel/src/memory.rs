//! UEFI memory discovery -> kernel memory descriptor DB + manifest report.
//!
//! Source of truth for physical memory in the boot phase is the UEFI memory
//! map, as recommended by the boot strategy ADR-0001. No BIOS/E820 probing is
//! performed; the firmware already knows the machine.
//!
//! [`MemoryDb`] is the atomic snapshot ("atom") of the descriptor list that
//! the kernel keeps for its lifetime. The manifest memory section, the `mem`
//! and `memdb` shell commands, and the Phase 1b frame allocator all read from
//! this one snapshot rather than re-querying the firmware each time.

use log::info;
use uefi::boot;
use uefi::boot::MemoryType;
use uefi::mem::memory_map::{MemoryDescriptor, MemoryMap};

const PAGE_SIZE: u64 = 4096;
const MIB: u64 = 1024 * 1024;

/// Max descriptors the kernel snapshot can hold (the UEFI map fits easily).
/// The snapshot lives in a fixed static array so it survives ExitBootServices
/// and is not reclaimed by the kernel's own allocators.
const MAX_DESCRIPTORS: usize = 512;

/// Regions that the OS may treat as usable RAM after exit from boot services.
/// Per UEFI spec these are the reassignable types.
pub fn is_usable(ty: MemoryType) -> bool {
    matches!(
        ty,
        MemoryType::LOADER_CODE
            | MemoryType::LOADER_DATA
            | MemoryType::BOOT_SERVICES_CODE
            | MemoryType::BOOT_SERVICES_DATA
            | MemoryType::CONVENTIONAL
            | MemoryType::ACPI_RECLAIM
    )
}

/// Regions the kernel does not own but still reads after `load_cr3`.
///
/// Deliberately *not* folded into [`is_usable`], because that predicate feeds
/// `FrameAlloc::new`: admitting runtime-services memory there would let the
/// allocator hand the page holding the EFI system table to a process. The
/// question here is narrower -- the identity map already covers these types
/// throughout the low 2 GiB window, so on a machine with more than 2 GiB of
/// RAM the same coverage has to follow them upward or the first read of the
/// system table faults (register 1.25: RSDP is `AcpiReclaim`, so it maps,
/// while the system table and its configuration-table array are
/// `RuntimeServicesData` and do not).
///
/// `RESERVED` is not on this list. The 2..4 GiB MMIO hole and the
/// multi-gigabyte reserved blob at the top of an address space both show up
/// with that type on the configurations this kernel boots on, and mapping
/// them is the exact cost the extent-based map exists to avoid. If a future
/// machine needs it, `acpi::read_firmware_bytes` refuses the read by name
/// rather than assuming the mapping is there.
pub fn is_firmware_data(ty: MemoryType) -> bool {
    matches!(
        ty,
        MemoryType::RUNTIME_SERVICES_DATA | MemoryType::ACPI_NON_VOLATILE
    )
}

fn type_name(ty: MemoryType) -> &'static str {
    match ty {
        MemoryType::RESERVED => "Reserved",
        MemoryType::LOADER_CODE => "LoaderCode",
        MemoryType::LOADER_DATA => "LoaderData",
        MemoryType::BOOT_SERVICES_CODE => "BootServicesCode",
        MemoryType::BOOT_SERVICES_DATA => "BootServicesData",
        MemoryType::RUNTIME_SERVICES_CODE => "RuntimeServicesCode",
        MemoryType::RUNTIME_SERVICES_DATA => "RuntimeServicesData",
        MemoryType::CONVENTIONAL => "Conventional",
        MemoryType::UNUSABLE => "Unusable",
        MemoryType::ACPI_RECLAIM => "AcpiReclaim",
        MemoryType::ACPI_NON_VOLATILE => "AcpiNvs",
        MemoryType::MMIO => "Mmio",
        MemoryType::MMIO_PORT_SPACE => "MmioPort",
        MemoryType::PAL_CODE => "PalCode",
        MemoryType::PERSISTENT_MEMORY => "PersistentMem",
        MemoryType::UNACCEPTED => "Unaccepted",
        _ => "Other",
    }
}

/// Snapshot of the UEFI memory map captured once at boot. Stored in a fixed
/// static array (not the heap) so it remains valid after ExitBootServices.
pub struct MemoryDb {
    entries: [MemoryDescriptor; MAX_DESCRIPTORS],
    len: usize,
}

impl MemoryDb {
    /// Capture the boot-time memory map as an atomic descriptor snapshot.
    pub fn capture(owner: MemoryType) -> Result<Self, uefi::Status> {
        let map = boot::memory_map(owner).map_err(|e| e.status())?;
        let mut entries = [MemoryDescriptor::default(); MAX_DESCRIPTORS];
        let mut len = 0usize;
        for desc in map.entries().take(MAX_DESCRIPTORS) {
            entries[len] = *desc;
            len += 1;
        }
        Ok(MemoryDb { entries, len })
    }

    /// Empty snapshot (firmware map failure fallback so the shell still runs).
    pub fn empty() -> Self {
        MemoryDb {
            entries: [MemoryDescriptor::default(); MAX_DESCRIPTORS],
            len: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn entries(&self) -> &[MemoryDescriptor] {
        &self.entries[..self.len]
    }

    /// Pages in reusable ("usable RAM") regions.
    pub fn usable_pages(&self) -> u64 {
        self.entries
            .iter()
            .filter(|d| is_usable(d.ty))
            .map(|d| d.page_count)
            .sum()
    }

    /// Highest physical address covered by any usable memory descriptor.
    pub fn top_address(&self) -> u64 {
        self.entries
            .iter()
            .take(self.len)
            .filter(|d| is_usable(d.ty))
            .map(|d| d.phys_start + d.page_count * PAGE_SIZE)
            .max()
            .unwrap_or(0)
    }
}

/// Print the Memory section of the manifest from the snapshot.
pub fn report(db: &MemoryDb) {
    info!("Memory:");
    let mut max_end = 0u64;
    for (i, desc) in db.entries().iter().enumerate() {
        let pages = desc.page_count;
        let size_kib = pages * PAGE_SIZE / 1024;
        max_end = max_end.max(desc.phys_start + pages * PAGE_SIZE);
        // First few regions only keep the log readable.
        if i < 12 {
            info!(
                "  region[{i}]: start=0x{:016x} size={size_kib:>7} KiB  {type}",
                desc.phys_start,
                type = type_name(desc.ty)
            );
        }
    }

    info!(
        "  Total mapped: {} regions, {} regions shown",
        db.len(),
        db.len().min(12)
    );
    info!("  Usable RAM:   {} MB", db.usable_pages() * PAGE_SIZE / MIB);
    info!("  Top address:  {max_end:#018x}");
}

/// Print a complete descriptor atom dump (all regions, one line each).
pub fn report_all(db: &MemoryDb) {
    for (i, desc) in db.entries().iter().enumerate() {
        let pages = desc.page_count;
        let size_kib = pages * PAGE_SIZE / 1024;
        info!(
            "  atom[{i}]: start=0x{:016x} pages={pages:>6} ({size_kib:>7} KiB)  {type}",
            desc.phys_start,
            type = type_name(desc.ty)
        );
    }
}
