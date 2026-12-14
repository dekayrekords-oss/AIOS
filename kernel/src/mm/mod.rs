//! Memory management: physical frames, virtual mappings, address spaces,
//! safe user/kernel copies, kernel stacks, and the kernel heap.
//!
//! Architecture:
//! - `pmm`   — physical frame ownership (bitmap, `FrameAllocator` trait, `PhysFrame`)
//! - `vmm`   — virtual page-table manipulation (map/unmap, flags)
//! - `address_space` — per-process address spaces with kernel/user split
//! - `usercopy` — safe movement across the privilege boundary
//! - `stack`  — kernel stacks with guard pages
//! - `heap`   — kernel object allocation (bump allocator, `#[global_allocator]`)

pub mod address_space;
pub mod audit;
pub mod enforce;
pub mod heap;
pub mod hostile;
pub mod pmm;
pub mod sections;
pub mod shared_channel;
pub mod shm_model;
pub mod shootdown;
pub mod shootdown_rt;
pub mod stack;
pub mod usercopy;
pub mod vmm;

// Re-export the high-traffic items from the old `mm` facade so callers don't
// need to qualify every path.
pub use pmm::{
    alloc_aligned_frame_range, alloc_aligned_frame_range_reserving, alloc_frame, alloc_frame_range,
    alloc_frame_range_reserving, free_frame, free_pages, init, kernel_pml4, set_kernel_pml4, with,
    FrameAlloc, FrameAllocator, PhysFrame, ReserveRefusal, PAGE_SIZE,
};
pub use vmm::flags as PAGE_FLAGS;

/// Highest physical address covered by usable RAM (set during paging init).
static MEM_TOP: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Record the highest usable RAM address (called during `vmm::init`).
pub fn set_mem_top(addr: u64) {
    MEM_TOP.store(addr, core::sync::atomic::Ordering::SeqCst);
}

/// Returns the highest usable RAM address known at boot.
///
/// This is an upper *bound*, not a description of what is mapped: usable RAM
/// is not necessarily contiguous up to this address. See [`ram_ranges`], which
/// is what mapping code must use.
pub fn mem_top() -> u64 {
    MEM_TOP.load(core::sync::atomic::Ordering::SeqCst)
}

/// Maximum number of usable physical extents retained at boot.
///
/// UEFI maps often contain many small allocation fragments; this fixed bound
/// keeps the per-process mirror scratch storage bounded while comfortably
/// covering the observed q35 maps. Fragments that touch are coalesced before
/// this bound is applied. If the coalesced list still does not fit, boot
/// refuses the map: it does not publish an empty table, and it does not sweep
/// `0..mem_top`.
pub const MAX_PHYS_RANGES: usize = 128;

/// One contiguous physical extent the firmware marked usable, `[start, end)`.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct PhysRange {
    pub start: u64,
    pub end: u64,
}

impl PhysRange {
    /// Length in whole pages, rounding a partial trailing page up.
    pub const fn pages(self) -> u64 {
        self.end.saturating_sub(self.start).div_ceil(PAGE_SIZE)
    }
}

/// Written once at boot, read-only thereafter.
///
/// The table is immutable after publication, but `AddressSpace::new_user()`
/// reads it on any CPU. `PHYS_RANGES_STATE` makes that one-time publish
/// explicit: no reader can observe the table until the BSP has finished its
/// non-atomic writes, and a later caller cannot rewrite it under a reader.
struct PhysRangeCell {
    inner: core::cell::UnsafeCell<PhysRangeTable>,
}
// SAFETY: the state machine grants exactly one writer before publication;
// readers acquire the ready state and never mutate the table.
unsafe impl Sync for PhysRangeCell {}

#[derive(Clone, Copy)]
struct PhysRangeTable {
    ranges: [PhysRange; MAX_PHYS_RANGES],
    len: usize,
}

static PHYS_RANGES: PhysRangeCell = PhysRangeCell {
    inner: core::cell::UnsafeCell::new(PhysRangeTable {
        ranges: [PhysRange { start: 0, end: 0 }; MAX_PHYS_RANGES],
        len: 0,
    }),
};

// 0 = uninitialized, 1 = BSP is filling the table, 2 = immutable and ready.
static PHYS_RANGES_STATE: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(0);

/// Publish the firmware's usable extents. Called once from `mm::init`.
///
/// Returns `false` if somebody already began publication; that caller must not
/// mutate the backing table because user-address-space construction can be
/// reading it on another CPU.
pub fn set_phys_ranges(ranges: &[PhysRange]) -> bool {
    use core::sync::atomic::Ordering;

    if PHYS_RANGES_STATE
        .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return false;
    }
    let table = unsafe { &mut *PHYS_RANGES.inner.get() };
    let n = ranges.len().min(MAX_PHYS_RANGES);
    table.ranges[..n].copy_from_slice(&ranges[..n]);
    table.len = n;
    PHYS_RANGES_STATE.store(2, Ordering::Release);
    true
}

/// The usable physical extents, sorted and coalesced.
///
/// Returns the count written into `out`.
///
/// **Mapping code must use this, not `0..mem_top()`.** Firmware hands usable
/// RAM over as a *list*, and on any machine with more than about 2 GiB that
/// list has a hole: q35 reserves 2..4 GiB for MMIO and places the remainder
/// above 4 GiB, so with 4 GiB installed the highest usable address is 6 GiB.
/// Mapping `0..mem_top` therefore sweeps in 2 GiB that is not RAM — 1.5 M
/// pages instead of 512 K, paid once by the kernel identity map and again by
/// every process mirror. That is enough to stall an 8-vCPU suite under TCG.
///
/// The boot-time map deliberately keeps all UEFI-reclaimable ranges, including
/// ACPI reclaim, because the kernel reads its RSDP → XSDT → MADT path after
/// paging init. MMIO is mapped explicitly by the subsystem that needs it
/// (`smp::map_mmio` for LAPIC/I/O APIC), just as it was on the proven <=2 GiB
/// configurations.
pub fn phys_ranges(out: &mut [PhysRange]) -> usize {
    use core::sync::atomic::Ordering;

    if PHYS_RANGES_STATE.load(Ordering::Acquire) != 2 {
        return 0;
    }
    let table = unsafe { &*PHYS_RANGES.inner.get() };
    let n = table.len.min(out.len());
    out[..n].copy_from_slice(&table.ranges[..n]);
    n
}

/// True if every byte of `[addr, addr + len)` lies inside one published extent.
///
/// Reads the table in place so a caller on a bounded kernel stack can ask
/// "would this fault?" without copying [`MAX_PHYS_RANGES`] ranges out first.
///
/// An unpublished table, and a published table whose length is zero, answers
/// `false`. Neither is a contiguous `0..mem_top` map. A `true` answer here
/// would let a firmware read treat a hole as mapped.
pub fn identity_covers(addr: u64, len: u64) -> bool {
    use core::sync::atomic::Ordering;

    if PHYS_RANGES_STATE.load(Ordering::Acquire) != 2 {
        return false;
    }
    let table = unsafe { &*PHYS_RANGES.inner.get() };
    if table.len == 0 {
        return false;
    }
    let Some(end) = addr.checked_add(len) else {
        return false;
    };
    table.ranges[..table.len]
        .iter()
        .any(|r| r.start <= addr && end <= r.end)
}

/// Link base of the ordinary user programs (`user/shared/user.ld`).
pub const USER_LINK_BASE: u64 = 0x40_0000;

/// Link base of the small fault-injection programs.
///
/// There are two bases, not one: the tiny tests that exist to raise a fault
/// are built without the shared script and land 2 MiB lower. Both are inside
/// the reserved window, and an image outside it is refused by `elf::load`.
pub const USER_LINK_BASE_LOW: u64 = 0x20_0000;

/// Lowest virtual address any user image may occupy.
pub const USER_IMAGE_BASE: u64 = USER_LINK_BASE_LOW;

/// One past the highest virtual address a user image may occupy (8 MiB).
///
/// The largest program shipped today ends at 0x403aa8, so this is ~250×
/// headroom. It is deliberately generous: the reservation costs frames that
/// nothing will ever allocate, and running out of image room is a far worse
/// failure than losing 6 MiB of a gigabyte.
pub const USER_IMAGE_LIMIT: u64 = 0x80_0000;

/// Size of the window a user image must fit in (6 MiB).
pub const USER_IMAGE_WINDOW: u64 = USER_IMAGE_LIMIT - USER_IMAGE_BASE;

/// [`USER_IMAGE_WINDOW`] in pages.
pub const USER_IMAGE_WINDOW_PAGES: u64 = USER_IMAGE_WINDOW / PAGE_SIZE;

/// The window must be page-aligned and non-empty: it is reserved one frame at
/// a time, and a partial frame at either end would be a frame the reservation
/// claims but no image ever uses.
const _: () = assert!(
    USER_IMAGE_BASE % PAGE_SIZE == 0
        && USER_IMAGE_LIMIT % PAGE_SIZE == 0
        && USER_IMAGE_LIMIT > USER_IMAGE_BASE
);

/// True when the physical run `[start, start + pages * PAGE_SIZE)` intersects
/// the user image's virtual window.
///
/// This is the invariant behind [`USER_IMAGE_WINDOW`], stated once so the
/// allocator, the loader and the audit all ask the same question:
///
/// the kernel is identity-mapped *and* it runs on the current process's page
/// table (see `address_space::AddressSpace::new_user` — `jump_user` loads that
/// CR3 while still fetching kernel text, and every syscall, exception and
/// interrupt is taken through it). So a physical frame doubles as a virtual
/// address. Whatever is placed at physical `0x40_0000` is also what the kernel
/// reaches through *virtual* `0x40_0000` while a process is current — and
/// virtual `0x40_0000` is a user image's text page.
///
/// Handing a frame inside that window to anything else therefore silently
/// retargets the image's own pages. A user stack was the case that broke:
/// `mm::stack::UserStack` maps its frames identity, so a 1 MiB run that
/// happened to span `0x40_0000` overwrote the text mapping with the stack's
/// own `RW-` one, and every process died on its first instruction fetch with
/// `ERR=0x15` (present, user, instruction fetch). The same applies to a page
/// table or a heap block, so this is enforced in the allocator rather than at
/// each caller.
pub const fn overlaps_user_window(start: u64, pages: u64) -> bool {
    let end = start + pages * PAGE_SIZE;
    start < USER_IMAGE_LIMIT && USER_IMAGE_BASE < end
}
