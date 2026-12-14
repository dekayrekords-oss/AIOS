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

use core::cell::UnsafeCell;
use core::mem::MaybeUninit;
use core::sync::atomic::{AtomicBool, Ordering};

use log::info;
use uefi::boot;
use uefi::boot::MemoryType;
use uefi::mem::memory_map::{MemoryDescriptor, MemoryMap, MemoryMapOwned};

const PAGE_SIZE: u64 = 4096;
const MIB: u64 = 1024 * 1024;

/// Capacity of [`MemoryDb`]. The live snapshot is [`MEMORY_DB`], not this
/// constant and not a `boot_main` stack local.
pub const MAX_DESCRIPTORS: usize = 512;

/// Descriptors `uefi` 0.33 adds past the `GetMemoryMap` size query
/// (`MemoryMapBackingMemory::safe_allocation_size_hint`, `EXTRA_ENTRIES`).
/// `boot::memory_map` applies this margin to its own buffer. The stored
/// snapshot still fails closed above [`MAX_DESCRIPTORS`].
pub const MAP_BUFFER_EXTRA_ENTRIES: usize = 8;

/// Why [`MemoryDb::capture`] produced no snapshot.
pub enum CaptureError {
    /// `GetMemoryMap` failed. Boot services are still active.
    Firmware(uefi::Status),
    /// The map has more descriptors than [`MAX_DESCRIPTORS`]. The returned
    /// buffer already includes [`MAP_BUFFER_EXTRA_ENTRIES`] of growth room;
    /// a map that still does not fit is not stored.
    ExceedsCapacity,
}

/// Regions that the OS may treat as usable RAM after exit from boot services.
/// Per UEFI spec these are the reassignable types. The frame pool is narrower
/// still: ACPI reclaim is reassignable *only after* the OS has taken the memory
/// back, and this kernel never calls ExitBootServices, so
/// [`FrameAlloc::new`](crate::mm::pmm) excludes it through
/// [`is_acpi_reclaim`] while the parsers keep reading the tables in place.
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

/// ACPI tables the kernel keeps reading. Mapped (see [`is_firmware_data`]'s
/// sibling list in `capture_phys_ranges`), never handed to the frame
/// allocator: no table is copied, and `acpi::check_tables`, `parse_madt`,
/// `parse_dmar`, `parse_ivrs` and `parse_mcfg_region` all re-read the
/// firmware pages after boot. ExitBootServices is not sufficient to reclaim
/// pages whose tables these readers still reference.
pub fn is_acpi_reclaim(ty: MemoryType) -> bool {
    matches!(ty, MemoryType::ACPI_RECLAIM)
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

/// Snapshot of the UEFI memory map, captured once at boot.
///
/// The value lives in the kernel static `MEMORY_DB`. `boot_main` installs
/// it once, and every later reader shares it read-only. It is not a
/// `boot_main` local: that frame is the firmware stack, and
/// `tail_jump_to_stack` never returns to it.
pub struct MemoryDb {
    entries: [MemoryDescriptor; MAX_DESCRIPTORS],
    len: usize,
}

impl MemoryDb {
    /// Capture the boot-time memory map as an atomic descriptor snapshot.
    ///
    /// A map longer than [`MAX_DESCRIPTORS`] is [`CaptureError::ExceedsCapacity`].
    /// The caller halts. This function does not keep a prefix.
    pub fn capture(owner: MemoryType) -> Result<Self, CaptureError> {
        let map = boot::memory_map(owner).map_err(|e| CaptureError::Firmware(e.status()))?;
        let mut entries = [MemoryDescriptor::default(); MAX_DESCRIPTORS];
        let mut len = 0usize;
        for desc in map.entries() {
            if len >= MAX_DESCRIPTORS {
                return Err(CaptureError::ExceedsCapacity);
            }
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

    /// Adopt the map the handoff returned (EBS C4).
    ///
    /// `exit_boot_services` validates its own key before it exits, so the map
    /// it hands back — the `GetMemoryMap` it took immediately before that
    /// firmware call, descriptor types included — is the one the exit was
    /// performed against. Every descriptor is copied into the kernel's buffer:
    /// `None` when the map is longer than [`MAX_DESCRIPTORS`], which is the
    /// caller's post-exit halt. No prefix is kept, and the sizing map this
    /// buffer previously held is not consulted.
    pub fn from_final_map(map: &MemoryMapOwned) -> Option<Self> {
        let mut entries = [MemoryDescriptor::default(); MAX_DESCRIPTORS];
        let mut len = 0usize;
        for desc in map.entries() {
            if len >= MAX_DESCRIPTORS {
                return None;
            }
            entries[len] = *desc;
            len += 1;
        }
        Some(MemoryDb { entries, len })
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
    ///
    /// `None` when a usable descriptor's end overflows `u64`: the malformed
    /// descriptor is refused, never wrapped into a bound. Every consumer that
    /// needs this bound fails closed on `None` (see [`descriptor_end`]).
    pub fn top_address(&self) -> Option<u64> {
        let mut top = 0u64;
        for d in self.entries.iter().take(self.len) {
            if !is_usable(d.ty) {
                continue;
            }
            top = top.max(descriptor_end(d.phys_start, d.page_count)?);
        }
        Some(top)
    }
}

/// The exclusive end of a descriptor's page range, checked.
///
/// `phys_start + page_count * PAGE_SIZE` over `u64` is malformed firmware
/// input, and every consumer that trusts an end — [`MemoryDb::top_address`]
/// (mem_top), `FrameAlloc::new`'s regions, `capture_phys_ranges` — would
/// otherwise wrap it into a bound built from garbage. `None` is the refusal:
/// callers fail closed (refuse the map or the pool) rather than silently
/// wrapping.
pub fn descriptor_end(phys_start: u64, page_count: u64) -> Option<u64> {
    page_count
        .checked_mul(PAGE_SIZE)
        .and_then(|len| phys_start.checked_add(len))
}

/// One-shot slot for the boot snapshot.
///
/// `UnsafeCell` keeps the bytes writable. An immutable static with a constant
/// initializer would land in `.rdata` (the same reason `HEAP_MEM` is not one),
/// and the write in `install` would fault. This is not `static mut`: after the
/// release store every reader shares `&MemoryDb`.
struct MemoryDbSlot(UnsafeCell<MaybeUninit<MemoryDb>>);

// Written once on the BSP in `install`, before any reader and before the APs
// start. The release store publishes that write. The bytes are immutable
// after it, so sharing the slot is sound.
unsafe impl Sync for MemoryDbSlot {}

static MEMORY_DB: MemoryDbSlot = MemoryDbSlot(UnsafeCell::new(MaybeUninit::uninit()));

static MEMORY_DB_READY: AtomicBool = AtomicBool::new(false);

/// Move `db` into `MEMORY_DB` and publish it.
///
/// `boot_main` calls this once, before `tail_jump_to_stack` abandons the
/// firmware stack. The write happens first. The release store is what
/// [`installed`] waits on.
pub fn install(db: MemoryDb) {
    assert!(
        !MEMORY_DB_READY.load(Ordering::Relaxed),
        "MemoryDb installed twice"
    );
    // SAFETY: the one-shot check passed, so the slot is still uninitialized
    // and no reader has passed `installed`.
    unsafe {
        (*MEMORY_DB.0.get()).write(db);
    }
    MEMORY_DB_READY.store(true, Ordering::Release);
}

/// The installed snapshot, shared and read-only for the rest of the run.
pub fn installed() -> &'static MemoryDb {
    assert!(
        MEMORY_DB_READY.load(Ordering::Acquire),
        "MemoryDb read before install"
    );
    // SAFETY: the acquire load pairs with `install`'s release store, which
    // runs only after the slot has been written.
    unsafe { (*MEMORY_DB.0.get()).assume_init_ref() }
}

/// Print the Memory section of the manifest from the snapshot.
pub fn report(db: &MemoryDb) {
    info!("Memory:");
    let mut max_end = 0u64;
    for (i, desc) in db.entries().iter().enumerate() {
        let pages = desc.page_count;
        // Diagnostic only: the bound is printed, never trusted, so saturating
        // arithmetic keeps the log honest for a malformed descriptor while the
        // policy consumers refuse it through `descriptor_end`.
        let end = desc
            .phys_start
            .saturating_add(pages.saturating_mul(PAGE_SIZE));
        let size_kib = end.saturating_sub(desc.phys_start) / 1024;
        max_end = max_end.max(end);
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
        // Diagnostic only (see `report`): saturating so a malformed descriptor
        // cannot wrap the printed size.
        let size_kib = pages.saturating_mul(PAGE_SIZE) / 1024;
        info!(
            "  atom[{i}]: start=0x{:016x} pages={pages:>6} ({size_kib:>7} KiB)  {type}",
            desc.phys_start,
            type = type_name(desc.ty)
        );
    }
}
