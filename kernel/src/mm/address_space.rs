//! Per-process address spaces with kernel/user separation.
//!
//! Each userspace process owns an `AddressSpace` — a PML4 that contains:
//! - Kernel pages (identity-mapped, supervisor-only) so the kernel is
//!   always accessible from any context.
//! - User code, data, and stack pages (user-accessible, W^X enforced).

use crate::mm;
use crate::mm::audit::{self, Attrs, Range, RegionClass, ViolationKind};
use crate::mm::sections;
use crate::mm::shootdown_rt::{self, PageTableLevel};
use crate::mm::stack::{UserStack, USER_STACK_PAGES};
use crate::mm::vmm::{self, flags, Run};
use crate::mm::PhysFrame;
use crate::mm::{PhysRange, MAX_PHYS_RANGES};

/// User page protection flags. Enforces W^X.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UserPageFlags(u64);

impl UserPageFlags {
    pub const READ: Self = Self(1 << 0);
    pub const WRITE: Self = Self(1 << 1);
    pub const EXECUTE: Self = Self(1 << 2);

    /// All permissions (code page).
    pub const RX: Self = Self(Self::READ.0 | Self::EXECUTE.0);
    /// Read + write (data/stack page).
    pub const RW: Self = Self(Self::READ.0 | Self::WRITE.0);
    /// Read-only data.
    pub const RO: Self = Self(Self::READ.0);

    /// Returns true if these flags contain `other`.
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// Translate to raw x86_64 page-table entry attributes.
    /// Enforces W^X: writable pages are non-executable, executable pages
    /// are read-only. The conversion lives in `mm::audit` so the host test
    /// suite exercises the same rule the ELF loader relies on.
    pub fn to_page_attrs(self) -> u64 {
        crate::mm::audit::perms_to_attrs(self.0 as u8)
    }
}

/// The flag templates in `vmm::flags` and the host-tested permission
/// conversion in `mm::audit` must agree. These are compile-time checks, so an
/// edit to one side that forgets the other fails the build instead of
/// silently weakening W^X.
const _: () = {
    assert!(flags::USER_RW == audit::perms_to_attrs(audit::perms::RW));
    assert!(flags::USER_RX == audit::perms_to_attrs(audit::perms::RX));
    assert!(flags::USER_RO == audit::perms_to_attrs(audit::perms::RO));
    assert!(UserPageFlags::RX.contains(UserPageFlags::EXECUTE));
    assert!(UserPageFlags::RW.contains(UserPageFlags::WRITE));
    assert!(!UserPageFlags::RO.contains(UserPageFlags::WRITE));
};

/// Errors from address-space operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VmError {
    NoMemory,
    InvalidRange,
    AlreadyMapped,
}

/// A process address space: a PML4 with kernel pages identity-mapped as
/// supervisor and user pages mapped with user permissions.
pub struct AddressSpace {
    /// Physical address of the root PML4 page.
    root: PhysFrame,
    /// Highest identity-mapped kernel address (mem_top).
    kernel_map_top: u64,
}

impl AddressSpace {
    /// Create a new user address space. Mirrors the kernel's described physical
    /// extents as supervisor-only pages so the kernel is always reachable, then
    /// caller maps user pages on top.
    pub fn new_user() -> Result<Self, VmError> {
        let mem_top = crate::mm::mem_top();
        let mut phys = [PhysRange { start: 0, end: 0 }; MAX_PHYS_RANGES];
        let phys_n = crate::mm::phys_ranges(&mut phys);
        let pml4_frame = mm::alloc_frame().ok_or(VmError::NoMemory)?;
        unsafe {
            core::ptr::write_bytes(pml4_frame.start as *mut u64, 0, 512);
        }

        let space = AddressSpace {
            root: pml4_frame,
            kernel_map_top: mem_top,
        };

        // Mirror the kernel's identity mapping as supervisor-only. The USER
        // bit stays clear throughout, so Ring 3 cannot read, write or execute
        // any of it.
        //
        // The mirror is where the kernel runs whenever a process is current:
        // `jump_user` loads this CR3 while still fetching kernel text, and
        // every syscall, exception and interrupt is taken through *this*
        // mapping rather than the kernel's own. So it needs the image's text
        // executable — but it does not need the other 500,000-odd pages of RAM
        // to be. Handing every process a mirror in which all of physical
        // memory is executable is how a kernel-mode write primitive acquires
        // somewhere to put code.
        //
        // Pass 1 maps everything writable and executable. It must be a
        // separate pass from the one that sets NX, because `map_page` stamps
        // its attributes onto the *intermediate* entries it creates, and on
        // x86-64 the NX bit of every entry in the walk ANDs together: one NX
        // intermediate makes every page beneath it non-executable whatever its
        // own leaf says. Doing this in one pass NX'd the PDPT and PD entries
        // and hung the first process with no exception and no reset — the
        // kernel stopped mid-`jump_user` and the serial log just ended.
        if phys_n == 0 {
            // The descriptor list could not be retained. Preserve the old
            // contiguous mirror rather than risk leaving the kernel unable to
            // reach firmware-owned data. That is slow on a large split map,
            // but still correct.
            if space
                .map_kernel_shared(
                    0,
                    0,
                    mem_top.div_ceil(vmm::PAGE_SIZE),
                    flags::PRESENT | flags::WRITABLE,
                )
                .is_err()
            {
                space.destroy();
                return Err(VmError::NoMemory);
            }
        } else {
            for r in &phys[..phys_n] {
                if space
                    .map_kernel_shared(
                        r.start,
                        r.start,
                        r.pages(),
                        flags::PRESENT | flags::WRITABLE,
                    )
                    .is_err()
                {
                    space.destroy();
                    return Err(VmError::NoMemory);
                }
            }
        }

        // Pass 2 sets NX on every mirrored extent except the image's text and
        // writable sections. The intermediate entries already exist, so
        // `get_or_create` takes its "already present" branch and touches the
        // leaves only.
        let mut whole = [Range::new(0, mem_top); MAX_PHYS_RANGES];
        let whole_n = if phys_n == 0 {
            whole[0] = Range::new(0, mem_top.div_ceil(vmm::PAGE_SIZE));
            1
        } else {
            for (dst, src) in whole.iter_mut().zip(&phys[..phys_n]) {
                *dst = Range::new(src.start, src.pages());
            }
            phys_n
        };
        if let Some(sections) = sections::kernel_sections() {
            // Kernel data and bss stay executable. This is not an oversight
            // and must not be tightened here: the exception and IRQ entry
            // stubs (`arch::x86_64::idt::STUBS`, `smp::IRQ_STUBS`) are
            // writable static storage inside them, and they are the CPU's
            // entry point for every interrupt taken while a process is
            // current — through this mapping, not the kernel's own. NX here is
            // a triple fault. See `mm::enforce`.
            let mut carve = [Range::new(0, 0); MAX_MIRROR_CARVE];
            let carve_n = crate::mm::enforce::executable_data_ranges(&mut carve);
            let mut scratch_a = [Range::new(0, 0); MAX_MIRROR_RANGES];
            let mut scratch_b = [Range::new(0, 0); MAX_MIRROR_RANGES];
            let mut n = audit::subtract_ranges(&whole[..whole_n], sections.text(), &mut scratch_a);
            n = audit::subtract_ranges(&scratch_a[..n], sections.rodata(), &mut scratch_b);
            let mut writable = [Range::new(0, 0); 16];
            let writable_n = sections.writable_ranges(&mut writable);
            n = audit::subtract_ranges(&scratch_b[..n], &writable[..writable_n], &mut scratch_a);
            n = audit::subtract_ranges(&scratch_a[..n], &carve[..carve_n], &mut scratch_b);

            // Every pass has to land. This mirror is what the kernel runs on
            // whenever a process is current - `jump_user`, every syscall and
            // every interrupt - so a half-mapped space is not a degraded
            // option, it is a fault waiting on an unrelated code path. The
            // `?` operator would be wrong here: `AddressSpace` has no `Drop`,
            // so leaving early without `destroy()` gives back neither the
            // space nor the tables it already took. Same shape as pass 1.
            for r in &scratch_b[..n] {
                if space
                    .map_kernel_shared(
                        r.start,
                        r.start,
                        r.pages,
                        flags::PRESENT | flags::WRITABLE | flags::NXE,
                    )
                    .is_err()
                {
                    crate::kprintln!(
                        "address_space: mirror (writable) refused at 0x{:x} ({} pages)",
                        r.start,
                        r.pages
                    );
                    space.destroy();
                    return Err(VmError::NoMemory);
                }
            }

            // Pass 3: the image's own sections get the permissions their
            // characteristics ask for.
            for r in sections.text() {
                if space
                    .map_kernel_shared(r.start, r.start, r.pages, flags::PRESENT)
                    .is_err()
                {
                    crate::kprintln!(
                        "address_space: mirror (text) refused at 0x{:x} ({} pages)",
                        r.start,
                        r.pages
                    );
                    space.destroy();
                    return Err(VmError::NoMemory);
                }
            }
            for r in sections.rodata() {
                if space
                    .map_kernel_shared(r.start, r.start, r.pages, flags::PRESENT | flags::NXE)
                    .is_err()
                {
                    crate::kprintln!(
                        "address_space: mirror (rodata) refused at 0x{:x} ({} pages)",
                        r.start,
                        r.pages
                    );
                    space.destroy();
                    return Err(VmError::NoMemory);
                }
            }
        }

        // Map linear framebuffer if acquired during boot
        if let Err(e) = crate::graphics::map_framebuffer(space.pml4_phys()) {
            crate::kprintln!("address_space: failed to map framebuffer: {}", e);
        }

        Ok(space)
    }

    /// Returns the PML4 physical address for loading into CR3.
    pub fn pml4_phys(&self) -> u64 {
        self.root.start
    }

    /// Map a single user page at `virt` → `phys`.
    pub fn map_user(
        &self,
        virt: u64,
        phys: PhysFrame,
        page_flags: UserPageFlags,
    ) -> Result<(), VmError> {
        let attrs = page_flags.to_page_attrs();
        vmm::map_page(self.root.start, virt, phys.start, attrs).map_err(|_| VmError::NoMemory)
    }

    /// Map a range of user pages. `virt` must be page-aligned.
    pub fn map_user_range(
        &self,
        virt: u64,
        phys: PhysFrame,
        pages: u64,
        page_flags: UserPageFlags,
    ) -> Result<(), VmError> {
        if virt % vmm::PAGE_SIZE != 0 || pages == 0 {
            return Err(VmError::InvalidRange);
        }
        let attrs = page_flags.to_page_attrs();
        for i in 0..pages {
            let v = virt + i * vmm::PAGE_SIZE;
            let p = phys.start + i * vmm::PAGE_SIZE;
            vmm::map_page(self.root.start, v, p, attrs).map_err(|_| VmError::NoMemory)?;
        }
        Ok(())
    }

    /// Clear `WRITABLE` on `[virt, virt+pages)`. Does not flush; the caller
    /// publishes `Op::RevokeWrite` afterwards, before treating the demotion
    /// as visible to any other CPU.
    pub fn revoke_write(&self, virt: u64, pages: u64) -> Result<vmm::ProtectOutcome, VmError> {
        if virt % vmm::PAGE_SIZE != 0 || pages == 0 {
            return Err(VmError::InvalidRange);
        }
        vmm::revoke_write(self.root.start, virt, pages).map_err(|_| VmError::NoMemory)
    }

    /// Map a range of kernel pages as supervisor (identity-mapped).
    pub fn map_kernel_shared(
        &self,
        virt: u64,
        phys: u64,
        pages: u64,
        attrs: u64,
    ) -> Result<(), VmError> {
        if virt % vmm::PAGE_SIZE != 0 || pages == 0 {
            return Err(VmError::InvalidRange);
        }
        for i in 0..pages {
            let v = virt + i * vmm::PAGE_SIZE;
            let p = phys + i * vmm::PAGE_SIZE;
            // Never permit callers to expose the kernel mirror to userspace.
            vmm::map_page(self.root.start, v, p, attrs & !flags::USER)
                .map_err(|_| VmError::NoMemory)?;
        }
        Ok(())
    }

    /// Load this address space into CR3.
    pub fn activate(&self) {
        unsafe {
            vmm::load_cr3(self.root.start);
        }
    }

    /// Returns the PML4 physical frame.
    pub fn pml4_frame(&self) -> PhysFrame {
        self.root
    }

    /// Walk the page-table hierarchy and free every page-table page that belongs
    /// to this address space. Kernel-mirrored pages are not double-freed because
    /// we allocated fresh page-table pages during `map_kernel_shared`.
    ///
    /// Returns `()` on purpose: all 29 in-tree `.destroy()` sites reap a space as
    /// cleanup on a path already failing or already committed, and none can act on
    /// a refusal - 15 outside the guest batteries (8 here, 3 `elf.rs`, one each in
    /// `proc.rs`, `mm/stack.rs`, `mm/hostile.rs`, `shell.rs`), 14 inside them (6
    /// `multicore_test.rs`, 8 `ipctest.rs`). So the refusal is recorded where it
    /// happens: tallied per level by [`free_table_hierarchy`] into [`shootdown_rt`].
    pub fn destroy(self) {
        let pml4_phys = self.root.start;
        // Exclude every raw SHM map/unmap, including standalone AddressSpace
        // fixtures that have no ProcTable pin, across preflight and table free.
        let _aspace_ops = crate::mm::shared_channel::acquire_aspace_write(pml4_phys);
        // Every teardown path, not only proc::reap, must resolve retained SHM
        // unmaps before the root can be recycled. This method cannot report a
        // refusal, so a retained mapping deliberately leaks the address-space
        // object rather than freeing a CR3 that still authorizes shared work.
        if let Err(e) = crate::mm::shared_channel::prepare_cr3_for_destroy_locked(pml4_phys) {
            crate::mm::shootdown_rt::note_destroy_refused();
            crate::kprintln!(
                "[MM] address space 0x{pml4_phys:x} destroy deferred: {e}; page tables retained"
            );
            core::mem::forget(self);
            return;
        }
        // Shared-memory records naming this root go first, while the tables
        // they point into still exist. Taking `shm` (rank 0) here is legal
        // because this function already takes `pmm` (rank 2): no caller can
        // hold a lock across a destroy, and the guard never nests.
        crate::mm::shared_channel::forget_cr3(pml4_phys);
        // The tally is dropped, not swallowed: `free_table_hierarchy` has already
        // counted and reported every refusal inside it, and the only thing a
        // caller could do with the number is what that function does.
        free_table_hierarchy(pml4_phys);
        core::mem::forget(self);
    }
}

/// Per-level tallies from one [`free_table_hierarchy`] walk.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct TableFreeStats {
    /// Table frames the allocator took back.
    pub(crate) freed: u32,
    /// Refused at the root, where a refusal means the PML4 itself is still
    /// someone's frame.
    pub(crate) refused_pml4: u32,
    /// Refused at the 1 GiB level.
    pub(crate) refused_pdpt: u32,
    /// Refused at the 2 MiB level.
    pub(crate) refused_pd: u32,
    /// Refused at the leaf-table level: the deepest frames the walk hands back,
    /// and the only ones it never dereferences.
    pub(crate) refused_pt: u32,
}

impl TableFreeStats {
    /// Frames refused across all four levels.
    pub(crate) fn refused(&self) -> u32 {
        self.refused_pml4 + self.refused_pdpt + self.refused_pd + self.refused_pt
    }

    fn add_refusal(&mut self, level: PageTableLevel) {
        match level {
            PageTableLevel::Pml4 => self.refused_pml4 += 1,
            PageTableLevel::Pdpt => self.refused_pdpt += 1,
            PageTableLevel::Pd => self.refused_pd += 1,
            PageTableLevel::Pt => self.refused_pt += 1,
        }
    }
}

/// Free the four levels of table pages rooted at `pml4_phys`, tallying every
/// frame the allocator refuses and reporting the first refusal at each level.
///
/// Split out of [`AddressSpace::destroy`] because `destroy` has to keep returning
/// `()` (see there) and because a seam that takes a bare root address can be
/// exercised without registering a process, which is how
/// `multicore.destroy_frame_refusal` gets to induce a refusal on purpose and read
/// the answer back.
///
/// The scan is the one `destroy` has always run, unchanged: three levels of 512
/// entries, `PRESENT` tested, a zero address skipped, and the root itself freed
/// last. What changed is that `free_frame` answers. On a healthy space every
/// frame handed back here was allocated for this space, so a refusal is not a
/// nuisance return value - it is evidence either of a second owner or of an entry
/// naming a frame outside the pool.
pub(crate) fn free_table_hierarchy(pml4_phys: u64) -> TableFreeStats {
    let mut stats = TableFreeStats::default();
    // One example line per level, however many frames that level loses: the count
    // is the measurement and the console is not. `MAX_FINDINGS` in this file
    // applies the same "the rest are counted only" rule for the same reason.
    let mut shown = [false; 4];
    for i in 0..512usize {
        let entry = vmm::read_entry(pml4_phys, i);
        if entry & flags::PRESENT == 0 {
            continue;
        }
        let pdpt_phys = vmm::entry_addr(entry);
        if pdpt_phys == 0 {
            continue;
        }
        for j in 0..512usize {
            let pd_entry = vmm::read_entry(pdpt_phys, j);
            if pd_entry & flags::PRESENT == 0 {
                continue;
            }
            if pd_entry & flags::HUGE != 0 {
                // 1 GiB PDPT leaf: no PD/PT table frame underneath.
                continue;
            }
            let pd_phys = vmm::entry_addr(pd_entry);
            if pd_phys == 0 {
                continue;
            }
            for k in 0..512usize {
                let pt_entry = vmm::read_entry(pd_phys, k);
                if pt_entry & flags::PRESENT == 0 || pt_entry & flags::HUGE != 0 {
                    // 2 MiB PD leaf (`HUGE` set) names data frames, not a PT table frame.
                    continue;
                }
                let pt_phys = vmm::entry_addr(pt_entry);
                give_frame_back(
                    pml4_phys,
                    &mut stats,
                    &mut shown,
                    PageTableLevel::Pt,
                    pt_phys,
                );
            }
            give_frame_back(
                pml4_phys,
                &mut stats,
                &mut shown,
                PageTableLevel::Pd,
                pd_phys,
            );
        }
        give_frame_back(
            pml4_phys,
            &mut stats,
            &mut shown,
            PageTableLevel::Pdpt,
            pdpt_phys,
        );
    }
    give_frame_back(
        pml4_phys,
        &mut stats,
        &mut shown,
        PageTableLevel::Pml4,
        pml4_phys,
    );
    if stats.refused() > 0 {
        crate::kprintln!(
            "mm: page-table teardown root={:#x} returned {} frames, refused {} (pml4={} pdpt={} pd={} pt={})",
            pml4_phys,
            stats.freed,
            stats.refused(),
            stats.refused_pml4,
            stats.refused_pdpt,
            stats.refused_pd,
            stats.refused_pt
        );
    }
    stats
}

/// Hand one table frame back to the allocator, tallying and once-per-level
/// reporting a refusal.
fn give_frame_back(
    root: u64,
    stats: &mut TableFreeStats,
    shown: &mut [bool; 4],
    level: PageTableLevel,
    phys: u64,
) {
    match mm::free_frame(phys) {
        Ok(()) => stats.freed += 1,
        Err(e) => {
            stats.add_refusal(level);
            shootdown_rt::note_table_frame_refused(level);
            if !shown[level.index()] {
                shown[level.index()] = true;
                crate::kprintln!(
                    "mm: teardown of root={:#x} could not return the {} frame {:#x}: {:?}",
                    root,
                    level.name(),
                    phys,
                    e
                );
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Page-table audit (read-only).
//
// Stage B1 is deliberately *audit only*: it walks page tables, classifies every
// mapping, and reports policy violations. It changes no mapping — enforcing the
// policy (Stage B2) comes after this report has been reviewed.
// ---------------------------------------------------------------------------

/// Upper bound of the audit scan. The kernel identity-maps RAM and a handful of
/// device windows (LAPIC 0xFEE0_0000, I/O APIC 0xFEC0_0000); all of them live
/// in the low 4 GiB, so scanning that window covers the whole live address
/// space without walking the non-canonical hole.
pub const SCAN_TOP: u64 = 0x1_0000_0000;

/// Architectural device windows, used to label MMIO even when it sits below
/// `mem_top` on a machine with a large physical map.
const KNOWN_MMIO: [Range; 2] = [
    Range::new(0xFEC0_0000, 16), // I/O APIC
    Range::new(0xFEE0_0000, 16), // local APIC
];

/// Scratch capacity for the mirror's range arithmetic in `new_user`: one range
/// per subtraction boundary, plus slack.
// Each firmware extent can be split by text, rodata, writable data and the
// executable-entry carve-outs. Keep enough fixed scratch space for every
// descriptor plus those boundaries; this remains a small stack allocation.
const MAX_MIRROR_RANGES: usize = MAX_PHYS_RANGES * 4 + 4;
/// Scratch capacity for the mirror's executable-data carve-outs.
const MAX_MIRROR_CARVE: usize = 8;

/// Maximum number of findings recorded per report (the rest are counted only).
const MAX_FINDINGS: usize = 64;
/// Maximum number of per-run summary rows recorded per report.
const MAX_RUNS: usize = 48;

/// One policy violation found by the audit.
#[derive(Clone, Copy, Debug)]
pub struct Finding {
    pub kind: ViolationKind,
    pub class: RegionClass,
    /// Virtual range (in 4 KiB units) the finding covers.
    pub range: Range,
    pub phys: u64,
    pub attrs: u64,
    /// Page size of the underlying mapping (4 KiB / 2 MiB / 1 GiB).
    pub size: u64,
}

impl Finding {
    fn perms(&self) -> &'static str {
        Attrs::new(self.attrs).perms()
    }
}

/// One coalesced run, kept for the report's census.
#[derive(Clone, Copy, Debug)]
pub struct RunRow {
    pub class: RegionClass,
    pub range: Range,
    pub phys: u64,
    pub attrs: u64,
    pub size: u64,
    pub level: crate::mm::vmm::TableLevel,
}

/// Result of auditing one address space.
pub struct AuditReport {
    pub pml4: u64,
    pub mem_top: u64,
    pub scan_top: u64,
    /// `EFER.NXE`: without it every "non-executable" page is a fiction.
    pub nx_enabled: bool,
    pub runs: u32,
    pub mapped_pages: u64,
    pub class_pages: [u64; RegionClass::COUNT],
    pub rows: alloc::vec::Vec<RunRow>,
    pub rows_suppressed: u32,
    pub findings: alloc::vec::Vec<Finding>,
    pub findings_suppressed: u32,
    /// Stacks whose guard slot was inspected.
    pub guards_checked: u32,
    /// Of those, the ones whose guard slot was genuinely absent. A guard that
    /// is merely supervisor-mapped is counted in `guards_checked` but not
    /// here, so the two numbers together say how much of the census is real.
    pub guards_unmapped: u32,
}

impl AuditReport {
    fn new(pml4: u64, mem_top: u64, scan_top: u64) -> Self {
        AuditReport {
            pml4,
            mem_top,
            scan_top,
            nx_enabled: vmm::nx_enabled(),
            runs: 0,
            mapped_pages: 0,
            class_pages: [0; RegionClass::COUNT],
            rows: alloc::vec::Vec::new(),
            rows_suppressed: 0,
            findings: alloc::vec::Vec::new(),
            findings_suppressed: 0,
            guards_checked: 0,
            guards_unmapped: 0,
        }
    }

    /// Pages attributed to `class`.
    pub fn pages_of(&self, class: RegionClass) -> u64 {
        self.class_pages[class as usize]
    }

    /// Number of findings of a given kind.
    pub fn count_of(&self, kind: ViolationKind) -> usize {
        self.findings.iter().filter(|f| f.kind == kind).count()
    }

    /// True when no violation of any kind was recorded.
    pub fn is_clean(&self) -> bool {
        self.findings.is_empty()
    }

    fn record(&mut self, f: Finding) {
        if self.findings.len() < MAX_FINDINGS {
            self.findings.push(f);
        } else {
            self.findings_suppressed += 1;
        }
    }
}

/// Walk `pml4` read-only and audit every mapping against `layout`.
///
/// Nothing is modified: the page tables are only read, and the report is built
/// in kernel memory. `layout` supplies the boot-time regions (kernel image,
/// stacks, device windows, user regions) that turn "a mapping" into "kernel
/// text" or "a user stack".
pub fn audit(pml4: u64, layout: &audit::Layout) -> AuditReport {
    // The image can sit above the low-4GiB window: with 4 GiB of guest RAM
    // the PCI hole pushes the firmware-loaded image past 4 GiB (observed at
    // 0x140000000 on the smp8 profile), so the scan must extend to cover it.
    // Capped at the legacy 4 GiB, the walker never sees an image page and
    // text/rodata/data classification silently reports zero exactly on the
    // machines with the most memory — while the boot-time section decode
    // still says ok, because it reads the image directly, not the page
    // tables.
    let image_top = layout
        .kernel_image
        .iter()
        .filter_map(|r| r.end())
        .max()
        .unwrap_or(0);
    let scan_top = SCAN_TOP.max(image_top);

    let mut report = AuditReport::new(pml4, layout.mem_top, scan_top);

    vmm::walk_range(pml4, 0, scan_top, &mut |run: &Run| {
        let attrs = Attrs::new(run.attrs);
        let end = run.virt.saturating_add(run.total_bytes());
        // A walk "run" is a maximal span of identical *page attributes*, but
        // the class of a page also depends on where it sits (kernel image,
        // stack, user region…). Split each run at class boundaries, otherwise
        // one attribute-uniform run would swallow the whole image and report a
        // single class for it.
        let step = run.size.max(crate::mm::PAGE_SIZE);
        let pages_per_step = step / crate::mm::PAGE_SIZE;
        let mut cursor = run.virt;
        let mut phys = run.phys;

        while cursor < end {
            let class = audit::classify(cursor, phys, attrs, layout);
            let mut seg_pages = 0u64;
            let mut p = cursor;
            let mut ph = phys;
            while p < end && audit::classify(p, ph, attrs, layout) == class {
                seg_pages = seg_pages.saturating_add(pages_per_step);
                p = p.saturating_add(step);
                ph = ph.saturating_add(step);
            }
            let range = Range::new(cursor, seg_pages);

            report.runs += 1;
            report.mapped_pages = report.mapped_pages.saturating_add(seg_pages);
            report.class_pages[class as usize] =
                report.class_pages[class as usize].saturating_add(seg_pages);

            if report.rows.len() < MAX_RUNS {
                report.rows.push(RunRow {
                    class,
                    range,
                    phys,
                    attrs: run.attrs,
                    size: run.size,
                    level: run.level,
                });
            } else {
                report.rows_suppressed += 1;
            }

            for kind in audit::check(cursor, attrs, class).iter() {
                report.record(Finding {
                    kind,
                    class,
                    range,
                    phys,
                    attrs: run.attrs,
                    size: run.size,
                });
            }

            cursor = p;
            phys = ph;
        }
    });

    // Guard pages. Checked separately because they are a statement about an
    // *absent* mapping: a stack is only guarded if the page directly below it
    // is not mapped at all. A supervisor-only page in that slot stops Ring 3
    // but not the kernel (syscalls run at CPL 0 on this very page table), so
    // the two cases are reported separately instead of being conflated.
    // Absent means a real guard. Counting it separately is what lets a caller
    // tell "we looked at N stacks" from "N stacks are actually guarded":
    // before this, a supervisor-mapped slot was reported as a finding and an
    // unmapped one as silence, so the audit could not show progress.
    let mut check_guard = |stack: Range, class: RegionClass| {
        report.guards_checked += 1;
        let guard = audit::guard_slot(stack);
        match vmm::walk(pml4, guard.start) {
            None => report.guards_unmapped += 1,
            Some(mapping) => {
                let kind = if mapping.attrs().user() {
                    ViolationKind::MissingGuardPage
                } else {
                    ViolationKind::WeakGuardPage
                };
                report.record(Finding {
                    kind,
                    class,
                    range: guard,
                    phys: mapping.phys,
                    attrs: mapping.attrs,
                    size: mapping.size,
                });
            }
        }
    };
    for stack in layout.stacks {
        check_guard(*stack, RegionClass::KernelStack);
    }
    for stack in layout.user_stack {
        check_guard(*stack, RegionClass::UserStack);
    }

    report
}

/// Audit the live kernel address space (the PML4 currently installed in CR3).
///
/// Classification comes from the PE section table (text/rodata/data), the
/// registered kernel stacks, and the architectural device windows.
pub fn audit_kernel() -> AuditReport {
    let sections = sections::kernel_sections();
    let mut stacks = [Range::new(0, 0); 16];
    let stack_n = crate::mm::stack::registered(&mut stacks);

    // Report the image extent and how much of it the section table let us
    // attribute — plus the outcome of the witness cross-check, which is the
    // only evidence that the decode is right. Printed here (not during
    // `vmm::init`) because that code runs on the firmware stack, which
    // overlaps the image.
    match &sections {
        Some(s) => {
            let check = sections::verify(s);
            crate::kprintln!(
                "ptaudit: kernel image 0x{:x} +0x{:x} sections listed={} discarded={} rejected={} text={} rodata={} data={} bss={}{} pages={} verify=0x{:x} ok={}",
                vmm::kernel_image().map(|(b, _)| b).unwrap_or(0),
                vmm::kernel_image().map(|(_, sz)| sz).unwrap_or(0),
                s.listed,
                s.discarded,
                s.rejected,
                s.text().len(),
                s.rodata().len(),
                s.data().len(),
                s.bss().len(),
                if s.bss_inferred { " (inferred)" } else { "" },
                s.pages(),
                check.bits(),
                if check.ok() { 1 } else { 0 },
            );
        }
        None => crate::kprintln!("ptaudit: kernel image unavailable (whole-RAM classification)"),
    }

    // Prove the protection API works before the live mapping is asked to trust
    // it: run it against a throwaway address space and check every page it
    // rewrote. Fixture only — see `verify_section_protection`.
    match verify_section_protection() {
        Ok(check) => crate::kprintln!(
            "ptaudit: protect fixture=1 sections={} pages={} skipped={} failed={} mismatched={} ok={}",
            check.sections,
            check.pages,
            check.skipped,
            check.failed,
            check.mismatched,
            if check.ok() { 1 } else { 0 },
        ),
        Err(e) => crate::kprintln!("ptaudit: protect fixture=1 unavailable ({e:?})"),
    }

    let report = match sections {
        Some(ref s) => {
            // Bss and initialised data carry the same permissions, so the
            // classifier sees them as one writable region.
            let mut writable = [Range::new(0, 0); 16];
            let writable_n = s.writable_ranges(&mut writable);
            let image = [s.image()];
            let layout = audit::Layout {
                mem_top: crate::mm::mem_top(),
                kernel_image: &image,
                kernel_text: s.text(),
                kernel_rodata: s.rodata(),
                kernel_data: &writable[..writable_n],
                kernel_heap: &[],
                mmio: &KNOWN_MMIO,
                stacks: &stacks[..stack_n],
                user_text: &[],
                user_rodata: &[],
                user_data: &[],
                user_stack: &[],
                user_heap: &[],
            };
            audit(crate::mm::kernel_pml4(), &layout)
        }
        // No image extent: fall back to whole-RAM classification so the audit
        // still reports the W^X and guard findings.
        None => {
            let layout = audit::Layout {
                mem_top: crate::mm::mem_top(),
                mmio: &KNOWN_MMIO,
                stacks: &stacks[..stack_n],
                ..audit::Layout::empty(crate::mm::mem_top())
            };
            audit(crate::mm::kernel_pml4(), &layout)
        }
    };

    report
}

/// Print an audit report in a stable, greppable form.
///
/// Format (one fact per line, no wrapping):
/// ```text
/// ptaudit: <label> cr3=0x.. mem_top=0x.. nx=1 scan=0x.. runs=N pages=M
/// ptaudit: <label> class <name> 0xSTART..0xEND pages=N perms=<RWX[U]> cache=<WB|..> size=4K
/// ptaudit: <label> VIOLATION <CODE> class=<name> 0xSTART..0xEND pages=N perms=.. cache=.. (<description>)
/// ptaudit: <label> summary violations=N kinds=WX:3,W_TEXT:1 guards_checked=N clean=no
/// ```
pub fn print_report(report: &AuditReport, label: &str) {
    crate::kprintln!(
        "ptaudit: {label} cr3=0x{:x} mem_top=0x{:x} nx={} scan=0x{:x} runs={} pages={}",
        report.pml4,
        report.mem_top,
        if report.nx_enabled { 1 } else { 0 },
        report.scan_top,
        report.runs,
        report.mapped_pages,
    );

    for row in &report.rows {
        let attrs = Attrs::new(row.attrs);
        crate::kprintln!(
            "ptaudit: {label} class {} 0x{:x}..0x{:x} pages={} phys=0x{:x} perms={} cache={} size={} level={}",
            row.class.name(),
            row.range.start,
            row.range.end_saturating(),
            row.range.pages,
            row.phys,
            attrs.perms(),
            attrs.cache_policy().name(),
            size_name(row.size),
            row.level.name(),
        );
    }

    for f in &report.findings {
        let attrs = Attrs::new(f.attrs);
        crate::kprintln!(
            "ptaudit: {label} VIOLATION {} class={} 0x{:x}..0x{:x} pages={} phys=0x{:x} perms={} cache={} size={} ({})",
            f.kind.code(),
            f.class.name(),
            f.range.start,
            f.range.end_saturating(),
            f.range.pages,
            f.phys,
            f.perms(),
            attrs.cache_policy().name(),
            size_name(f.size),
            f.kind.description(),
        );
    }

    // Per-class page census: how much of the scanned space each class covers.
    let mut census_classes = alloc::string::String::new();
    for class in RegionClass::ALL {
        let pages = report.pages_of(class);
        if pages == 0 {
            continue;
        }
        if !census_classes.is_empty() {
            census_classes.push(',');
        }
        census_classes.push_str(class.name());
        census_classes.push(':');
        census_classes.push_str(&alloc::format!("{pages}"));
    }
    if census_classes.is_empty() {
        census_classes.push('-');
    }
    crate::kprintln!("ptaudit: {label} census {census_classes}");

    // Kind census: "WX:3,W_TEXT:1" (or "-" when clean).
    let mut census = alloc::string::String::new();
    for kind in ViolationKind::ALL {
        let n = report.count_of(kind);
        if n == 0 {
            continue;
        }
        if !census.is_empty() {
            census.push(',');
        }
        census.push_str(kind.code());
        census.push(':');
        census.push_str(&alloc::format!("{n}"));
    }
    if census.is_empty() {
        census.push('-');
    }

    crate::kprintln!(
        "ptaudit: {label} summary violations={} kinds={census} guards_checked={} guards_unmapped={} runs_suppressed={} findings_suppressed={} clean={}",
        report.findings.len(),
        report.guards_checked,
        report.guards_unmapped,
        report.rows_suppressed,
        report.findings_suppressed,
        if report.is_clean() { "yes" } else { "no" },
    );
}

/// Outcome of [`verify_section_protection`].
#[derive(Clone, Copy, Debug, Default)]
pub struct ProtectCheck {
    /// Pages the protection pass rewrote.
    pub pages: u64,
    /// Pages it skipped (huge, or not mapped in the throwaway space).
    pub skipped: u64,
    /// Ranges it failed to apply.
    pub failed: u64,
    /// Pages whose attributes did not match their section's rule afterwards.
    pub mismatched: u64,
    /// Sections exercised (text/rodata/data/bss ranges with at least a page).
    pub sections: u32,
}

impl ProtectCheck {
    /// True when the pass rewrote every section's pages and every one of them
    /// ended up with exactly the attributes its kind requires.
    pub fn ok(self) -> bool {
        self.failed == 0 && self.mismatched == 0 && self.pages > 0 && self.sections > 0
    }
}

/// Exercise `vmm::protect_kernel_sections` against a throwaway address space.
///
/// FIXTURE — this proves the protection API walks and rewrites the right
/// pages; it does **not** prove the live kernel mapping is protected, and the
/// shell must not claim otherwise on the strength of it.
///
/// It exists because the live hardening pass has to be right the first time:
/// it rewrites the leaf permissions of the very pages the exception handlers
/// run through, so a bug discovered *after* it is wired in is a triple fault
/// rather than a test failure. Running the real pass over the real section
/// ranges in a scratch address space, then walking every page it touched to
/// confirm the attributes are exactly what `SectionKind::attrs` promises
/// (text R-X, rodata R--, data/bss RW- with NX), moves that risk off the
/// critical path.
///
/// Nothing of the running kernel is remapped: the throwaway space and its
/// frames are released before returning.
pub fn verify_section_protection() -> Result<ProtectCheck, VmError> {
    let sections = match sections::kernel_sections() {
        Some(s) => s,
        None => return Err(VmError::InvalidRange),
    };
    let space = AddressSpace::new_user()?;
    let mut check = ProtectCheck::default();

    let outcome = vmm::protect_kernel_sections(space.pml4_phys(), &sections)
        .map_err(|_| VmError::NoMemory)?;
    check.pages = outcome.pages;
    check.skipped = outcome.skipped;
    check.failed = outcome.failed;

    sections.for_each(|kind, range| {
        if range.is_empty() || !kind.is_mappable() {
            return;
        }
        check.sections += 1;
        let mut vaddr = range.start;
        if let Some(end) = range.end() {
            while vaddr < end {
                match vmm::walk(space.pml4_phys(), vaddr) {
                    Some(mapping) => {
                        if !kind.attrs_satisfied(mapping.stable_attrs()) {
                            check.mismatched += 1;
                        }
                    }
                    None => check.mismatched += 1,
                }
                vaddr += crate::mm::PAGE_SIZE;
            }
        }
    });

    space.destroy();
    Ok(check)
}

fn size_name(size: u64) -> &'static str {
    match size {
        4096 => "4K",
        0x20_0000 => "2M",
        0x4000_0000 => "1G",
        _ => "?",
    }
}

/// Build a faithful copy of a loaded user address space and audit it.
///
/// Processes are torn down before the shell regains control, so there is no
/// live process address space left to inspect at audit time. This reconstructs
/// the exact mapping pattern `elf::load` produces today — text RX, data RW,
/// and a `mm::stack::UserStack` (whose page below the stack is unmapped) — in
/// a throwaway address space, so the user-side half of the report describes
/// the real loader output rather than a synthetic ideal. The space and its
/// frames are released before returning.
pub fn audit_user_fixture() -> Result<AuditReport, VmError> {
    const TEXT_BASE: u64 = crate::mm::USER_LINK_BASE;
    const TEXT_PAGES: u64 = 2;
    const DATA_BASE: u64 = 0x40_2000;
    const DATA_PAGES: u64 = 2;

    let space = AddressSpace::new_user()?;

    // Everything that can fail is done in one closure so that a partial build
    // releases the same resources a complete one does: `space.destroy()` runs
    // on every path, and the frames are freed with the page counts they were
    // allocated with.
    let build = |space: &AddressSpace| -> Result<(PhysFrame, PhysFrame, UserStack), VmError> {
        let text = mm::alloc_frame_range(TEXT_PAGES).ok_or(VmError::NoMemory)?;
        let data = mm::alloc_frame_range(DATA_PAGES).ok_or(VmError::NoMemory)?;
        space.map_user_range(TEXT_BASE, text, TEXT_PAGES, UserPageFlags::RX)?;
        space.map_user_range(DATA_BASE, data, DATA_PAGES, UserPageFlags::RW)?;
        // The stack is a `UserStack` of the same size `elf::load` reserves, so
        // the page below it is allocated from the frame allocator but left
        // unmapped.
        let stack = UserStack::new(USER_STACK_PAGES).map_err(|_| VmError::NoMemory)?;
        stack.map_into(space)?;
        Ok((text, data, stack))
    };

    let (text, data, stack) = match build(&space) {
        Ok(built) => built,
        Err(e) => {
            space.destroy();
            return Err(e);
        }
    };

    let text_range = Range::new(TEXT_BASE, TEXT_PAGES);
    let data_range = Range::new(DATA_BASE, DATA_PAGES);
    let stack_range = stack.stack();
    let text_r = [text_range];
    let data_r = [data_range];
    let stack_r = [stack_range];

    let layout = audit::Layout {
        mem_top: crate::mm::mem_top(),
        kernel_image: &[],
        kernel_text: &[],
        kernel_rodata: &[],
        kernel_data: &[],
        kernel_heap: &[],
        mmio: &KNOWN_MMIO,
        stacks: &[],
        user_text: &text_r,
        user_rodata: &[],
        user_data: &data_r,
        user_stack: &stack_r,
        user_heap: &[],
    };

    let report = audit(space.pml4_phys(), &layout);

    space.destroy();
    // The fixture promises it "released its frames before returning", and the
    // report is only a picture of a destroyed space if that is true. A refusal
    // is a leaked range, so it becomes an error - and the caller's audit line
    // then says the fixture failed instead of reporting clean. Both halves are
    // attempted before returning so one run names every range that refused.
    let mut refused = 0u64;
    if !mm::with(|fa| fa.free(text.start, TEXT_PAGES)) {
        refused += 1;
        crate::kprintln!(
            "address_space: user fixture could not return text frames at 0x{:x}",
            text.start
        );
    }
    if !mm::with(|fa| fa.free(data.start, DATA_PAGES)) {
        refused += 1;
        crate::kprintln!(
            "address_space: user fixture could not return data frames at 0x{:x}",
            data.start
        );
    }
    stack.release_frames();
    if refused > 0 {
        return Err(VmError::InvalidRange);
    }

    Ok(report)
}
