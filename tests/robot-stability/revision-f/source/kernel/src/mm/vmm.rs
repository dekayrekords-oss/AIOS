//! Virtual memory manager (VMM): page-table creation and mapping.
//!
//! Manages the 4-level x86_64 page-table hierarchy: PML4 → PDPT → PD → PT.
//! Owns virtual-to-physical mappings only; physical frame ownership lives in
//! `pmm`; per-process `AddressSpace` lives in `address_space`.

use crate::mm::{PhysRange, MAX_PHYS_RANGES};
use core::arch::asm;
use log::info;

/// Size of a 4 KiB page.
pub const PAGE_SIZE: u64 = 4096;

/// Number of entries per page-table level.
const PTE_PER_PAGE: usize = 512;

/// Page-table entry flags.
pub mod flags {
    pub const PRESENT: u64 = 1 << 0;
    pub const WRITABLE: u64 = 1 << 1;
    pub const USER: u64 = 1 << 2;
    pub const WRITE_THROUGH: u64 = 1 << 3;
    pub const CACHE_DISABLE: u64 = 1 << 4;
    /// Bit 7: `PAT` on a PT entry, `PS` (page size) on PD/PDPT entries.
    pub const HUGE: u64 = 1 << 7;
    /// PAT bit on a 4 KiB leaf entry (same bit position as PS/HUGE on larger
    /// levels). Used with PWT/PCD to select write-combining MMIO mappings.
    pub const PAT: u64 = 1 << 7;
    pub const NXE: u64 = 1 << 63;

    /// Kernel read/write, supervisor-only, non-executable.
    pub const KERNEL_RW: u64 = PRESENT | WRITABLE | NXE;
    /// User read/write, supervisor blocked, non-executable.
    pub const USER_RW: u64 = PRESENT | WRITABLE | USER | NXE;
    /// User read/execute, supervisor blocked.
    pub const USER_RX: u64 = PRESENT | USER;
    /// User read-only, supervisor blocked, non-executable.
    pub const USER_RO: u64 = PRESENT | USER | NXE;
}

/// A page-table page (4 KiB = 512 entries × 8 bytes).
///
/// Private on purpose: nothing outside this module may name one, so every read
/// goes through [`read_entry`] and every write through [`entry_store`]. Three
/// walks elsewhere used to build their own references to live page tables and
/// read them as if nothing else could touch those pages; see those two helpers
/// for why that is the wrong claim.
#[repr(C, align(4096))]
struct PageTable {
    entries: [u64; PTE_PER_PAGE],
}

/// Virtual address decomposition for 4-level paging.
pub fn pml4_index(vaddr: u64) -> usize {
    ((vaddr >> 39) & 0x1FF) as usize
}
pub fn pdpt_index(vaddr: u64) -> usize {
    ((vaddr >> 30) & 0x1FF) as usize
}
pub fn pd_index(vaddr: u64) -> usize {
    ((vaddr >> 21) & 0x1FF) as usize
}
pub fn pt_index(vaddr: u64) -> usize {
    ((vaddr >> 12) & 0x1FF) as usize
}

/// Extract the physical address from a page-table entry.
#[inline]
pub fn entry_addr(entry: u64) -> u64 {
    entry & 0x000f_ffff_ffff_f000
}

/// Size of the region each entry at a given level covers.
pub const fn level_span(level: TableLevel) -> u64 {
    match level {
        // A PDPT slot covers 1 GiB, a PD slot 2 MiB and a PT slot one page.
        // (A PML4 slot covers 512 GiB, but a walk never terminates there.)
        TableLevel::Pdpt => 1024 * 1024 * 1024,
        TableLevel::Pd => 2 * 1024 * 1024,
        TableLevel::Pt => PAGE_SIZE,
    }
}

/// Level of the page-table entry that terminated a walk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TableLevel {
    Pdpt,
    Pd,
    Pt,
}

impl TableLevel {
    pub const fn name(self) -> &'static str {
        match self {
            TableLevel::Pdpt => "pdpt",
            TableLevel::Pd => "pd",
            TableLevel::Pt => "pt",
        }
    }
}

/// One mapped page, as observed by a read-only walk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mapping {
    /// First virtual address covered.
    pub virt: u64,
    /// Physical address of `virt`.
    pub phys: u64,
    /// Raw leaf entry (including the CPU's A/D bits).
    pub attrs: u64,
    /// Level at which the walk terminated (`Pd`/`Pdpt` ⇒ a huge page).
    pub level: TableLevel,
    /// Size of the mapped page (4 KiB, 2 MiB or 1 GiB).
    pub size: u64,
}

impl Mapping {
    /// Attributes with the CPU-maintained A/D bits removed.
    #[inline]
    pub fn stable_attrs(&self) -> u64 {
        crate::mm::audit::stable_attrs(self.attrs)
    }

    /// Decoded permission/cache view of this mapping.
    #[inline]
    pub fn attrs(&self) -> crate::mm::audit::Attrs {
        crate::mm::audit::Attrs::new(self.attrs)
    }
}

/// A coalesced run of consecutive pages sharing identical attributes.
///
/// Walking 2 GiB of identity-mapped RAM page by page would produce half a
/// million findings; merging neighbours keeps the audit report readable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Run {
    /// First virtual address of the run.
    pub virt: u64,
    /// Number of `size`-sized pages in the run.
    pub pages: u64,
    /// Physical address of `virt`.
    pub phys: u64,
    /// Leaf attributes (significant bits only, A/D stripped).
    pub attrs: u64,
    /// Page size of every page in the run.
    pub size: u64,
    /// Level at which the walk terminated.
    pub level: TableLevel,
}

impl Run {
    #[inline]
    pub fn total_bytes(&self) -> u64 {
        self.pages.saturating_mul(self.size)
    }
    #[inline]
    pub fn end(&self) -> u64 {
        self.virt.saturating_add(self.total_bytes())
    }
}

/// Read one entry of a page-table page, validating the frame it points at.
///
/// Page-table pages are themselves identity-mapped, so a physical address can
/// be dereferenced directly — but only inside RAM. An entry pointing outside
/// `mem_top` is treated as absent rather than dereferenced.
///
/// This is the kernel's one page-table read accessor, and callers outside this
/// file go through it instead of building a `&PageTable` of their own, for two
/// reasons. The bounds check above is easy to omit silently, and a shared
/// reference over these pages claims immutability for memory the CPU itself
/// writes — `mm::audit::SIGNIFICANT_ATTRS` exists only to mask the `ACCESSED`
/// and `DIRTY` bits the processor sets there. That is the same argument that
/// moved the writer path onto `entry_load` / `entry_store`; the reader path had
/// already conceded it here, but three walks elsewhere never used it.
pub fn read_entry(table_phys: u64, index: usize) -> u64 {
    let mem_top = crate::mm::mem_top();
    if table_phys == 0 || table_phys >= mem_top {
        return 0;
    }
    // SAFETY: `table_phys` is inside identity-mapped RAM and 4 KiB aligned, so
    // reading one of its 512 entries is in bounds. Read-only: the walk never
    // writes to page tables.
    unsafe {
        let base = table_phys as *const u64;
        core::ptr::read_volatile(base.add(index & 0x1FF))
    }
}

/// Walk the page tables for one address, without modifying anything.
///
/// Returns `None` when `virt` is not mapped (any level not present). Huge
/// pages are reported with their real size and terminating level.
pub fn walk(pml4_phys: u64, virt: u64) -> Option<Mapping> {
    let pml4e = read_entry(pml4_phys, pml4_index(virt));
    if pml4e & flags::PRESENT == 0 {
        return None;
    }

    let pdpt_phys = entry_addr(pml4e);
    let pdpte = read_entry(pdpt_phys, pdpt_index(virt));
    if pdpte & flags::PRESENT == 0 {
        return None;
    }
    if pdpte & flags::HUGE != 0 {
        // 1 GiB page: bits 30..51 of the virtual address are the offset.
        let offset = virt & (level_span(TableLevel::Pdpt) - 1);
        return Some(Mapping {
            virt,
            phys: entry_addr(pdpte) + offset,
            attrs: pdpte,
            level: TableLevel::Pdpt,
            size: level_span(TableLevel::Pdpt),
        });
    }

    let pd_phys = entry_addr(pdpte);
    let pde = read_entry(pd_phys, pd_index(virt));
    if pde & flags::PRESENT == 0 {
        return None;
    }
    if pde & flags::HUGE != 0 {
        let offset = virt & (level_span(TableLevel::Pd) - 1);
        return Some(Mapping {
            virt,
            phys: entry_addr(pde) + offset,
            attrs: pde,
            level: TableLevel::Pd,
            size: level_span(TableLevel::Pd),
        });
    }

    let pt_phys = entry_addr(pde);
    let pte = read_entry(pt_phys, pt_index(virt));
    if pte & flags::PRESENT == 0 {
        return None;
    }
    Some(Mapping {
        virt,
        phys: entry_addr(pte),
        attrs: pte,
        level: TableLevel::Pt,
        size: PAGE_SIZE,
    })
}

/// Walk `[start, end)` and report every mapped run to `out`, coalescing
/// neighbours that share attributes, page size and contiguous physical pages.
///
/// Holes (unmapped ranges, e.g. guard pages) produce no run and break the
/// current one. Nothing is written to the page tables.
pub fn walk_range<F: FnMut(&Run)>(pml4_phys: u64, start: u64, end: u64, out: &mut F) {
    let mut cursor = start & !(PAGE_SIZE - 1);
    let mut pending: Option<Run> = None;

    while cursor < end {
        let next = match walk(pml4_phys, cursor) {
            Some(m) => m,
            None => {
                // Unmapped: flush any open run and skip to the next page.
                if let Some(run) = pending.take() {
                    out(&run);
                }
                cursor = cursor.saturating_add(PAGE_SIZE);
                continue;
            }
        };

        let attrs = next.stable_attrs();
        let can_extend = match pending {
            Some(run) => {
                run.attrs == attrs
                    && run.size == next.size
                    && run.level == next.level
                    && run.phys.saturating_add(run.total_bytes()) == next.phys
                    && run.end() == next.virt
            }
            None => false,
        };

        if can_extend {
            let run = pending.as_mut().unwrap();
            run.pages = run.pages.saturating_add(1);
        } else {
            if let Some(run) = pending.take() {
                out(&run);
            }
            pending = Some(Run {
                virt: next.virt,
                pages: 1,
                phys: next.phys,
                attrs,
                size: next.size,
                level: next.level,
            });
        }

        cursor = next.virt.saturating_add(next.size);
        if next.size > PAGE_SIZE {
            // A huge page cannot be coalesced across a size change; flush it.
            if let Some(run) = pending.take() {
                out(&run);
            }
        }
    }

    if let Some(run) = pending.take() {
        out(&run);
    }
}

/// Read `IA32_EFER` and report whether NX is actually enforced.
///
/// If `EFER.NXE` is clear, bit 63 is reserved in present paging entries;
/// setting it can cause a reserved-bit page fault, not an executable fallback.
/// Boot enables and verifies NXE before constructing the kernel's NX mappings.
pub fn nx_enabled() -> bool {
    const IA32_EFER: u32 = 0xC000_0080;
    const EFER_NXE: u64 = 1 << 11;
    let (lo, hi): (u32, u32);
    // SAFETY: architectural MSR read into two 32-bit halves.
    unsafe {
        core::arch::asm!(
            "rdmsr",
            in("ecx") IA32_EFER,
            out("eax") lo,
            out("edx") hi,
            options(nomem, nostack)
        );
    }
    (((hi as u64) << 32) | (lo as u64)) & EFER_NXE != 0
}

/// Set the physical address in an entry, preserving flags.
#[inline]
pub fn entry_with_addr(entry: u64, addr: u64) -> u64 {
    (entry & !0x000f_ffff_ffff_f000) | (addr & 0x000f_ffff_ffff_f000)
}

/// Load CR3.
pub unsafe fn load_cr3(pml4_phys: u64) {
    asm!("mov cr3, {}", in(reg) pml4_phys, options(nostack));
}

/// Read CR3.
pub unsafe fn read_cr3() -> u64 {
    let val: u64;
    asm!("mov {}, cr3", out(reg) val, options(nostack));
    val
}

/// Flush entire TLB by reloading CR3.
pub unsafe fn flush_tlb() {
    let cr3: u64;
    asm!("mov {}, cr3", out(reg) cr3, options(nostack));
    asm!("mov cr3, {}", in(reg) cr3, options(nostack));
}

/// Invalidate a single TLB entry.
pub unsafe fn invlpg(vaddr: u64) {
    asm!("invlpg [{}]", in(reg) vaddr, options(nostack));
}

/// Read one entry on the writer path.
///
/// Volatile, and through a raw pointer rather than `&mut PageTable`, because a
/// page table is not private memory. The CPU writes `ACCESSED` / `DIRTY` into
/// leaf entries by itself — that is what `mm::audit::SIGNIFICANT_ATTRS` exists
/// to mask out — and the same slots stay reachable through `read_entry` on the
/// walk side and through the audit walks in `proc.rs`, which hold their own
/// references to the same table pages. A `&mut` asserts the opposite of all of
/// that: exclusive access for its entire lifetime, which LLVM is entitled to
/// believe. It may then cache an entry across a call, fold two reads of one
/// slot into a single load, or treat a store it can prove redundant as dead.
/// `read_entry` already reads through `read_volatile` on account of the first
/// reason; the writer side had plain loads and stores, including one genuine
/// read-modify-write that a second writer would lose silently (see
/// `get_or_create`).
#[inline]
unsafe fn entry_load(table: *mut u64, index: usize) -> u64 {
    core::ptr::read_volatile(table.add(index & 0x1FF))
}

/// Write one entry; see [`entry_load`] for why neither half may be plain.
#[inline]
unsafe fn entry_store(table: *mut u64, index: usize, value: u64) {
    core::ptr::write_volatile(table.add(index & 0x1FF), value)
}

/// Get or create a next-level page-table page from a parent entry.
///
/// The child comes back as a raw entry array, not a `&mut PageTable` — see
/// [`entry_load`]. The `else` arm is the one true read-modify-write in this
/// file: it reads a live intermediate entry, ORs `USER` in and writes it back.
/// Volatile makes both halves visible; it does not make the pair atomic, which
/// is what `vmm.pt` is for.
fn get_or_create(parent: *mut u64, index: usize, attrs: u64) -> Result<*mut u64, &'static str> {
    unsafe {
        let entry_val = entry_load(parent, index);
        if entry_val & flags::PRESENT == 0 {
            let frame = crate::mm::alloc_frame().ok_or("vmm: cannot allocate page table")?;
            core::ptr::write_bytes(frame.start as *mut PageTable, 0, 1);
            // Intermediate directory entries must keep WRITABLE=1 and NX=0 so
            // sibling leaf PTEs in the same PT/PD/PDPT (e.g. an RO data SHM
            // followed by an RW tail SHM at +0x2000) independently enforce RO,
            // RW, and RX at the leaf without being masked by the first page's
            // directory flags. Propagate USER only when mapping a user page.
            entry_store(
                parent,
                index,
                frame.start | flags::PRESENT | flags::WRITABLE | (attrs & flags::USER),
            );
        } else {
            // Entry already exists (e.g. created by map_kernel_shared with
            // supervisor-only flags, or earlier by an RO leaf). Propagate USER
            // and WRITABLE (and clear NX if an executable leaf arrives) so
            // x86_64's hierarchical AND does not block sibling leaves.
            let mut updated =
                entry_val | (attrs & (flags::USER | flags::WRITABLE)) | flags::PRESENT;
            if attrs & flags::NXE == 0 {
                updated &= !flags::NXE;
            }
            entry_store(parent, index, updated);
        }
        Ok(entry_addr(entry_load(parent, index)) as *mut u64)
    }
}

#[inline]
fn align_down(addr: u64, align: u64) -> u64 {
    addr & !(align - 1)
}
#[inline]
fn align_up(addr: u64, align: u64) -> u64 {
    align_down(addr + align - 1, align)
}

/// Map a single 2 MiB huge page at PD level (`vaddr` and `paddr` must both be
/// 2 MiB-aligned). Refuses if a present PT or PD leaf already occupies `pd[p2]`.
pub fn map_huge_page(
    pml4_phys: u64,
    vaddr: u64,
    paddr: u64,
    attrs: u64,
) -> Result<(), &'static str> {
    let huge_size = level_span(TableLevel::Pd);
    if !vaddr.is_multiple_of(huge_size) || !paddr.is_multiple_of(huge_size) {
        return Err("vmm: huge page address not 2 MiB aligned");
    }
    let pml4 = pml4_phys as *mut u64;
    let p4 = pml4_index(vaddr);
    let p3 = pdpt_index(vaddr);
    let p2 = pd_index(vaddr);

    let pdpt = get_or_create(pml4, p4, attrs)?;
    let pd = get_or_create(pdpt, p3, attrs)?;

    let existing = unsafe { entry_load(pd, p2) };
    if existing & flags::PRESENT != 0 {
        return Err("vmm: huge page slot already occupied");
    }
    let leaf = (paddr & 0x000f_ffff_ffe0_0000) | (attrs & !flags::HUGE) | flags::HUGE;
    unsafe { entry_store(pd, p2, leaf) };
    Ok(())
}

/// Remove a 2 MiB PD huge-page leaf at `vaddr`, leaving intermediate tables in
/// place. Fails if `vaddr` is misaligned or does not name a present 2 MiB PD leaf.
pub fn unmap_huge_page(pml4_phys: u64, vaddr: u64) -> Result<(), &'static str> {
    let huge_size = level_span(TableLevel::Pd);
    if !vaddr.is_multiple_of(huge_size) {
        return Err("vmm: huge page address not 2 MiB aligned");
    }
    let pml4 = pml4_phys as *mut u64;
    let pdpt = next_table_mut(pml4, pml4_index(vaddr))?;
    let pd = next_table_mut(pdpt, pdpt_index(vaddr))?;
    let p2 = pd_index(vaddr);
    let pde = unsafe { entry_load(pd, p2) };
    if pde & flags::PRESENT == 0 {
        return Err("vmm: huge page absent");
    }
    if pde & flags::HUGE == 0 {
        return Err("vmm: expected 2 MiB huge page leaf");
    }
    unsafe { entry_store(pd, p2, 0) };
    unsafe { invlpg(vaddr) };
    Ok(())
}

/// Map a single 4 KiB page: `vaddr` → `paddr` with the given flags.
pub fn map_page(pml4_phys: u64, vaddr: u64, paddr: u64, attrs: u64) -> Result<(), &'static str> {
    let pml4 = pml4_phys as *mut u64;
    let p4 = pml4_index(vaddr);
    let p3 = pdpt_index(vaddr);
    let p2 = pd_index(vaddr);
    let p1 = pt_index(vaddr);

    let pdpt = get_or_create(pml4, p4, attrs)?;
    let pd = get_or_create(pdpt, p3, attrs)?;
    let pt = get_or_create(pd, p2, attrs)?;

    // SAFETY: `pt` is a table page inside identity-mapped RAM, returned by
    // `get_or_create`. The value is rebuilt from `attrs` rather than merged
    // into whatever was there, so re-mapping a live leaf also drops its A/D
    // bits — deliberate, and inert while nothing consumes them. See
    // `entry_load` for why the store is volatile regardless.
    unsafe { entry_store(pt, p1, entry_with_addr(0, paddr) | attrs) };
    Ok(())
}

/// Build one identity extent in a fresh supervisor mirror. Only the
/// construction path below AddressSpace::new_user may call this.
///
/// # Safety
/// The root must be private, zeroed before construction and still
/// unpublished. Its only children must be tables created by this routine.
/// In particular there are no huge leaves, other writers, or active CPUs
/// walking the new root. No PT pointer is cached across extents or passes.
pub(super) unsafe fn map_unpublished_mirror(
    root: u64, start: u64, pages: u64, attrs: u64,
) -> Result<(), &'static str> {
    if root == 0 || root % PAGE_SIZE != 0 || start % PAGE_SIZE != 0 || pages == 0 ||
        attrs & !(flags::PRESENT | flags::WRITABLE | flags::NXE) != 0 ||
        attrs & flags::PRESENT == 0 {
        return Err("vmm: invalid supervisor mirror");
    }
    let end = pages.checked_mul(PAGE_SIZE).and_then(|n| start.checked_add(n))
        .ok_or("vmm: mirror address overflow")?;
    if end > 1u64 << 47 {
        return Err("vmm: noncanonical low mirror");
    }
    let mut try_ranges = true;
    let mut va = start;
    while va < end {
        // Each ancestor update in a run is idempotent for fixed attributes.
        // Traverse again before the first leaf of every new 2 MiB span.
        let pdpt = get_or_create(root as *mut u64, pml4_index(va), attrs)?;
        let pd = get_or_create(pdpt, pdpt_index(va), attrs)?;
        let first_pd = pd_index(va);
        if try_ranges && unsafe { entry_load(pd, first_pd) } == 0 {
            // The PMM starts a first-fit search for each request. Combine only
            // PTs that this extent must allocate in this one private PD. A
            // partial first or last PT still needs its own full page.
            let span = PAGE_SIZE * PTE_PER_PAGE as u64;
            let covered = (end - 1) / span - va / span + 1;
            let cap = (covered.min(16) as usize).min(PTE_PER_PAGE - first_pd);
            let mut count = 1usize;
            while count < cap && unsafe { entry_load(pd, first_pd + count) } == 0 {
                count += 1;
            }
            if count >= 2 {
                if let Some(run) = crate::mm::alloc_frame_range(count as u64) {
                    // Each page is fresh and individually reclaimable. Link
                    // every zeroed table before any subsequent fallible work.
                    // Parent attributes match get_or_create for USER clear.
                    for offset in 0..count {
                        let addr = run.start + offset as u64 * PAGE_SIZE;
                        unsafe {
                            core::ptr::write_bytes(addr as *mut PageTable, 0, 1);
                            entry_store(pd, first_pd + offset, addr | flags::PRESENT | flags::WRITABLE);
                        }
                    }
                } else {
                    // A fragmented pool may still satisfy individual requests.
                    // Avoid a second contiguous search for the same extent.
                    try_ranges = false;
                }
            }
        }
        let pt = get_or_create(pd, first_pd, attrs)?;
        let first = pt_index(va);
        let count = (PTE_PER_PAGE - first).min(((end - va) / PAGE_SIZE) as usize);
        for index in first..first + count {
            // SAFETY: same fresh PT and volatile 4 KiB leaf as map_page.
            // The current chunk cannot extend beyond the table.
            unsafe { entry_store(pt, index, entry_with_addr(0, va) | attrs) };
            va += PAGE_SIZE;
        }
    }
    Ok(())
}

/// Identity-map `[start, end)` with the given flags.
pub fn map_identity(pml4_phys: u64, start: u64, end: u64, attrs: u64) -> Result<(), &'static str> {
    let mut vaddr = align_down(start, PAGE_SIZE);
    let end_aligned = align_up(end, PAGE_SIZE);
    while vaddr < end_aligned {
        map_page(pml4_phys, vaddr, vaddr, attrs)?;
        vaddr += PAGE_SIZE;
    }
    Ok(())
}

/// Follow one present, non-huge entry to the next level, for writing.
///
/// Returns an error rather than allocating: a caller that is about to *remove*
/// or *retarget* a mapping must never create page-table pages on the way.
fn next_table_mut(table: *mut u64, index: usize) -> Result<*mut u64, &'static str> {
    let entry = unsafe { entry_load(table, index) };
    if entry & flags::PRESENT == 0 {
        return Err("vmm: intermediate table absent");
    }
    if entry & flags::HUGE != 0 {
        return Err("vmm: huge page in path");
    }
    let phys = entry_addr(entry);
    if phys >= crate::mm::mem_top() {
        return Err("vmm: intermediate table outside RAM");
    }
    // SAFETY: `phys` is inside identity-mapped RAM and 4 KiB aligned, so the
    // 512 entries above it are a table page.
    Ok(phys as *mut u64)
}

/// Remove the leaf mapping for one 4 KiB page, leaving the intermediate
/// tables in place.
///
/// This is what makes a guard page a *guard*: the slot below a stack has to be
/// absent, not merely supervisor-only, because syscalls run at CPL 0 on the
/// process page table (see `mm::usercopy`).
///
/// Returns an error when the page is covered by a huge page, which cannot be
/// punched out one page at a time.
pub fn unmap_page(pml4_phys: u64, vaddr: u64) -> Result<(), &'static str> {
    let pml4 = pml4_phys as *mut u64;
    let pdpt = next_table_mut(pml4, pml4_index(vaddr))?;
    let pd = next_table_mut(pdpt, pdpt_index(vaddr))?;
    let pt = next_table_mut(pd, pd_index(vaddr))?;
    // SAFETY: `pt` is a table page inside identity-mapped RAM. The store has to
    // stay ahead of the `invlpg` and must not be elided — a removed mapping the
    // optimiser decided to skip is a guard page that is not there.
    unsafe { entry_store(pt, pt_index(vaddr), 0) };
    // SAFETY: architectural TLB invalidation for one page.
    unsafe { invlpg(vaddr) };
    Ok(())
}

/// Result of a protection pass (see [`protect_ranges`]).
#[derive(Clone, Copy, Debug, Default)]
pub struct ProtectOutcome {
    /// Leaf entries rewritten.
    pub pages: u64,
    /// Pages in the requested ranges that had no mapping, and were skipped.
    /// A differentiator, not a failure: `protect_ranges` is asked for ranges
    /// that may legitimately be partly unmapped (a guard page, for one).
    pub skipped: u64,
    /// Ranges that could not be applied at all.
    pub failed: u64,
}

/// Re-map every page of `ranges` with `attrs`, preserving each page's physical
/// address.
///
/// This is the API the kernel section hardening uses to apply per-section
/// permissions to the kernel image. It is deliberately identity-preserving: it
/// never invents a physical address, so a range that is not yet mapped is
/// skipped rather than silently mapped somewhere.
///
/// The TLB is **not** flushed here — a pass covers many pages, so the caller
/// flushes once at the end.
pub fn protect_ranges(
    pml4_phys: u64,
    ranges: &[crate::mm::audit::Range],
    attrs: u64,
) -> Result<ProtectOutcome, &'static str> {
    let mut out = ProtectOutcome::default();
    for range in ranges {
        if range.is_empty() {
            continue;
        }
        let end = match range.end() {
            Some(e) => e,
            None => {
                out.failed += 1;
                continue;
            }
        };
        let mut vaddr = range.start;
        while vaddr < end {
            match walk(pml4_phys, vaddr) {
                // Only 4 KiB leaves are rewritten: a huge page cannot be
                // reprotected one page at a time.
                Some(mapping) if mapping.size == PAGE_SIZE => {
                    map_page(pml4_phys, vaddr, mapping.phys, attrs)?;
                    out.pages += 1;
                }
                _ => out.skipped += 1,
            }
            vaddr += PAGE_SIZE;
        }
    }
    Ok(out)
}

/// Clear `WRITABLE` on every 4 KiB leaf in `[start, start + pages * PAGE_SIZE)`.
///
/// Present huge pages and unmapped slots are skipped. `USER` / `PRESENT` / NX
/// and cache bits are kept; only the write bit is dropped. The TLB is **not**
/// flushed — the caller must shootdown `Op::RevokeWrite` before a remote CPU
/// is required to observe the demotion. A silent success after this call and
/// before that shootdown is exactly the stale-writable-TLB failure the
/// protocol exists to close.
pub fn revoke_write(
    pml4_phys: u64,
    start: u64,
    pages: u64,
) -> Result<ProtectOutcome, &'static str> {
    if pages == 0 || start % PAGE_SIZE != 0 {
        return Err("revoke_write: unaligned or empty range");
    }
    let mut out = ProtectOutcome::default();
    let mut vaddr = start;
    for _ in 0..pages {
        match walk(pml4_phys, vaddr) {
            Some(mapping) if mapping.size == PAGE_SIZE => {
                let attrs = mapping.stable_attrs() & !flags::WRITABLE;
                map_page(pml4_phys, vaddr, mapping.phys, attrs)?;
                out.pages += 1;
            }
            _ => out.skipped += 1,
        }
        vaddr += PAGE_SIZE;
    }
    Ok(out)
}

/// Apply each kernel section's own permissions to `pml4_phys`.
///
/// The caller is responsible for having established the kernel text/data split
/// first: setting NX or clearing `WRITABLE` on a page the exception handlers
/// still execute through triple-faults, and this function cannot tell whether
/// that split exists. See `mm::enforce` for the ordered driver.
pub fn protect_kernel_sections(
    pml4_phys: u64,
    sections: &crate::mm::sections::KernelSections,
) -> Result<ProtectOutcome, &'static str> {
    let mut total = ProtectOutcome::default();
    sections.for_each(|kind, range| {
        match protect_ranges(pml4_phys, core::slice::from_ref(&range), kind.attrs()) {
            Ok(out) => {
                total.pages = total.pages.saturating_add(out.pages);
                total.skipped = total.skipped.saturating_add(out.skipped);
                total.failed = total.failed.saturating_add(out.failed);
            }
            Err(_) => total.failed = total.failed.saturating_add(1),
        }
    });
    // One flush for the whole pass: the attributes of every rewritten leaf
    // changed, so stale TLB entries would keep the old permissions alive.
    unsafe { flush_tlb() };
    Ok(total)
}

/// Extent of the running kernel image, captured once from the firmware.
static IMAGE_BASE: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static IMAGE_SIZE: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// The kernel image extent `[base, base + size)` if the firmware reported it.
///
/// The audit needs this to tell kernel text/rodata/data apart from the rest of
/// the identity map: the whole of RAM is mapped with one uniform set of
/// attributes, so without the image extent there is nothing to classify.
pub fn kernel_image() -> Option<(u64, u64)> {
    let base = IMAGE_BASE.load(core::sync::atomic::Ordering::SeqCst);
    let size = IMAGE_SIZE.load(core::sync::atomic::Ordering::SeqCst);
    if base == 0 || size == 0 {
        None
    } else {
        Some((base, size))
    }
}

/// Ask the firmware where it loaded this image (read-only, boot services only).
///
/// `boot_main` calls this before `mm::init`, then drops the handle on return.
/// `false` means the extent is unknown and the caller must halt.
pub(crate) fn capture_kernel_image() -> bool {
    use uefi::boot;
    use uefi::proto::loaded_image::LoadedImage;

    let handle = boot::image_handle();
    let Ok(image) = boot::open_protocol_exclusive::<LoadedImage>(handle) else {
        return false;
    };
    let (base, size) = image.info();
    let base = base as u64;
    if base == 0 || size == 0 {
        return false;
    }
    IMAGE_BASE.store(base, core::sync::atomic::Ordering::SeqCst);
    IMAGE_SIZE.store(size, core::sync::atomic::Ordering::SeqCst);
    // The `LoadedImage` handle drops on return. No log: this still runs on
    // the firmware stack, which overlaps the image `.text`, and a formatted
    // print into a stack buffer has already corrupted the first process exit.
    true
}

/// CR0 write-protect bit: supervisor writes must obey read-only PTEs.
pub(crate) const CR0_WP: u64 = 1 << 16;

/// IA32_PAT MSR: program PA6 as WC so PAT|PCD|!PWT maps to write-combining.
///
/// Reset default has no WC entry. Keep all other entries at reset meanings:
/// PA0=WB,PA1=WT,PA2=UC-,PA3=UC,PA4=WB,PA5=WT,PA6=WC,PA7=UC.
pub(crate) unsafe fn enable_write_combining_pat() {
    const IA32_PAT: u32 = 0x277;
    let pat: u64 = 0x0001_0406_0007_0406;
    let lo = pat as u32;
    let hi = (pat >> 32) as u32;
    core::arch::asm!(
        "wrmsr",
        in("ecx") IA32_PAT,
        in("eax") lo,
        in("edx") hi,
        options(nomem, nostack)
    );
    // Intel SDM Vol. 3A 11.12.4: after changing a PAT entry, reload CR3 so
    // translations cached under the old memory type are discarded. Only PA6
    // moves (UC- -> WC); every RAM mapping selects PA0 = WB, so this cannot
    // make ordinary memory uncached. It does ensure the first WC BAR access
    // does not reuse a translation formed while PA6 was still UC-.
    let cr3: u64;
    core::arch::asm!("mov {}, cr3", out(reg) cr3, options(nomem, nostack, preserves_flags));
    core::arch::asm!("mov cr3, {}", in(reg) cr3, options(nomem, nostack, preserves_flags));
}

/// Enable CR0.WP on the calling CPU and return the observed value.
///
/// CR0 is per-logical-CPU, so every AP must do this itself; inheriting the
/// BSP's page tables does not inherit its control-register state.
///
/// # Safety
///
/// The caller must be running in kernel mode with a valid kernel mapping.
pub(crate) unsafe fn enable_write_protect() -> u64 {
    let cr0: u64;
    core::arch::asm!("mov {}, cr0", out(reg) cr0, options(nomem, nostack));
    let enabled = cr0 | CR0_WP;
    core::arch::asm!("mov cr0, {}", in(reg) enabled, options(nomem, nostack));
    let actual: u64;
    core::arch::asm!("mov {}, cr0", out(reg) actual, options(nomem, nostack));
    actual
}

/// Initialize kernel paging: identity-map all usable RAM and return the PML4
/// physical address.
pub fn init(mem_top: u64) -> Result<u64, &'static str> {
    crate::kprintln!("paging: allocating PML4");
    let frame = crate::mm::alloc_frame().ok_or("paging: cannot allocate PML4 frame")?;

    unsafe {
        core::ptr::write_bytes(frame.start as *mut PageTable, 0, 1);
    }

    // The image extent was recorded in `boot_main` and the LoadedImage handle
    // was dropped there, before the frame pool reserved that extent.

    // Map what the firmware described, not `0..mem_top`. Firmware hands memory
    // over as a list, and past about 2 GiB that list has a hole: q35 puts MMIO
    // at 2..4 GiB and the remainder above 4 GiB, so the highest usable address
    // on a 4 GiB machine is 6 GiB. A linear `0..mem_top` sweep maps 1.5 M pages
    // where 512 K exist, and the kernel pays that again in every process
    // mirror. No published extent means capture refused the map. Do not sweep
    // the hole.
    let mut ranges = [PhysRange { start: 0, end: 0 }; MAX_PHYS_RANGES];
    let mapped_ranges = crate::mm::phys_ranges(&mut ranges);
    if mapped_ranges == 0 {
        return Err("paging: no physical extents published");
    }
    let total: u64 = ranges[..mapped_ranges].iter().map(|r| r.pages()).sum();
    crate::kprintln!(
        "paging: mapping identity {mapped_ranges} extents, {total} pages (top 0x{:x})",
        mem_top
    );
    // The running kernel executes from the identity-mapped region, so it must
    // be mapped executable (no NX bit). NX on the code pages would cause an
    // instruction-fetch fault immediately after `load_cr3`, triple-faulting
    // (the exception handlers share the same mapping). Data regions can be
    // hardened separately once a proper kernel code/data split exists.
    for r in &ranges[..mapped_ranges] {
        map_identity(
            frame.start,
            r.start,
            r.end,
            flags::PRESENT | flags::WRITABLE,
        )?;
    }

    // Map linear framebuffer if acquired during boot
    if let Err(e) = crate::graphics::map_framebuffer(frame.start) {
        crate::graphics::disable_after_mapping_failure();
        crate::kprintln!("paging: failed to map framebuffer: {}; graphics disabled", e);
    }

    crate::mm::set_kernel_pml4(frame.start);
    crate::mm::set_mem_top(mem_top);

    // Program PAT before loading CR3 so WC MMIO mappings resolve correctly.
    unsafe {
        enable_write_combining_pat();
    }

    // Enable write-protect (CR0.WP): supervisor writes obey read-only page
    // permissions, so the kernel cannot accidentally modify read-only pages
    // (e.g. .text, user RO pages).  This is the foundation of W^X for the
    // kernel itself.
    let cr0 = unsafe { enable_write_protect() };
    if cr0 & CR0_WP == 0 {
        return Err("CR0.WP did not stick");
    }

    // Now that the image extent is recorded and the identity map is complete,
    // the sections can be decoded and the kernel's own permissions applied.
    // `mm::enforce` owns the ordering — split first, read-only after — and
    // refuses to run at all unless the decoded boundaries pass their witness
    // cross-check.
    //
    // This runs before `load_cr3`, on the firmware's page tables, so nothing
    // here changes what the CPU is currently executing through; the new
    // mappings take effect when CR3 is loaded.
    let enforcement = crate::mm::enforce::enforce(frame.start);
    crate::kprintln!("mm: enforce {}", enforcement.summary());
    if !enforcement.ok() { return Err("paging: section split/readonly enforcement failed"); }
    let sections = crate::mm::sections::kernel_sections().ok_or("entry stack: sections missing")?;
    let stack = crate::entry_stack::layout().ok_or("entry stack: extent overflow")?;
    let mut writable = [crate::mm::audit::Range::new(0, 0); 16];
    let writable_n = sections.writable_ranges(&mut writable);
    let mut forbidden = alloc::vec::Vec::new();
    forbidden.extend_from_slice(sections.text());
    forbidden.extend_from_slice(sections.rodata());
    let mut executable = [crate::mm::audit::Range::new(0, 0); 10];
    let mut exec_n = crate::mm::enforce::executable_data_ranges(&mut executable[..8]);
    // Compiler-derived extents, including the full 256-vector IRQ array.
    fn static_extent<T>(ptr: *const T) -> Option<crate::mm::audit::Range> {
        crate::mm::audit::Range::from_bytes(ptr as u64, core::mem::size_of::<T>() as u64)
    }
    for witness in [
        static_extent(core::ptr::addr_of!(crate::arch::x86_64::idt::STUBS)),
        static_extent(core::ptr::addr_of!(crate::arch::x86_64::smp::IRQ_STUBS)),
    ] {
        executable[exec_n] = witness.ok_or("entry stack: executable witness overflow")?;
        exec_n += 1;
    }
    crate::entry_stack::protect_tables(
        frame.start, stack, &writable[..writable_n], &forbidden,
        &executable[..exec_n], nx_enabled(),
    )?;

    info!(
        "paging: kernel address space initialized (PML4=0x{:x}, CR0.WP=1)",
        frame.start
    );
    Ok(frame.start)
}
