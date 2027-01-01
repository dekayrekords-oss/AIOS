//! Pure, host-testable validation and placement rules for user shared memory.
//!
//! No `crate::` dependencies and no allocator, so `xtask/src/shm_tests.rs`
//! compiles this exact file into the host test binary and exercises the same
//! rules the kernel enforces.
//!
//! Device-memory (VRAM) admission is the one exception: `DMEM_UNIT_BYTES`,
//! `MAX_DMEM_BYTES`, `ResourceQuotas::gpu_service_default`, the two device
//! `QuotaError` variants, `round_dmem_bytes` and `check_dmem_alloc_quota` are
//! `#[cfg(test)]`. They model the GPU-6 DMA path together with
//! `kernel/src/gpu/ledger.rs`, which is host-only as well: the kernel has no
//! device allocator and no GPU service process yet, so nothing in it can charge
//! or refuse device memory. They are compiled and exercised only by the host
//! tests (`xtask/src/gpu_tests.rs`). The kernel caller that lands with the DMA
//! path removes these attributes, and `dmem_items_are_host_scoped` in that test
//! file names exactly this set.

/// Size of a 4 KiB page.
pub const PAGE_SIZE: u64 = 4096;

/// Number of 4 KiB pages in one 2 MiB huge page.
pub const HUGE_PAGE_PAGES: u64 = 512;

/// Size of a 2 MiB huge page in bytes.
pub const HUGE_PAGE_SIZE: u64 = HUGE_PAGE_PAGES * PAGE_SIZE;

/// `SYS_SHM_CREATE` flag bit 0: frames never move or get reclaimed under pressure.
pub const SHM_PINNED: u64 = 1 << 0;

/// `SYS_SHM_CREATE` flag bit 1: back and map the region with 2 MiB huge pages
/// (requires `pages` to be a multiple of 512 and 2 MiB physical/virtual alignment;
/// fails cleanly rather than falling back to 4 KiB pages).
pub const SHM_HUGE: u64 = 1 << 1;

/// Valid `SYS_SHM_CREATE` flag mask.
pub const SHM_FLAGS_MASK: u64 = SHM_PINNED | SHM_HUGE;

/// Hard cap on pages in one `SYS_SHM_CREATE` call (`ROBOTICS_BUS_SPEC.md` §3.1:
/// 16384 pages = 64 MiB).
pub const MAX_SHM_PAGES: u64 = 16384;

/// Minimum PMM free pages reserved as kernel/`Rt` headroom after an SHM allocation.
pub const SHM_PMM_HEADROOM_PAGES: u64 = 1024;

/// Hard per-process cap on pinned DMA pages (131072 pages = 512 MiB, the GPU
/// service staging ceiling in `docs/research/GPU_MEMORY_QUOTA.md` §3).
pub const MAX_PINNED_PAGES: u64 = 131_072;

/// Device-memory accounting unit: `dmem_bytes` is counted in 1 MiB units.
#[cfg(test)]
pub const DMEM_UNIT_BYTES: u64 = 1 << 20;

/// Largest single device grant: 20 GiB (`GPU_MEMORY_QUOTA.md` §4).
#[cfg(test)]
pub const MAX_DMEM_BYTES: u64 = 21_474_836_480;

/// Per-process resource ceilings (`M2-1`, extended by GPU-6).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResourceQuotas {
    /// Maximum concurrent live handles in `HandleTable` (clamped at `MAX_HANDLES`).
    pub max_handles: u16,
    /// Maximum cumulative SHM pages created by this process (live owned creation usage).
    pub max_shm_pages: u64,
    /// Maximum concurrent SHM regions created/held by this process.
    pub max_shm_regions: u16,
    /// Maximum concurrent open files held by this process.
    pub max_open_files: u16,
    /// Maximum live host pages pinned for DMA by this process.
    pub max_pinned_pages: u64,
    /// Maximum live device memory (VRAM) charged to this process, in bytes.
    pub max_dmem_bytes: u64,
}

impl ResourceQuotas {
    /// Conservative ceilings for `BestEffort` AI/background workloads.
    pub const fn best_effort_default() -> Self {
        Self {
            max_handles: 32,
            max_shm_pages: 4096, // 16 MiB
            max_shm_regions: 16,
            max_open_files: 8,
            max_pinned_pages: 512, // 2 MiB
            max_dmem_bytes: 0,
        }
    }

    /// Standard ceilings for `Normal` services (preserves all M1/IPC/bus ceilings).
    pub const fn normal_default() -> Self {
        Self {
            max_handles: 64,
            max_shm_pages: MAX_SHM_PAGES, // 64 MiB
            max_shm_regions: 128,
            max_open_files: 32,
            max_pinned_pages: 32_768, // 128 MiB
            max_dmem_bytes: 0,
        }
    }

    /// `Rt` services: `Normal` except for a much smaller pinned ceiling.
    pub const fn rt_default() -> Self {
        let mut q = Self::normal_default();
        q.max_pinned_pages = 1024; // 4 MiB
        q
    }

    /// GPU service: `Normal` plus the supervisor-issued `Device` capability.
    ///
    /// Production API (`docs/GEMINI_BUS_LEDGER.md`, `docs/plans/GPU6_DMA_BUFFERS.md`).
    /// Host-only until the kernel spawns a GPU service (see the module docs).
    #[cfg(test)]
    pub const fn gpu_service_default() -> Self {
        let mut q = Self::normal_default();
        q.max_pinned_pages = MAX_PINNED_PAGES; // 512 MiB
        q.max_dmem_bytes = MAX_DMEM_BYTES; // 20 GiB
        q
    }
}

/// Live per-process resource usage tracked against [`ResourceQuotas`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ResourceUsage {
    pub handles: u16,
    pub shm_pages: u64,
    pub shm_regions: u16,
    pub open_files: u16,
    pub pinned_pages: u64,
    pub dmem_bytes: u64,
}

/// Frame-lifetime SHM charges owned by one process generation.
///
/// Handles and mapping references can outlive the creator. Keep ordinary and
/// pinned pages together until the backing frames are actually returned.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ShmFrameUsage {
    pub pages: u64,
    pub pinned_pages: u64,
}

impl ShmFrameUsage {
    pub const EMPTY: Self = Self {
        pages: 0,
        pinned_pages: 0,
    };

    /// Check every create limit before changing either charge. The caller holds
    /// the process-table lock through this reservation and the region count.
    /// Argument validation belongs to `validate_create`, before admission.
    pub fn reserve(
        &mut self,
        quotas: ResourceQuotas,
        mut usage: ResourceUsage,
        pages: u64,
        flags: u64,
        free_pmm_pages: u64,
        headroom_pages: u64,
    ) -> Result<(), QuotaError> {
        usage.shm_pages = self.pages;
        usage.pinned_pages = self.pinned_pages;
        check_shm_create_quota(quotas, usage, pages, free_pmm_pages, headroom_pages)?;
        if flags & SHM_PINNED != 0 {
            check_pinned_alloc_quota(quotas, usage, pages, free_pmm_pages, headroom_pages)?;
            // Admission checked both additions; neither counter changes on refusal.
            self.pinned_pages += pages;
        }
        self.pages += pages;
        Ok(())
    }

    /// Credit a failed create that left no allocation, or a successful frame
    /// return. Closing a handle or reaping a process alone is not a credit.
    pub fn release(&mut self, pages: u64, pinned: bool) {
        self.pages = self.pages.saturating_sub(pages);
        if pinned {
            self.pinned_pages = self.pinned_pages.saturating_sub(pages);
        }
    }
}

/// Reason a per-process quota or PMM headroom gate refused an allocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuotaError {
    HandleQuotaExceeded,
    ShmPagesQuotaExceeded,
    ShmRegionsQuotaExceeded,
    OpenFileQuotaExceeded,
    InsufficientPmmHeadroom,
    PinnedQuotaExceeded,
    /// Device-memory refusals: host-only with `check_dmem_alloc_quota`.
    #[cfg(test)]
    DmemQuotaExceeded,
    #[cfg(test)]
    DeviceLedgerExceeded,
}

impl QuotaError {
    pub const fn as_str(self) -> &'static str {
        match self {
            QuotaError::HandleQuotaExceeded => "quota: max_handles exceeded",
            QuotaError::ShmPagesQuotaExceeded => "quota: max_shm_pages exceeded",
            QuotaError::ShmRegionsQuotaExceeded => "quota: max_shm_regions exceeded",
            QuotaError::OpenFileQuotaExceeded => "quota: max_open_files exceeded",
            QuotaError::InsufficientPmmHeadroom => "shared: insufficient PMM headroom",
            QuotaError::PinnedQuotaExceeded => "quota: max_pinned_pages exceeded",
            #[cfg(test)]
            QuotaError::DmemQuotaExceeded => "quota: max_dmem_bytes exceeded",
            #[cfg(test)]
            QuotaError::DeviceLedgerExceeded => "gpu: device ledger exhausted",
        }
    }
}

/// Check whether `usage` may allocate one more handle within `quotas`.
pub const fn check_handle_quota(
    quotas: ResourceQuotas,
    usage: ResourceUsage,
) -> Result<(), QuotaError> {
    if usage.handles >= quotas.max_handles {
        Err(QuotaError::HandleQuotaExceeded)
    } else {
        Ok(())
    }
}

/// Check whether `usage` may open one more file within `quotas`.
pub const fn check_open_file_quota(
    quotas: ResourceQuotas,
    usage: ResourceUsage,
) -> Result<(), QuotaError> {
    if usage.open_files >= quotas.max_open_files {
        Err(QuotaError::OpenFileQuotaExceeded)
    } else {
        Ok(())
    }
}

/// Check whether `usage` may create a new SHM region of `pages` pages within
/// `quotas`, and whether `free_pmm_pages` leaves at least `headroom_pages`.
pub const fn check_shm_create_quota(
    quotas: ResourceQuotas,
    usage: ResourceUsage,
    pages: u64,
    free_pmm_pages: u64,
    headroom_pages: u64,
) -> Result<(), QuotaError> {
    if usage.handles >= quotas.max_handles {
        return Err(QuotaError::HandleQuotaExceeded);
    }
    if usage.shm_regions >= quotas.max_shm_regions {
        return Err(QuotaError::ShmRegionsQuotaExceeded);
    }
    match usage.shm_pages.checked_add(pages) {
        Some(next_pages) if next_pages <= quotas.max_shm_pages => {}
        _ => return Err(QuotaError::ShmPagesQuotaExceeded),
    }
    if free_pmm_pages < pages.saturating_add(headroom_pages) {
        return Err(QuotaError::InsufficientPmmHeadroom);
    }
    Ok(())
}

/// Round DMA/device-memory bytes up to [`DMEM_UNIT_BYTES`]; zero or overflow is `None`.
#[cfg(test)]
pub const fn round_dmem_bytes(bytes: u64) -> Option<u64> {
    if bytes == 0 {
        return None;
    }
    match bytes.checked_add(DMEM_UNIT_BYTES - 1) {
        Some(rounded) => Some(rounded / DMEM_UNIT_BYTES * DMEM_UNIT_BYTES),
        None => None,
    }
}

/// Check whether `usage` may pin `pages` more host pages for DMA within
/// `quotas`, leaving at least `headroom_pages` PMM pages free.
///
/// Production API for the GPU6 DMA path. The kernel already calls it through
/// `ShmFrameUsage::reserve` for pinned SHM creates.
pub const fn check_pinned_alloc_quota(
    quotas: ResourceQuotas,
    usage: ResourceUsage,
    pages: u64,
    free_pmm_pages: u64,
    headroom_pages: u64,
) -> Result<(), QuotaError> {
    if usage.handles >= quotas.max_handles {
        return Err(QuotaError::HandleQuotaExceeded);
    }
    match usage.pinned_pages.checked_add(pages) {
        Some(next_pages) if next_pages <= quotas.max_pinned_pages => {}
        _ => return Err(QuotaError::PinnedQuotaExceeded),
    }
    if free_pmm_pages < pages.saturating_add(headroom_pages) {
        return Err(QuotaError::InsufficientPmmHeadroom);
    }
    Ok(())
}

/// Check whether `usage` may allocate `bytes` more device memory (VRAM) within
/// `quotas` and the device's current grantable bytes. Bytes are rounded up to
/// [`DMEM_UNIT_BYTES`]; the device ledger is the second, outer gate.
///
/// Production API for the GPU6 DMA path. Host-only until the kernel has a
/// device allocator to call it (see the module docs).
#[cfg(test)]
pub const fn check_dmem_alloc_quota(
    quotas: ResourceQuotas,
    usage: ResourceUsage,
    bytes: u64,
    device_grantable: u64,
) -> Result<(), QuotaError> {
    if usage.handles >= quotas.max_handles {
        return Err(QuotaError::HandleQuotaExceeded);
    }
    let rounded = match round_dmem_bytes(bytes) {
        Some(rounded) => rounded,
        None => return Err(QuotaError::DmemQuotaExceeded),
    };
    if rounded > device_grantable {
        return Err(QuotaError::DeviceLedgerExceeded);
    }
    match usage.dmem_bytes.checked_add(rounded) {
        Some(next_bytes) if next_bytes <= quotas.max_dmem_bytes => Ok(()),
        _ => Err(QuotaError::DmemQuotaExceeded),
    }
}

/// Lowest virtual address accepted as a caller-supplied `SYS_SHM_MAP` hint.
///
/// Above 4 GiB (`0x1_0000_0000`), keeping user SHM hints strictly clear of
/// low ELF images, user stacks, guard pages, 32-bit MMIO windows (IOAPIC/LAPIC),
/// and typical identity-mapped low RAM.
pub const USER_SHM_MIN_HINT: u64 = 0x0000_0001_0000_0000;

/// Base virtual address for kernel-selected (`vaddr_hint == 0`) SHM mappings.
pub const USER_SHM_BASE: u64 = 0x0000_4000_0000_0000;

/// Exclusive upper virtual address bound for kernel-selected SHM mappings.
pub const USER_SHM_LIMIT: u64 = 0x0000_5000_0000_0000;

/// Mapping protection bit: readable.
pub const PROT_READ: u64 = 1 << 0;
/// Mapping protection bit: writable.
pub const PROT_WRITE: u64 = 1 << 1;
/// Convenience bitmask: read + write (`PROT_READ | PROT_WRITE`).
pub const PROT_RW: u64 = PROT_READ | PROT_WRITE;

/// Validated protection mode for `SYS_SHM_MAP`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShmProt {
    ReadOnly,
    ReadWrite,
}

/// Parse `prot` for `SYS_SHM_MAP`.
///
/// Per `ROBOTICS_BUS_SPEC.md` §3.2, `prot` must be `1` (read-only) or `3`
/// (`READ | WRITE`). Write-only (`2`), `0`, or extra bits are refused.
pub fn parse_prot(prot: u64) -> Option<ShmProt> {
    match prot {
        PROT_READ => Some(ShmProt::ReadOnly),
        PROT_RW => Some(ShmProt::ReadWrite),
        _ => None,
    }
}

/// Handle rights bitmask required to perform a mapping at `prot`.
///
/// Matches `ipc::Rights`: bit 0 = `READ`, bit 1 = `WRITE`.
pub fn required_rights_bits(prot: ShmProt) -> u16 {
    match prot {
        ShmProt::ReadOnly => 1 << 0,
        ShmProt::ReadWrite => (1 << 0) | (1 << 1),
    }
}

/// Check whether `held_rights_bits` authorizes `prot`.
///
/// Used by `map_shm_handle` after the handle table validates the handle's
/// identity and before using its object or pinning the address space.
pub fn rights_allow_prot(held_rights_bits: u16, prot: ShmProt) -> bool {
    let need = required_rights_bits(prot);
    (held_rights_bits & need) == need
}

/// Validate arguments to `SYS_SHM_CREATE(pages, flags)`.
pub fn validate_create(pages: u64, flags: u64) -> Result<u64, &'static str> {
    if (flags & !SHM_FLAGS_MASK) != 0 {
        return Err("shared: unsupported create flags");
    }
    if pages == 0 || pages > MAX_SHM_PAGES {
        return Err("shared: invalid page count");
    }
    if (flags & SHM_HUGE) != 0 && !pages.is_multiple_of(HUGE_PAGE_PAGES) {
        return Err("shared: huge pages require 512-page (2 MiB) multiple");
    }
    Ok(pages)
}

/// Validate a non-zero caller `vaddr_hint` for `pages`, returning the exclusive
/// end address `[vaddr, end)` when canonical, page-aligned, non-overflowing,
/// and within `[USER_SHM_MIN_HINT, user_top]`.
#[cfg(test)]
pub fn validate_hint_vaddr(vaddr: u64, pages: u64, user_top: u64) -> Option<u64> {
    validate_hint_vaddr_aligned(vaddr, pages, user_top, PAGE_SIZE)
}

/// Alignment-parameterized variant of the test-only `validate_hint_vaddr`
/// wrapper (used for `SHM_HUGE`).
pub fn validate_hint_vaddr_aligned(
    vaddr: u64,
    pages: u64,
    user_top: u64,
    align: u64,
) -> Option<u64> {
    if pages == 0 || pages > MAX_SHM_PAGES || align == 0 || !align.is_power_of_two() {
        return None;
    }
    if vaddr < USER_SHM_MIN_HINT || (vaddr & (align - 1)) != 0 {
        return None;
    }
    let len = pages.checked_mul(PAGE_SIZE)?;
    let end = vaddr.checked_add(len)?;
    let top_excl = user_top.checked_add(1)?;
    if end > top_excl {
        return None;
    }
    Some(end)
}

/// Pick the lowest page-aligned virtual address in `[base, limit)` for `pages`
/// that does not overlap any existing `(vaddr, pages)` pair.
#[cfg(test)]
pub fn choose_auto_vaddr(
    existing: &[(u64, u64)],
    pages: u64,
    base: u64,
    limit: u64,
) -> Option<u64> {
    choose_auto_vaddr_aligned(existing, pages, base, limit, PAGE_SIZE)
}

/// Alignment-parameterized variant of the test-only `choose_auto_vaddr`
/// wrapper (e.g. `HUGE_PAGE_SIZE` for `SHM_HUGE` regions).
pub fn choose_auto_vaddr_aligned(
    existing: &[(u64, u64)],
    pages: u64,
    base: u64,
    limit: u64,
    align: u64,
) -> Option<u64> {
    if pages == 0 || align < PAGE_SIZE || !align.is_power_of_two() || base >= limit {
        return None;
    }
    let align_mask = align - 1;
    let rem = base & align_mask;
    let mut cand = if rem == 0 {
        base
    } else {
        base.checked_add(align - rem)?
    };
    let len = pages.checked_mul(PAGE_SIZE)?;

    for _ in 0..=existing.len() {
        let cand_end = cand.checked_add(len)?;
        if cand_end > limit {
            return None;
        }
        let mut bumped = false;
        for &(ev, ep) in existing {
            if ep == 0 {
                continue;
            }
            let ev_len = ep.saturating_mul(PAGE_SIZE);
            let ev_end = ev.saturating_add(ev_len);
            if cand < ev_end && ev < cand_end {
                let rem = ev_end & align_mask;
                cand = if rem == 0 {
                    ev_end
                } else {
                    ev_end.checked_add(align - rem)?
                };
                bumped = true;
                break;
            }
        }
        if !bumped {
            return Some(cand);
        }
    }
    None
}
