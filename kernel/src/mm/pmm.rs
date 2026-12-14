//! Physical frame allocator (PMM).
//!
//! Owns physical 4 KiB frames only. Virtual mappings are handled in `vmm`.
//!
//! - One authoritative `FrameAllocator` trait; random modules must not touch
//!   the bitmap directly.
//! - Dangerous physical ranges are reserved at init.
//! - Double-free detection in debug builds.
//!
//! The live allocator is `pmm.frames`, a [`DiagSpinLock`] (class `pmm`,
//! rank 2). Task context only; the shootdown IPI handler must not take it
//! (B0 §8.3). Accessors drop the lock before any output (lock-ordering
//! rule 3). Recursive acquire is fatal under DIAG.

use core::cell::UnsafeCell;

use crate::lock_src::KernelLock;
use crate::memory::{self, MemoryDb};
use crate::mm::{
    overlaps_user_window, set_phys_ranges, PhysRange, MAX_PHYS_RANGES, USER_IMAGE_BASE,
    USER_IMAGE_WINDOW_PAGES,
};
use crate::sync_diag::DiagSpinLock;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};
use log::info;

/// Size of a physical memory page.
pub const PAGE_SIZE: u64 = 4096;
const MIB: u64 = 1024 * 1024;

/// A physical 4 KiB frame identified by its start address.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PhysFrame {
    pub start: u64,
}

impl PhysFrame {
    pub const fn from_addr(addr: u64) -> Self {
        Self { start: addr }
    }
    #[inline]
    pub fn number(self) -> u64 {
        self.start / PAGE_SIZE
    }
}

/// Frame allocator errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameError {
    OutOfRange,
    Reserved,
    DoubleFree,
}

/// Authoritative frame allocation trait.
pub trait FrameAllocator {
    fn allocate(&mut self, pages: u64) -> Option<PhysFrame>;
    fn allocate_fixed(&mut self, frame: PhysFrame, pages: u64) -> Result<(), FrameError>;
    fn free(&mut self, frame: PhysFrame, pages: u64) -> Result<(), FrameError>;
    fn total_pages(&self) -> u64;
    fn allocated_pages(&self) -> u64;
}

/// First-fit physical frame allocator backed by a bitmap.
pub struct FrameAlloc {
    regions: Vec<(u64, u64)>,
    free: &'static mut [u64],
    total: u64,
    /// Pool pages unavailable to allocation, including permanent reservations.
    allocated: u64,
    bitmap_pages: u64,
    reserved: Vec<(u64, u64)>,
}

/// Page-round `[start, start + pages * PAGE_SIZE)` up to whole pages.
/// `None` when the end does not fit in `u64` or rounds to an empty range.
fn rounded_reserve(start: u64, pages: u64) -> Option<(u64, u64)> {
    let s = start & !(PAGE_SIZE - 1);
    let len = pages.checked_mul(PAGE_SIZE)?;
    let end_unaligned = start.checked_add(len)?;
    let e = end_unaligned.checked_add(PAGE_SIZE - 1)? & !(PAGE_SIZE - 1);
    if e <= s {
        return None;
    }
    Some((s, (e - s) / PAGE_SIZE))
}

fn is_pool_owned(ty: uefi::boot::MemoryType) -> bool {
    matches!(
        ty,
        uefi::boot::MemoryType::LOADER_CODE
            | uefi::boot::MemoryType::LOADER_DATA
            | uefi::boot::MemoryType::BOOT_SERVICES_CODE
            | uefi::boot::MemoryType::BOOT_SERVICES_DATA
    )
}

/// Build the pool's page regions from the memory snapshot: filtered (usable,
/// not pool-owned, not ACPI reclaim), clamped to the 1 MiB floor, page-rounded,
/// sorted and coalesced.
///
/// `None` on a malformed descriptor (end overflow — see
/// [`memory::descriptor_end`]) or on an empty result. Shared by the pre-exit
/// bitmap sizing (plan C2: the slice length is the region-derived bit count)
/// and [`FrameAlloc::new`]. Each uses its own immutable snapshot; the final
/// regions must fit in the bitmap allocated from the earlier sizing map.
fn build_regions(db: &MemoryDb) -> Option<Vec<(u64, u64)>> {
    let mut raw: Vec<(u64, u64)> = db
        .entries()
        .iter()
        .filter(|d| {
            memory::is_usable(d.ty) && !is_pool_owned(d.ty) && !memory::is_acpi_reclaim(d.ty)
        })
        .map(|d| (d.phys_start, d.page_count))
        .collect();

    let mut regions: Vec<(u64, u64)> = Vec::new();
    for (start, pages) in raw.drain(..) {
        // A descriptor whose end overflows is malformed firmware input:
        // refuse the pool rather than build a region from a wrapped end.
        let Some(mut e) = memory::descriptor_end(start, pages) else {
            return None;
        };
        let mut s = start;
        if s < MIB {
            s = MIB;
        }
        s = (s + PAGE_SIZE - 1) & !(PAGE_SIZE - 1);
        e &= !(PAGE_SIZE - 1);
        if e > s {
            regions.push((s, (e - s) / PAGE_SIZE));
        }
    }
    regions.sort_unstable_by_key(|&(s, _)| s);

    let mut merged: Vec<(u64, u64)> = Vec::new();
    for (s, p) in regions {
        if let Some(last) = merged.last_mut() {
            if memory::descriptor_end(last.0, last.1) == Some(s) {
                last.1 += p;
                continue;
            }
        }
        merged.push((s, p));
    }
    if merged.is_empty() {
        return None;
    }
    Some(merged)
}

/// Bitmap length the regions need: one bit per page frame below the highest
/// region end, rounded up to whole words. `None` when the count is zero,
/// overflows, or cannot be addressed on this target.
fn bitmap_words(regions: &[(u64, u64)]) -> Option<usize> {
    let mut max_page = 0u64;
    for &(s, p) in regions {
        max_page = max_page.max(memory::descriptor_end(s, p)? / PAGE_SIZE);
    }
    let bits = usize::try_from(max_page).ok()?;
    if bits == 0 {
        return None;
    }
    Some(bits.div_ceil(64))
}

/// One-shot slot for the pre-exit-allocated frame bitmap.
///
/// `allocate_pool` is a boot service, so plan C2 allocates the bitmap before
/// ExitBootServices and [`FrameAlloc::new`] only consumes it afterwards — the
/// C4 gate Stanley pinned (post-exit `FrameAlloc::new` must never call
/// `allocate_pool`). Written once on the BSP in `boot_main`, read once by
/// `FrameAlloc::new`; both run before any AP starts, so no lock is needed.
struct BitmapSlot(UnsafeCell<Option<&'static mut [u64]>>);
// SAFETY: the write happens on the BSP before SMP bring-up and the read after
// it in the same boot thread's continuation; `install` then `take` is a
// happens-before chain through the boot sequence, not concurrent access.
unsafe impl Sync for BitmapSlot {}

static BITMAP: BitmapSlot = BitmapSlot(UnsafeCell::new(None));

/// Install the bitmap allocated by the pre-exit step (plan C2).
///
/// Called once from `boot_main`, on the BSP, before ExitBootServices.
pub fn install_bitmap(free: &'static mut [u64]) {
    // SAFETY: BSP-only, once, before any AP starts (see `BitmapSlot`).
    unsafe { *BITMAP.0.get() = Some(free) };
}

/// Take the installed bitmap. `None` when the pre-exit allocation did not
/// run: the caller refuses the pool rather than reaching for a boot service.
fn take_bitmap() -> Option<&'static mut [u64]> {
    // SAFETY: BSP-only, once, after `install` (see `BitmapSlot`).
    unsafe { (*BITMAP.0.get()).take() }
}

/// Allocate the frame bitmap with boot services, before ExitBootServices
/// (plan C2 step 2 / Stanley's C4 gate).
///
/// The slice length is derived from this sizing snapshot. [`FrameAlloc::new`]
/// uses the same [`build_regions`] computation on the final snapshot and
/// refuses construction if those regions need a larger bitmap. This is the
/// only place in the pool that calls `allocate_pool`.
pub fn alloc_bitmap(db: &MemoryDb) -> Option<&'static mut [u64]> {
    let regions = build_regions(db)?;
    let words = bitmap_words(&regions)?;
    let byte_len = words * 8;

    let ptr = uefi::boot::allocate_pool(uefi::boot::MemoryType::LOADER_DATA, byte_len).ok()?;
    // SAFETY: `allocate_pool` returned at least `byte_len` writable bytes of
    // LOADER_DATA that outlive the handoff (the kernel never frees them), and
    // a `[u64]` view needs no more than 8-byte alignment, which UEFI pool
    // allocations satisfy.
    let free: &'static mut [u64] =
        unsafe { core::slice::from_raw_parts_mut(ptr.as_ptr().cast::<u64>(), words) };
    free.fill(u64::MAX);
    Some(free)
}

impl FrameAlloc {
    /// Build the live allocator from the pre-exit-allocated bitmap.
    ///
    /// No `allocate_pool` here: plan C2 moved that boot-service call to
    /// [`alloc_bitmap`], which `boot_main` runs before ExitBootServices.
    pub fn new(db: &MemoryDb) -> Option<Self> {
        let regions = build_regions(db)?;
        let Some(free) = take_bitmap() else {
            // The pre-exit step did not run: refuse the pool rather than
            // reaching for a boot service (Stanley's C4 gate).
            info!("mm: frame bitmap was not allocated pre-exit; refusing pool");
            return None;
        };
        // The bitmap was sized pre-exit from an earlier map. Descriptor
        // changes between that map and this final snapshot can grow or shrink
        // the region-derived requirement. A larger slice is safe: allocation
        // walks the regions, so its tail is inert. If the final regions need
        // more words than the installed slice contains, refuse construction
        // rather than assume coverage or allocate after ExitBootServices.
        if free.len() < bitmap_words(&regions)? {
            info!("mm: pre-exit bitmap is smaller than the regions need; refusing pool");
            return None;
        }
        let total: u64 = regions.iter().map(|&(_, p)| p).sum();
        let bitmap_addr = free.as_ptr() as u64;
        let bitmap_pages = ((free.len() * 8) as u64).div_ceil(PAGE_SIZE);
        let mut alloc = FrameAlloc {
            regions,
            free,
            total,
            allocated: 0,
            bitmap_pages,
            reserved: Vec::new(),
        };
        // LOADER_DATA backing for this bitmap. `reserve_range` records it
        // even when the address is outside the filtered pool, and it does
        // not index `free` for an out-of-pool page.
        alloc.reserve_range(bitmap_addr, bitmap_pages);
        alloc.reserve_kernel_own();
        Some(alloc)
    }

    /// Record a physical range as permanently reserved.
    ///
    /// The whole range is pushed onto `reserved`, which [`Self::overlaps_reserved`]
    /// consults. Only pages whose index is inside this bitmap are cleared in
    /// `free`. A GOP aperture above the last usable page (for example
    /// `0x8000_0000` on a machine whose pool ends at 2 GiB) is record-only.
    /// Newly reserved free pool pages count as allocated. Pages already
    /// allocated (such as stack guards), duplicate reservations and holes
    /// never consume headroom twice.
    pub fn reserve_range(&mut self, start: u64, pages: u64) {
        if pages == 0 {
            return;
        }
        let Some((s, rounded)) = rounded_reserve(start, pages) else {
            info!("FrameAlloc: reservation overflow at {start:x} pages {pages}; halting");
            loop {}
        };
        self.reserved.push((s, rounded));
        let bits = self.free.len().saturating_mul(64);
        let start_page = (s / PAGE_SIZE) as usize;
        if start_page >= bits {
            return;
        }
        let in_bitmap = rounded.min((bits - start_page) as u64);
        let end_page = start_page + in_bitmap as usize;
        let mut newly_reserved = 0u64;
        for &(region_start, region_pages) in &self.regions {
            let first = start_page.max(Self::page_of(region_start));
            let last = end_page.min(
                Self::page_of(region_start).saturating_add(region_pages as usize),
            );
            for bit in first..last {
                if self
                    .free
                    .get(bit / 64)
                    .is_some_and(|word| *word & (1u64 << (bit % 64)) != 0)
                {
                    newly_reserved += 1;
                }
            }
        }
        self.mark_free(s, in_bitmap, false);
        self.allocated += newly_reserved;
    }

    /// Reserve kernel-owned physical ranges. Called once during init.
    fn reserve_kernel_own(&mut self) {
        // Bitmap backing was allocated pre-exit (`alloc_bitmap`) and installed into
        // the allocator by `FrameAlloc::new` before this call.
        // `boot_main` records the LoadedImage extent, the firmware stack, and
        // the framebuffer aperture once those extents exist. `HEAP_MEM` and
        // `MEMORY_DB` are statics inside the image extent.

        // The user image's virtual window. Frames here are *also* the virtual
        // addresses a user image is mapped at, because the kernel is
        // identity-mapped and services every process on that process's own
        // page table. A frame handed out here for anything else — a user
        // stack, a page table, a heap block — lands on top of the image's own
        // pages. See `crate::mm::overlaps_user_window`.
        //
        // Only the prefix this bitmap covers is passed in. The tail is not
        // memory on a smaller machine, so it is not recorded either.
        let bits = self.free.len() * 64;
        let first = Self::page_of(USER_IMAGE_BASE);
        if first < bits {
            let pages = (USER_IMAGE_WINDOW_PAGES as usize).min(bits - first);
            self.reserve_range(USER_IMAGE_BASE, pages as u64);
        }
    }

    #[inline]
    fn page_of(addr: u64) -> usize {
        PhysFrame::from_addr(addr).number() as usize
    }

    fn overlaps_reserved(&self, addr: u64, pages: u64) -> bool {
        let end = addr + pages * PAGE_SIZE;
        self.reserved.iter().any(|&(s, p)| {
            let re = s + p * PAGE_SIZE;
            addr < re && s < end
        })
    }

    fn spans_regions(&self, addr: u64, pages: u64) -> bool {
        let end = addr + pages * PAGE_SIZE;
        self.regions
            .iter()
            .any(|&(start, region_pages)| addr >= start && end <= start + region_pages * PAGE_SIZE)
    }

    fn mark_free(&mut self, addr: u64, pages: u64, free: bool) {
        let start_bit = Self::page_of(addr);
        let limit = self.free.len().saturating_mul(64);
        for i in 0..pages as usize {
            let bit = start_bit.saturating_add(i);
            if bit >= limit {
                return;
            }
            let word = bit / 64;
            let mask = 1u64 << (bit % 64);
            if free {
                self.free[word] |= mask;
            } else {
                self.free[word] &= !mask;
            }
        }
    }

    fn is_free_range(&self, addr: u64, pages: u64) -> bool {
        let start_bit = Self::page_of(addr);
        let limit = self.free.len().saturating_mul(64);
        for i in 0..pages as usize {
            let bit = start_bit.saturating_add(i);
            if bit >= limit {
                return false;
            }
            let word = bit / 64;
            if self.free[word] & (1u64 << (bit % 64)) == 0 {
                return false;
            }
        }
        true
    }

    #[inline]
    fn assert_not_reserved(&self, addr: u64, pages: u64) {
        debug_assert!(
            !self.overlaps_reserved(addr, pages),
            "frame 0x{:x} overlaps reserved range",
            addr
        );
    }

    /// Backward-compatible: allocate `pages` contiguous frames, return start address.
    pub fn alloc(&mut self, pages: u64) -> Option<u64> {
        self.allocate(pages).map(|f| f.start)
    }

    /// Allocate `pages` contiguous frames aligned to `align` bytes (a power of
    /// two >= `PAGE_SIZE`). Used for 2 MiB `SHM_HUGE` regions.
    pub fn allocate_aligned(&mut self, pages: u64, align: u64) -> Option<PhysFrame> {
        if pages == 0 || align < PAGE_SIZE || !align.is_power_of_two() {
            return None;
        }
        if align == PAGE_SIZE {
            return self.allocate(pages);
        }
        let align_mask = align - 1;
        for &(start, region_pages) in &self.regions {
            if region_pages < pages {
                continue;
            }
            let last_start = start + (region_pages - pages) * PAGE_SIZE;
            let rem = start & align_mask;
            let mut cand = if rem == 0 {
                start
            } else {
                match start.checked_add(align - rem) {
                    Some(c) => c,
                    None => continue,
                }
            };
            while cand <= last_start {
                if self.overlaps_reserved(cand, pages) || overlaps_user_window(cand, pages) {
                    cand = match cand.checked_add(align) {
                        Some(c) => c,
                        None => break,
                    };
                    continue;
                }
                if self.is_free_range(cand, pages) {
                    self.assert_not_reserved(cand, pages);
                    self.mark_free(cand, pages, false);
                    self.allocated += pages;
                    return Some(PhysFrame::from_addr(cand));
                }
                cand = match cand.checked_add(align) {
                    Some(c) => c,
                    None => break,
                };
            }
        }
        None
    }

    /// Number of free pool pages, excluding permanent reservations.
    pub fn free_pages(&self) -> u64 {
        self.total.saturating_sub(self.allocated)
    }

    /// Backward-compatible: free frames at `addr`, returns true on success.
    pub fn free(&mut self, addr: u64, pages: u64) -> bool {
        <Self as FrameAllocator>::free(self, PhysFrame::from_addr(addr), pages).is_ok()
    }

    /// Backward-compatible: allocate at fixed address.
    pub fn alloc_at(&mut self, addr: u64, pages: u64) -> Option<u64> {
        self.allocate_fixed(PhysFrame::from_addr(addr), pages)
            .ok()
            .map(|_| addr)
    }

    /// Copy counters out of the allocator. Printing is [`print_snapshot`]'s
    /// job so `pmm.frames` can be dropped first (lock-ordering rule 3).
    fn snapshot(&self) -> FrameSnapshot {
        FrameSnapshot {
            regions: self.regions.len(),
            total: self.total_pages(),
            allocated: self.allocated,
            bitmap_pages: self.bitmap_pages,
            first_region: self.regions.first().map(|&(start, _)| start),
            reserved: self.reserved.len(),
        }
    }

    /// Debug dump. Prints while `self` is borrowed, so a `with(|fa| fa.stats())`
    /// caller still holds `pmm.frames` (lock-ordering rule 3). Snapshot first
    /// if output must run after the lock drops.
    pub fn stats(&self) {
        print_snapshot(self.snapshot());
    }
}

/// Counters copied out of [`FrameAlloc`] so output can run without the lock.
struct FrameSnapshot {
    regions: usize,
    total: u64,
    allocated: u64,
    bitmap_pages: u64,
    first_region: Option<u64>,
    reserved: usize,
}

fn print_snapshot(s: FrameSnapshot) {
    info!("FrameAlloc:");
    info!("  Regions:          {}", s.regions);
    let free_pages = s.total - s.allocated;
    info!(
        "  Total:            {} frames ({} MiB)",
        s.total,
        s.total * PAGE_SIZE / MIB
    );
    info!(
        "  Free:             {} frames ({} MiB)",
        free_pages,
        free_pages * PAGE_SIZE / MIB
    );
    info!(
        "  Used:             {} frames ({} MiB)",
        s.allocated,
        s.allocated * PAGE_SIZE / MIB
    );
    info!(
        "  Bitmap overhead:  {} MiB (UEFI pool)",
        s.bitmap_pages * PAGE_SIZE / MIB
    );
    if let Some(start) = s.first_region {
        info!("  First region:     0x{start:016x}");
    }
    info!("  Reserved ranges:  {}", s.reserved);
}

impl FrameAllocator for FrameAlloc {
    fn allocate(&mut self, pages: u64) -> Option<PhysFrame> {
        if pages == 0 {
            return None;
        }
        for &(start, region_pages) in &self.regions {
            if region_pages < pages {
                continue;
            }
            let last_start = start + (region_pages - pages) * PAGE_SIZE;
            let mut cand = start;
            while cand <= last_start {
                // The window is already marked not-free by
                // `reserve_kernel_own`; this restates it at the point of
                // allocation so the invariant holds even if the reservation
                // is ever dropped or the bitmap is rebuilt.
                if self.overlaps_reserved(cand, pages) || overlaps_user_window(cand, pages) {
                    cand += PAGE_SIZE;
                    continue;
                }
                if self.is_free_range(cand, pages) {
                    self.assert_not_reserved(cand, pages);
                    self.mark_free(cand, pages, false);
                    self.allocated += pages;
                    return Some(PhysFrame::from_addr(cand));
                }
                cand += PAGE_SIZE;
            }
        }
        None
    }

    fn allocate_fixed(&mut self, frame: PhysFrame, pages: u64) -> Result<(), FrameError> {
        if pages == 0 {
            return Ok(());
        }
        if frame.start % PAGE_SIZE != 0 {
            return Err(FrameError::OutOfRange);
        }
        if self.overlaps_reserved(frame.start, pages) || overlaps_user_window(frame.start, pages) {
            return Err(FrameError::Reserved);
        }
        if !self.spans_regions(frame.start, pages) {
            return Err(FrameError::OutOfRange);
        }
        if !self.is_free_range(frame.start, pages) {
            return Err(FrameError::Reserved);
        }
        self.assert_not_reserved(frame.start, pages);
        self.mark_free(frame.start, pages, false);
        self.allocated += pages;
        Ok(())
    }

    fn free(&mut self, frame: PhysFrame, pages: u64) -> Result<(), FrameError> {
        if pages == 0 {
            return Ok(());
        }
        if frame.start % PAGE_SIZE != 0 {
            return Err(FrameError::OutOfRange);
        }
        if !self.spans_regions(frame.start, pages) {
            return Err(FrameError::OutOfRange);
        }
        if self.overlaps_reserved(frame.start, pages) || overlaps_user_window(frame.start, pages) {
            return Err(FrameError::Reserved);
        }
        if self.is_free_range(frame.start, pages) {
            return Err(FrameError::DoubleFree);
        }
        self.mark_free(frame.start, pages, true);
        self.allocated = self.allocated.saturating_sub(pages);
        Ok(())
    }

    fn total_pages(&self) -> u64 {
        self.total
    }

    fn allocated_pages(&self) -> u64 {
        self.allocated
    }
}

/// Insert `[start, end)` into the sorted, non-overlapping prefix `out[..*n]`.
///
/// `out[i].end == start` and `out[i].start == end` touch, so they merge. A
/// range that would occupy a new slot once `*n` is [`MAX_PHYS_RANGES`] returns
/// `false` and leaves `out` and `n` unchanged.
fn insert_coalesced(
    out: &mut [PhysRange; MAX_PHYS_RANGES],
    n: &mut usize,
    start: u64,
    end: u64,
) -> bool {
    let mut i = 0;
    while i < *n && out[i].end < start {
        i += 1;
    }
    if i == *n {
        if *n >= MAX_PHYS_RANGES {
            return false;
        }
        out[*n] = PhysRange { start, end };
        *n += 1;
        return true;
    }
    if out[i].start > end {
        if *n >= MAX_PHYS_RANGES {
            return false;
        }
        let mut j = *n;
        while j > i {
            out[j] = out[j - 1];
            j -= 1;
        }
        out[i] = PhysRange { start, end };
        *n += 1;
        return true;
    }
    if start < out[i].start {
        out[i].start = start;
    }
    if end > out[i].end {
        out[i].end = end;
    }
    let mut k = i + 1;
    while k < *n && out[k].start <= out[i].end {
        if out[k].end > out[i].end {
            out[i].end = out[k].end;
        }
        k += 1;
    }
    let drop = k - (i + 1);
    if drop > 0 {
        let mut dst = i + 1;
        let mut src = k;
        while src < *n {
            out[dst] = out[src];
            dst += 1;
            src += 1;
        }
        *n -= drop;
    }
    true
}

/// Publish usable physical extents, coalesced.
///
/// The old identity map swept `0..mem_top`, which appears safe only while RAM
/// is contiguous. q35 places a MMIO hole at 2..4 GiB and moves RAM above it,
/// so that sweep maps 1.5 M pages on a 4 GiB guest although only 512 K are
/// RAM. Keep the complete low physical window through the q35 RAM/MMIO split
/// (where firmware, the loaded image and early boot allocations live), plus the
/// usable RAM and the firmware-owned data extents above it -- the latter are
/// what `acpi::check_tables` reads, so dropping them reintroduces register
/// 1.25. The LAPIC and I/O APIC remain explicitly mapped by `smp::map_mmio`.
///
/// Each tail is merged into the list before the [`MAX_PHYS_RANGES`] cap, so
/// adjacent fragments share one slot. If the coalesced list still does not
/// fit, this publishes nothing and returns `false`. [`init`] then refuses to
/// build the frame pool. An empty table is not a contiguous map.
fn capture_phys_ranges(db: &MemoryDb) -> bool {
    const Q35_LOW_RAM_END: u64 = 0x8000_0000;
    let entries = db.entries();

    // Firmware order is not guaranteed. A later descriptor may bridge
    // earlier islands, so checking capacity in input order can reject a map
    // that fits. Visit descriptors by start address without moving the boot
    // snapshot or allocating on the heap. With sorted starts a gap is final.
    const _: () = assert!(memory::MAX_DESCRIPTORS <= u16::MAX as usize);
    let mut order = [0u16; memory::MAX_DESCRIPTORS];
    let Some(order) = order.get_mut(..entries.len()) else {
        return false;
    };
    for (index, slot) in order.iter_mut().enumerate() {
        *slot = index as u16;
    }
    order.sort_unstable_by_key(|&i| entries[usize::from(i)].phys_start);

    let mut out = [PhysRange { start: 0, end: 0 }; MAX_PHYS_RANGES];
    // The <=2 GiB configurations that already pass map the entire low window.
    // Keep that exact coverage: it contains the EFI image, firmware allocations
    // and tables the kernel still touches after paging starts.
    out[0] = PhysRange {
        start: 0,
        end: Q35_LOW_RAM_END,
    };
    // Refuse a malformed map here rather than deriving a bound from a wrapped
    // end: `top_address` is the shared checked validation (memory.rs).
    let Some(mem_top) = db.top_address() else {
        info!("mm: usable descriptor end overflows; refusing map");
        return false;
    };
    let mut n = 1usize;
    // Above the low window the map follows the firmware's types, with one
    // addition: `is_firmware_data` names memory the allocator must never own
    // but that `acpi::report()` reads through after `load_cr3`. ACPI reclaim
    // joins that set here — mapped, because the RSDP and the tables behind it
    // are `AcpiReclaim` and register 1.25 depends on the read not faulting —
    // while `FrameAlloc::new` excludes it from the pool via
    // `memory::is_acpi_reclaim` (no ExitBootServices, so the pages are not
    // ours to reuse). A descriptor that starts below 2 GiB and ends above it
    // contributes `[2 GiB, end)` only. The low window already covers its head,
    // and discarding the descriptor would leave the high tail in the frame
    // pool and out of this list. The clamp at `mem_top` is *exempt* for
    // firmware data: `top_address()` derives from usable types alone, so the
    // usable top can sit below a RuntimeServicesData or ACPI_NVS allocation
    // the RSDP and the tables live in, and clamping it out of the map
    // brings back a fault this map exists to prevent — the raw ACPI
    // readers fault on a page the identity map never covered. For usable
    // descriptors the clamp stays and excludes nothing (`top_address()` is
    // the highest end among exactly those, register 1.25); everything the
    // clamp exists to keep out — the reserved and MMIO blob above the top of
    // RAM — is neither usable nor firmware data, so the type test still
    // excludes it. The clamp is on the descriptor's start (and on the
    // intersected start), never on `end`.
    for &index in order.iter() {
        let d = &entries[usize::from(index)];
        if !(memory::is_usable(d.ty) || memory::is_firmware_data(d.ty)) {
            continue;
        }
        let firmware = memory::is_firmware_data(d.ty);
        if !firmware && d.phys_start >= mem_top {
            continue;
        }
        // The same shared checked validation the pool uses: a malformed
        // descriptor refuses the whole map instead of being skipped, so a
        // wrapped end can never silently drop a range the boot still needs.
        let Some(end) = memory::descriptor_end(d.phys_start, d.page_count) else {
            info!("mm: descriptor end overflows; refusing map");
            return false;
        };
        let start = d.phys_start.max(Q35_LOW_RAM_END);
        if start >= end {
            continue;
        }
        if !firmware && start >= mem_top {
            continue;
        }
        if !insert_coalesced(&mut out, &mut n, start, end) {
            info!("mm: >{MAX_PHYS_RANGES} physical extents after coalescing; refusing map");
            return false;
        }
    }

    let pages: u64 = out[..n].iter().map(|r| r.pages()).sum();
    info!(
        "mm: {n} physical extents, {} pages (mem_top=0x{:x})",
        pages, mem_top
    );
    set_phys_ranges(&out[..n])
}

/// Live frame allocator. Class `pmm`, rank 2, task context only.
/// The shootdown IPI handler must not take this lock (B0 §8.3).
static ALLOC: DiagSpinLock<Option<FrameAlloc>, KernelLock> =
    DiagSpinLock::new_named("pmm.frames", None);

/// Lock-free mirrors of the live pool's `total` / `allocated` counters,
/// refreshed at `init` and after every [`with`] closure. Readers that must
/// not take `pmm.frames` (e.g. the desktop's once-a-second info read) use
/// [`counters_lockfree`]; the mirror may lag the bitmap by one in-flight
/// `with`, which is fine for a display counter.
static POOL_TOTAL_MIRROR: AtomicU64 = AtomicU64::new(0);
static POOL_ALLOCATED_MIRROR: AtomicU64 = AtomicU64::new(0);

/// `(total_pages, allocated_pages)` of the live frame pool without taking
/// `pmm.frames`. `(0, 0)` before [`init`]. Total never changes after init;
/// `allocated` is mirrored after every mutating `with`, so it is exact up to
/// one in-flight closure.
pub fn counters_lockfree() -> (u64, u64) {
    (
        POOL_TOTAL_MIRROR.load(Ordering::Relaxed),
        POOL_ALLOCATED_MIRROR.load(Ordering::Relaxed),
    )
}

pub fn init(db: &MemoryDb) -> bool {
    if !capture_phys_ranges(db) {
        info!("mm: physical extent table does not fit; halting");
        return false;
    }
    let allocator = match FrameAlloc::new(db) {
        Some(fa) => fa,
        None => {
            info!("mm: failed to build frame allocator");
            return false;
        }
    };
    POOL_TOTAL_MIRROR.store(allocator.total, Ordering::Relaxed);
    POOL_ALLOCATED_MIRROR.store(allocator.allocated, Ordering::Relaxed);
    {
        let mut guard = ALLOC.lock();
        *guard = Some(allocator);
    }
    info!("mm: frame allocator live");
    true
}

/// Run `f` against the live frame allocator.
///
/// Takes `pmm.frames` for the duration of `f` and drops it before returning.
/// Closures must not print (`kprintln!` / `log`) and must not re-enter
/// [`with`], [`alloc_frame`], or [`free_frame`]: the lock is not re-entrant,
/// and recursive acquire is fatal under DIAG.
pub fn with<R>(f: impl FnOnce(&mut FrameAlloc) -> R) -> R {
    let mut guard = ALLOC.lock();
    let fa = guard.as_mut().expect("mm::init must run before mm::with");
    let r = f(fa);
    POOL_TOTAL_MIRROR.store(fa.total, Ordering::Relaxed);
    POOL_ALLOCATED_MIRROR.store(fa.allocated, Ordering::Relaxed);
    r
}

/// Convenience: allocate a single 4 KiB frame, return its PhysFrame.
pub fn alloc_frame() -> Option<PhysFrame> {
    with(|fa| fa.allocate(1))
}

/// Convenience: free a single 4 KiB frame at `addr`, and say so when the
/// allocator refuses.
///
/// The refusal is returned rather than absorbed because the caller is the only
/// party that knows what `addr` was. `OutOfRange` means a page-table walk handed
/// back an address the pool never owned; `DoubleFree` means two owners believed
/// they held this frame. Different bugs, different next questions, and `pmm`
/// cannot tell them apart from a frame number. `Reserved` means the range
/// overlaps a permanent reservation or the user-image window. Every refusal
/// precedes bitmap/accounting changes, leaving the pool as it was found.
///
/// Report from the caller, not from inside a [`with`] closure: this drops
/// `pmm.frames` on the way out, and printing under it is lock-ordering rule 3.
pub fn free_frame(addr: u64) -> Result<(), FrameError> {
    with(|fa| <FrameAlloc as FrameAllocator>::free(fa, PhysFrame::from_addr(addr), 1))
}

pub fn alloc_frame_range(pages: u64) -> Option<PhysFrame> {
    with(|fa| fa.allocate(pages))
}

pub fn alloc_aligned_frame_range(pages: u64, align: u64) -> Option<PhysFrame> {
    with(|fa| fa.allocate_aligned(pages, align))
}

/// Why a reserving allocation was refused.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReserveRefusal {
    /// The caller asked to keep pages in reserve and this allocation would
    /// have eaten into it.
    Headroom,
    /// The pool has no run of that many pages at all.
    NoFrames,
}

/// Allocate `pages` only if at least `reserve_pages` stay free afterwards,
/// with the free count read **under the same `pmm.frames` lock** as the
/// allocation.
///
/// Sampling `free_pages()` and then calling [`alloc_frame_range`] is two
/// separate acquisitions, so two CPUs can both observe enough headroom and
/// both allocate, leaving the pool below the reserve the caller promised to
/// keep (`M2-1`'s `SHM_PMM_HEADROOM_PAGES`). This makes the check and the
/// claim one step.
pub fn alloc_frame_range_reserving(
    pages: u64,
    reserve_pages: u64,
) -> Result<PhysFrame, ReserveRefusal> {
    with(|fa| allocate_reserving(fa, pages, reserve_pages, |fa, pages| fa.allocate(pages)))
}

/// Aligned counterpart of [`alloc_frame_range_reserving`].
pub fn alloc_aligned_frame_range_reserving(
    pages: u64,
    align: u64,
    reserve_pages: u64,
) -> Result<PhysFrame, ReserveRefusal> {
    with(|fa| {
        allocate_reserving(fa, pages, reserve_pages, |fa, pages| {
            fa.allocate_aligned(pages, align)
        })
    })
}

fn allocate_reserving(
    fa: &mut FrameAlloc,
    pages: u64,
    reserve_pages: u64,
    allocate: impl FnOnce(&mut FrameAlloc, u64) -> Option<PhysFrame>,
) -> Result<PhysFrame, ReserveRefusal> {
    if fa.free_pages() < pages.saturating_add(reserve_pages) {
        return Err(ReserveRefusal::Headroom);
    }
    allocate(fa, pages).ok_or(ReserveRefusal::NoFrames)
}

pub fn free_pages() -> u64 {
    with(|fa| fa.free_pages())
}

static KERNEL_PML4: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

pub fn set_kernel_pml4(pml4: u64) {
    KERNEL_PML4.store(pml4, core::sync::atomic::Ordering::SeqCst);
}

pub fn kernel_pml4() -> u64 {
    KERNEL_PML4.load(core::sync::atomic::Ordering::SeqCst)
}
