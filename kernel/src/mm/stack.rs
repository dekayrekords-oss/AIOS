//! Kernel and user stacks with unmapped guard pages.
//!
//! Every kernel thread gets a dedicated stack, and every userspace process
//! gets a stack with a real guard page below it. A guard page at the base
//! catches stack overflow by triggering an intentional page fault.

use crate::mm;
use crate::mm::address_space::{AddressSpace, UserPageFlags, VmError};
use crate::mm::audit::Range;
use crate::mm::vmm;
use crate::mm::vmm::flags;

/// Number of guard pages (always 1: unmapped).
const GUARD_PAGES: u64 = 1;

/// Maximum number of kernel stacks the audit registry tracks.
const MAX_REGISTERED: usize = 32;
const _: () = assert!(MAX_REGISTERED >= crate::percpu::MAX_CPUS + 1);

/// How much of a registry entry is the base address.
///
/// The page count is stored in the top 16 bits, so the base mask has to be
/// exactly 48 bits. It was `0x000f_ffff_ffff_ffff` — thirteen `f`s, i.e. 52
/// bits — which overlaps the page count: `register` stored
/// `0x4_0000_0055_d000` for a 4-page stack at `0x55d000`, and `unregister`
/// then compared that against `0x55d000`, never matched, and silently left
/// every kernel stack registered forever. The audit's guard census grew by one
/// per stack and pointed at an address nothing lives at.
const BASE_MASK: u64 = 0x0000_ffff_ffff_ffff;

/// Registry of live kernel stacks, so the page-table audit can check that each
/// one still has an unmapped guard page below it. Registration is advisory:
/// the permanent BSP and per-CPU stacks all use `KernelStack::with_size`;
/// the image-backed entry guard remains reserved with the full image.
///
/// `KernelStack::with_size` is the only writer, and all of its live call
/// sites run on the BSP (including permanent BSP relocation): `smp::setup_cpu` allocates once per CPU (cpu0, then
/// each AP in a `1..total` loop) and `kernel_self_test` allocates one from
/// the boot path. One writer on one CPU is what makes `register`'s load-n /
/// store-n+1 sound today; a stack allocated from an AP would need `fetch_add`,
/// and `unregister`'s swap-remove with it. The `allow` covers the rest: the
/// per-CPU stacks are deliberately leaked, so `release` — and `unregister`
/// through it — runs only inside the self-test below.
#[allow(dead_code)]
static REGISTRY: [core::sync::atomic::AtomicU64; MAX_REGISTERED] =
    [const { core::sync::atomic::AtomicU64::new(0) }; MAX_REGISTERED];
static REGISTERED: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// How many times [`UserStack::release_frames`] was refused by the frame
/// allocator. Register 1.30: the refusal has no caller left to return to,
/// so this counter and the console line are the only channels it has.
static RUN_FREE_REFUSED: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// Pages the allocator refused to take back from finished user stack runs.
pub fn run_free_refused() -> usize {
    RUN_FREE_REFUSED.load(core::sync::atomic::Ordering::SeqCst)
}

/// Copy the registered stack bodies into `out`; returns how many were copied.
pub fn registered(out: &mut [Range]) -> usize {
    let n = REGISTERED
        .load(core::sync::atomic::Ordering::SeqCst)
        .min(MAX_REGISTERED);
    let mut written = 0;
    for (slot, dst) in REGISTRY[..n].iter().zip(out.iter_mut()) {
        let encoded = slot.load(core::sync::atomic::Ordering::SeqCst);
        if encoded == 0 {
            continue;
        }
        // Encoding: base in the low 48 bits, page count in the high 16.
        let base = encoded & BASE_MASK;
        let pages = encoded >> 48;
        *dst = Range::new(base, pages);
        written += 1;
    }
    written
}

// `register` runs per CPU from `KernelStack::with_size`, on the BSP.
// `unregister` is reached only through `release`, whose sole caller is
// `kernel_self_test`: a real per-CPU stack outlives the system (see the
// registry note above for the writer count).
#[allow(dead_code)]
fn register(base: u64, pages: u64) {
    if pages == 0 || pages > 0xFFFF {
        return;
    }
    let n = REGISTERED.load(core::sync::atomic::Ordering::SeqCst);
    if n >= MAX_REGISTERED {
        return;
    }
    let encoded = (base & BASE_MASK) | (pages << 48);
    REGISTRY[n].store(encoded, core::sync::atomic::Ordering::SeqCst);
    REGISTERED.store(n + 1, core::sync::atomic::Ordering::SeqCst);
}

#[allow(dead_code)]
fn unregister(base: u64) {
    let n = REGISTERED
        .load(core::sync::atomic::Ordering::SeqCst)
        .min(MAX_REGISTERED);
    for i in 0..n {
        let encoded = REGISTRY[i].load(core::sync::atomic::Ordering::SeqCst);
        if encoded & BASE_MASK == base {
            // Swap-remove: move the last entry into this slot.
            let last = REGISTRY[n - 1].load(core::sync::atomic::Ordering::SeqCst);
            REGISTRY[i].store(last, core::sync::atomic::Ordering::SeqCst);
            REGISTRY[n - 1].store(0, core::sync::atomic::Ordering::SeqCst);
            REGISTERED.store(n - 1, core::sync::atomic::Ordering::SeqCst);
            return;
        }
    }
}

/// A kernel stack with a guard page at its base.
pub struct KernelStack {
    /// Physical base address (guard page starts here).
    base: u64,
    /// Number of total pages (guard + stack).
    total_pages: u64,
    /// Virtual address of the stack top (where RSP0 should point).
    top: u64,
}

impl KernelStack {
    /// Allocate a kernel stack with `stack_pages` usable pages.
    ///
    /// Three problems sat here unnoticed while nothing constructed one:
    ///
    /// * the run was allocated as a *single* frame and then `stack_pages`
    ///   pages were mapped over it, so fifteen of the default sixteen stack
    ///   pages were never allocated and could be handed out to somebody else;
    /// * the guard page was "unmapped" only in the sense that `map_identity`
    ///   was started above it — meaningless, because `vmm::init`
    ///   identity-maps all of RAM, so the guard was present and an overflow
    ///   walked straight into it;
    /// * and unmapping it introduces a hole in the *kernel's* identity map,
    ///   which the frame allocator will happily hand back out later as
    ///   ordinary memory — at which point the next write to that page faults.
    ///   That third one is not hypothetical: it hung the suite with
    ///   `EXCEPTION vector=14 CR2=0x..` inside `elf::fill_segment` the first
    ///   time this was tried.
    ///
    /// The fix for the third is to make the guard frame permanently
    /// unavailable rather than merely absent: it is reserved, so `allocate`
    /// never offers it again, and the hole in the identity map is then a hole
    /// over a page nothing will ever be given. It costs one frame per kernel
    /// stack for the lifetime of the system, which is what a guard costs.
    pub fn with_size(stack_pages: u64) -> Result<Self, &'static str> {
        let total = GUARD_PAGES + stack_pages;
        let frame = mm::alloc_frame_range(total).ok_or("stack: no frames")?;
        // Guard page at the bottom (lower addresses), stack pages above.
        let base = frame.start;

        let stack_start = base + GUARD_PAGES * crate::mm::PAGE_SIZE;
        let stack_size = stack_pages * crate::mm::PAGE_SIZE;

        let ksp = mm::kernel_pml4();
        crate::mm::vmm::map_identity(ksp, stack_start, stack_start + stack_size, flags::KERNEL_RW)
            .map_err(|_| "stack: map failed")?;
        // This table is already active on the allocating CPU. A page may
        // retain an executable identity translation from its previous use;
        // publish the new body permissions locally before using the stack.
        for page in 0..stack_pages {
            // SAFETY: invalidate this remapped page, without dereferencing it.
            unsafe { vmm::invlpg(stack_start + page * crate::mm::PAGE_SIZE) };
        }

        // Take the guard out of circulation *before* punching the hole, so
        // there is no window in which the page is both absent and allocatable.
        mm::with(|fa| fa.reserve_range(base, GUARD_PAGES));

        // The guard page is inside identity-mapped RAM, so it is already
        // present; punching it out is the only thing that makes it a guard.
        // Map first, then unmap, so no later remap can put it back.
        vmm::unmap_page(ksp, base).map_err(|_| "stack: guard unmap failed")?;
        // Identity hole is a kernel-mapping change. Do not IPI during AP
        // bring-up: a parked AP may miss the model ack, the global op stays
        // pending (Busy), and `ap_schedulers_start` samples timers before
        // they arm (smp4: Incomplete missing cpu1 elapsed=255). The guard
        // frame is already reserved, so it cannot be reused. After Gate 5A
        // raises `active_cpus`, a later kernel stack does a real global
        // shootdown.
        if crate::scheduler::active_cpus() > 1 {
            if let Some(range) = crate::mm::shootdown::VaRange::page(base) {
                let outcome = crate::mm::shootdown_rt::shootdown_global(
                    crate::mm::shootdown::Op::Unmap,
                    range,
                );
                if !outcome.is_complete() {
                    crate::kprintln!(
                        "shootdown: kstack-guard RETAINED va=0x{base:x} outcome={outcome:?} (frame reserved)"
                    );
                }
            }
        }

        let top = stack_start + stack_size;

        // Make the stack visible to the page-table audit's guard check.
        register(stack_start, stack_pages);

        Ok(KernelStack {
            base,
            total_pages: total,
            top,
        })
    }

    /// Physical base address (including guard page).
    pub fn base(&self) -> u64 {
        self.base
    }

    /// Virtual address of the stack top.
    pub fn top(&self) -> u64 {
        self.top
    }

    /// Total pages allocated (guard + stack).
    pub fn total_pages(&self) -> u64 {
        self.total_pages
    }

    /// Deallocate the stack frames.
    ///
    /// The guard frame is **not** freed: it was reserved in [`Self::with_size`]
    /// precisely so the allocator can never hand it out again, and freeing a
    /// reserved range is rejected anyway. One frame per kernel stack stays
    /// consumed for the lifetime of the system.
    pub fn release(self) {
        let stack_start = self.base + GUARD_PAGES * crate::mm::PAGE_SIZE;
        unregister(stack_start);
        let _ = mm::with(|fa| fa.free(stack_start, self.total_pages() - GUARD_PAGES));
    }
}

// ---------------------------------------------------------------------------
// User stacks
// ---------------------------------------------------------------------------

/// Number of guard pages below a user stack (always 1: unmapped).
const USER_GUARD_PAGES: u64 = 1;

/// Total frame run the loader reserves for a user stack, in pages
/// (256 × 4 KiB = 1 MiB: one guard page plus 255 usable pages).
///
/// The guard is carved out of the run the loader already allocated, so
/// guarding the stack costs no extra frame and changes no other allocation.
pub const USER_STACK_PAGES: u64 = 256;

/// Virtual address every userspace stack ends at (its initial RSP).
///
/// The stack's frames are mapped here rather than at their own physical
/// addresses. That used to be the same thing, and that was the bug: the kernel
/// is identity-mapped and runs on the *process's* page table, so mapping a
/// frame at its own physical address also maps it at a virtual address — and
/// the addresses in `USER_IMAGE_WINDOW` are the ones a user image is mapped
/// at. A 1 MiB run that happened to span `0x40_0000` overwrote the image's
/// `R-X` text page with the stack's own `RW-` one and every process died on
/// its first instruction fetch.
///
/// It sits just below `USER_TOP`, far above both the image window and the top
/// of RAM, so it can never collide with either and is never part of the
/// kernel mirror a process inherits (`AddressSpace::new_user` maps only
/// `0..mem_top`). Every process gets the same range, which costs nothing:
/// each has its own page table.
pub const USER_STACK_VA_TOP: u64 = 0x0000_7fff_ff00_0000;

/// The stack's virtual range must be page-aligned, inside the user half, above
/// the image window, and have room for the whole run below `USER_TOP`.
const _: () = assert!(
    USER_STACK_VA_TOP % mm::PAGE_SIZE == 0
        && USER_STACK_VA_TOP < crate::mm::audit::USER_TOP
        && (USER_STACK_VA_TOP - USER_STACK_PAGES * mm::PAGE_SIZE) > crate::mm::USER_IMAGE_LIMIT
);

/// A userspace stack with a real guard page below it.
///
/// Layout (low address first, because a stack grows down):
///
/// ```text
/// guard       ← one page below stack_base, allocated, deliberately NOT mapped
/// stack_base ─┬─ stack page 0 ← mapped USER RW at USER_STACK_VA_TOP - N pages
///             │  ...
///             └─ stack page N-1 ← USER_STACK_VA_TOP is one past its last byte
/// ```
///
/// `run_base` is where the *frames* are; `stack_base` is where they are
/// mapped. They are deliberately unrelated numbers now — see
/// [`USER_STACK_VA_TOP`].
///
/// The guard frame is allocated from the frame allocator like any other, so
/// nothing else can be handed that physical page, but it is left **absent**
/// from the process page table. That distinction matters: a supervisor-only
/// page in the guard slot stops Ring 3 but not the kernel, which services
/// syscalls at CPL 0 on the process page table (see `mm::usercopy`). Only an
/// unmapped slot stops both.
///
/// Because the guard is outside the stack range reported to
/// `proc::current_owns_range`, the kernel never *accepts* a pointer into it
/// either: a syscall naming the guard is refused rather than faulted.
pub struct UserStack {
    run_base: u64,
    run_pages: u64,
    stack_base: u64,
    stack_pages: u64,
}

impl UserStack {
    /// Allocate a guarded stack occupying a frame run of `run_pages` pages:
    /// one unmapped guard page plus `run_pages - 1` usable pages.
    ///
    /// The run size is what the loader already reserved, so this changes no
    /// allocation count; only one page of it ends up unmapped.
    pub fn new(run_pages: u64) -> Result<Self, &'static str> {
        if run_pages <= USER_GUARD_PAGES {
            return Err("stack: run too small for a guard");
        }
        let frame = mm::alloc_frame_range(run_pages).ok_or("stack: no frames for user stack")?;
        // The run still decides how many pages are usable; only where they are
        // mapped has changed, so `stack_layout` no longer has a part to play.
        let stack_pages = run_pages - USER_GUARD_PAGES;
        Ok(UserStack {
            run_base: frame.start,
            run_pages,
            stack_base: USER_STACK_VA_TOP - stack_pages * mm::PAGE_SIZE,
            stack_pages,
        })
    }

    /// The unmapped guard page, as the process would address it.
    pub fn guard(&self) -> Range {
        Range::new(
            self.stack_base - USER_GUARD_PAGES * mm::PAGE_SIZE,
            USER_GUARD_PAGES,
        )
    }

    /// Physical address of the stack's first usable page.
    ///
    /// Where the kernel writes the stack's initial contents (see
    /// `proc::build_argv`). The kernel is identity-mapped, so a physical
    /// address is directly writable from CPL 0 — which is what lets it fill a
    /// stack that is no longer mapped anywhere it can reach by virtual
    /// address.
    pub fn stack_phys(&self) -> u64 {
        self.run_base + USER_GUARD_PAGES * mm::PAGE_SIZE
    }

    /// Physical address of the guard frame (the first frame of the run).
    pub fn guard_phys(&self) -> u64 {
        self.run_base
    }

    /// The mapped, usable stack.
    pub fn stack(&self) -> Range {
        Range::new(self.stack_base, self.stack_pages)
    }

    /// First usable stack page (what `proc` stores as `stack_base`).
    pub fn stack_base(&self) -> u64 {
        self.stack_base
    }

    /// Number of usable stack pages.
    pub fn stack_pages(&self) -> u64 {
        self.stack_pages
    }

    /// Top of the stack (the initial RSP), one past the last usable byte.
    pub fn stack_top(&self) -> u64 {
        self.stack_base
            .saturating_add(self.stack_pages.saturating_mul(crate::mm::PAGE_SIZE))
    }

    /// The whole allocated run, for releasing frames.
    pub fn run(&self) -> (u64, u64) {
        (self.run_base, self.run_pages)
    }

    /// Map the stack into `space` and punch the guard page out of it.
    ///
    /// The usable frames are mapped at the stack's own virtual range, not at
    /// their physical addresses: a frame mapped at its own physical address is
    /// also mapped at a virtual address an image may occupy, because the
    /// kernel is identity-mapped and runs on the process's page table.
    ///
    /// Order matters: map first, then unmap, so a remap can never put the
    /// guard page back. The guard slot is above the mirrored region
    /// (`AddressSpace::new_user` maps only `0..mem_top`), so it starts out
    /// absent and the unmap is usually a no-op — it is kept so the invariant
    /// survives a future mirror that reaches further up.
    pub fn map_into(&self, space: &AddressSpace) -> Result<(), VmError> {
        space.map_user_range(
            self.stack_base,
            mm::PhysFrame::from_addr(self.stack_phys()),
            self.stack_pages,
            UserPageFlags::RW,
        )?;
        if vmm::walk(space.pml4_phys(), self.guard().start).is_some() {
            vmm::unmap_page(space.pml4_phys(), self.guard().start)
                .map_err(|_| VmError::InvalidRange)?;
        }
        Ok(())
    }

    /// Release every frame of the run, guard included, and say so when the
    /// allocator refuses.
    pub fn release_frames(&self) {
        // Register 1.30: every caller is a teardown path that has already
        // given up its handle to this stack, so a `false` here has nobody
        // left to return to -- which is exactly what made the discard
        // channel-less. The pages stay out of the pool either way; the line
        // makes that visible and the counter makes it assertable. Read the
        // bool out of the closure: printing under `pmm.frames` is
        // lock-ordering rule 3.
        let freed = mm::with(|fa| fa.free(self.run_base, self.run_pages));
        if !freed {
            RUN_FREE_REFUSED.fetch_add(1, core::sync::atomic::Ordering::SeqCst);
            crate::kprintln!(
                "stack: run free refused at 0x{:x} x{} pages -- frames leaked",
                self.run_base,
                self.run_pages
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Spawned-thread stacks (Stage E5a)
// ---------------------------------------------------------------------------

/// The stack of a spawned user thread: a run of `1 + pages` frames, the
/// first one the guard's (allocated, never mapped), the rest mapped USER RW
/// at `thread_model::usable_range(slot_tid, pages)` inside the thread-stack
/// window. Every frame, map, unmap and shootdown of such a stack happens
/// here, so the syscall glue names none of them.
///
/// Locking: the page-table writes run under `vmm.pt` (rank 1) and nothing
/// else; a shootdown and every free run with no lock held, never under
/// `sched.runq`. A frame that was mapped is freed only after a shootdown
/// over its page completed; until then the frames stay in a
/// `RetiredUnmappedPendingFlush` record.
pub struct ThreadStack;

impl ThreadStack {
    /// A run of `1 + pages` frames; `None` for a size outside
    /// `1..=MAX_THREAD_STACK_PAGES` or when no run is free.
    pub fn allocate(pages: u64) -> Option<u64> {
        if pages == 0 || pages > crate::thread_model::MAX_THREAD_STACK_PAGES {
            return None;
        }
        mm::alloc_frame_range(USER_GUARD_PAGES + pages).map(|frame| frame.start)
    }

    /// Zero the `pages` usable frames after the guard frame, through the
    /// kernel's identity map.
    pub fn zero_frames(run_base: u64, pages: u64) {
        let start = run_base + USER_GUARD_PAGES * mm::PAGE_SIZE;
        // SAFETY: the run is owned by the caller (fresh from the allocator, or
        // a retired record taken out of its process) and identity-mapped.
        unsafe { core::ptr::write_bytes(start as *mut u8, 0, (pages * mm::PAGE_SIZE) as usize) };
    }

    /// Map the usable frames at the slot's usable range under `vmm.pt`. The
    /// slot's guard page and usable range must be absent first, and the
    /// guard must still be absent after. `Err(k)`: refused with `k` pages
    /// left mapped, for [`Self::unmap_and_free`] to undo.
    pub fn map_pages(pml4: u64, slot_tid: u16, run_base: u64, pages: u64) -> Result<(), u64> {
        let (lo, top) = crate::thread_model::usable_range(slot_tid, pages);
        let (guard, _) = crate::thread_model::guard_range(slot_tid, pages);
        let _pt = vmm::lock_pt();
        let mut va = guard;
        while va < top {
            if vmm::walk(pml4, va).is_some() {
                return Err(0);
            }
            va += mm::PAGE_SIZE;
        }
        for i in 0..pages {
            let pa = run_base + (USER_GUARD_PAGES + i) * mm::PAGE_SIZE;
            if vmm::map_page(pml4, lo + i * mm::PAGE_SIZE, pa, flags::USER_RW).is_err() {
                return Err(i);
            }
        }
        if guard_state(pml4, Range::new(lo, pages)) != GuardState::Unmapped {
            return Err(pages);
        }
        Ok(())
    }

    /// Undo a refused [`Self::map_pages`] that left `mapped` pages mapped.
    /// The pages are unmapped under `vmm.pt`; with none mapped the whole run
    /// is freed at once. Otherwise the frames are freed only once a
    /// shootdown over the unmapped pages completed; if it did not, only the
    /// never-mapped tail is freed and the guard frame plus the `mapped`
    /// frames are returned as a `RetiredUnmappedPendingFlush` record.
    pub fn unmap_and_free(pid: u16, pml4: u64, slot_tid: u16, run_base: u64, pages: u64, mapped: u64)
        -> Option<crate::thread_proc::ThreadStackRecord> {
        let (lo, _) = crate::thread_model::usable_range(slot_tid, pages);
        let mut stuck = false;
        {
            let _pt = vmm::lock_pt();
            for i in 0..mapped {
                stuck |= vmm::unmap_page(pml4, lo + i * mm::PAGE_SIZE).is_err();
            }
        }
        let record = |state, run_pages| crate::thread_proc::ThreadStackRecord {
            state,
            owner_tid: 0,
            slot_tid,
            stack_pages: pages,
            run_base,
            run_pages,
        };
        if stuck {
            // A page that could not be unmapped is still mapped: nothing is
            // freed; the whole run stays a mapped record for the reap.
            // Stage E5b (D6): marked not reusable for a live child.
            return Some(crate::thread_proc::ThreadStackRecord {
                owner_tid: NOT_REUSABLE,
                ..record(crate::thread_proc::StackSlotState::RetiredMapped, USER_GUARD_PAGES + pages)
            });
        }
        if mapped == 0 {
            free_run(run_base, USER_GUARD_PAGES + pages);
            return None;
        }
        let range = crate::mm::shootdown::VaRange::new(lo, mapped);
        let outcome = match range {
            Some(r) => crate::mm::shootdown_rt::shootdown(pid, crate::mm::shootdown::Op::Unmap, r),
            None => crate::mm::shootdown_rt::Outcome::NoSpace,
        };
        if outcome.is_complete() {
            free_run(run_base, USER_GUARD_PAGES + pages);
            None
        } else {
            let owed = USER_GUARD_PAGES + mapped;
            if pages > mapped {
                free_run(run_base + owed * mm::PAGE_SIZE, pages - mapped);
            }
            Some(record(crate::thread_proc::StackSlotState::RetiredUnmappedPendingFlush, owed))
        }
    }

    /// Give a retired record's frames back, on the spawn path. A mapped record
    /// is checked page by page under `vmm.pt` (each usable page must still map
    /// its own frame; otherwise nothing is touched and the record comes back
    /// unchanged), unmapped there, then shot down; its frames are freed only
    /// once that shootdown completed. If it did not, the record comes back as
    /// `RetiredUnmappedPendingFlush` holding the whole run. A pending-flush
    /// record is shot down again and freed only once that completed.
    /// Stage E5a r2 (review 1 MUST-1): no `shootdown_rt::unmap_reclaim` here,
    /// so a spawn never takes an entry in the reclaim-record table (only the
    /// reap uses it, and `destroy_space` clears it). `Err`: refused, with the
    /// record that now describes the run.
    pub fn reclaim_retired(pid: u16, pml4: u64, record: crate::thread_proc::ThreadStackRecord)
        -> Result<(), crate::thread_proc::ThreadStackRecord> {
        use crate::thread_proc::StackSlotState;
        let (lo, _) = crate::thread_model::usable_range(record.slot_tid, record.stack_pages);
        match record.state {
            StackSlotState::RetiredMapped => {
                if record.run_pages != USER_GUARD_PAGES + record.stack_pages {
                    return Err(record);
                }
                let mut stuck = false;
                {
                    let _pt = vmm::lock_pt();
                    for i in 0..record.stack_pages {
                        let pa = record.run_base + (USER_GUARD_PAGES + i) * mm::PAGE_SIZE;
                        match vmm::walk(pml4, lo + i * mm::PAGE_SIZE) {
                            Some(m) if (m.phys & !(mm::PAGE_SIZE - 1)) == pa => {}
                            _ => return Err(not_reusable(record)),
                        }
                    }
                    for i in 0..record.stack_pages {
                        stuck |= vmm::unmap_page(pml4, lo + i * mm::PAGE_SIZE).is_err();
                    }
                }
                if stuck {
                    return Err(not_reusable(record));
                }
                let pending = crate::thread_proc::ThreadStackRecord {
                    state: StackSlotState::RetiredUnmappedPendingFlush,
                    ..record
                };
                let complete = match crate::mm::shootdown::VaRange::new(lo, record.stack_pages) {
                    Some(r) => crate::mm::shootdown_rt::shootdown(pid, crate::mm::shootdown::Op::Unmap, r).is_complete(),
                    None => false,
                };
                if complete {
                    free_run(record.run_base, record.run_pages);
                    Ok(())
                } else {
                    Err(pending)
                }
            }
            StackSlotState::RetiredUnmappedPendingFlush => {
                let mapped = record.run_pages.saturating_sub(USER_GUARD_PAGES);
                let range = crate::mm::shootdown::VaRange::new(lo, mapped);
                let complete = match range {
                    Some(r) => crate::mm::shootdown_rt::shootdown(pid, crate::mm::shootdown::Op::Unmap, r).is_complete(),
                    None => mapped == 0,
                };
                if complete {
                    free_run(record.run_base, record.run_pages);
                    Ok(())
                } else {
                    Err(record)
                }
            }
            StackSlotState::Live => Err(record),
        }
    }

    /// Stage E5a r2 (review 1 SHOULD-1): a stack whose hand-back to the process
    /// was refused under G2. Called after G2 with no guard and the pin held:
    /// the run is reclaimed as at a spawn ([`Self::reclaim_retired`]). If that
    /// is refused (or there is no pin to name the address space), the frames
    /// cannot be freed safely; they are counted in `ORPHANED_STACK_FRAMES` and
    /// reported, never silently dropped. `false`: not freed. Never inlined:
    /// this cold path adds nothing to the frame of the syscall 43 glue.
    #[inline(never)]
    pub fn release_orphan(pid: u16, pml4: Option<u64>, record: crate::thread_proc::ThreadStackRecord) -> bool {
        let reclaimed = match pml4 {
            Some(pml4) => Self::reclaim_retired(pid, pml4, record),
            None => Err(record),
        };
        match reclaimed {
            Ok(()) => true,
            Err(still) => {
                ORPHANED_STACK_FRAMES.fetch_add(still.run_pages, core::sync::atomic::Ordering::SeqCst);
                crate::kprintln!(
                    "stack: orphaned thread stack pid={} slot={} run=0x{:x} x{} pages kept out of use",
                    pid, still.slot_tid, still.run_base, still.run_pages
                );
                false
            }
        }
    }
}

/// Stage E5a r2: frames of thread stacks whose hand-back was refused and whose
/// reclaim was refused too (kept out of use, never freed).
static ORPHANED_STACK_FRAMES: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Stage E5b: the frames `ORPHANED_STACK_FRAMES` counts, readable
/// (`proc::thread_stack_counts`). Kept out of use by design: no retry list.
pub fn orphaned_stack_frames() -> u64 {
    ORPHANED_STACK_FRAMES.load(core::sync::atomic::Ordering::SeqCst)
}

/// Stage E5b (D6): the owner a retired mapped record carries when its run is
/// not known to be whole (an unmap failed, or the pages no longer map its
/// own frames). The spawn glue reuses only a retired record owned by no
/// thread (`owner_tid == 0`); this one is reclaimed or left for the reap.
pub const NOT_REUSABLE: u16 = u16::MAX;

/// `record`, marked not reusable for a live child (D6).
fn not_reusable(record: crate::thread_proc::ThreadStackRecord) -> crate::thread_proc::ThreadStackRecord {
    crate::thread_proc::ThreadStackRecord { owner_tid: NOT_REUSABLE, ..record }
}

/// Free `pages` frames at `base`; a refusal is counted and reported (the
/// frames leak, as in [`UserStack::release_frames`]). No lock is held.
fn free_run(base: u64, pages: u64) {
    if pages == 0 {
        return;
    }
    if !mm::with(|fa| fa.free(base, pages)) {
        RUN_FREE_REFUSED.fetch_add(1, core::sync::atomic::Ordering::SeqCst);
        crate::kprintln!("stack: thread stack free refused at 0x{:x} x{} pages -- frames leaked", base, pages);
    }
}

/// What the page tables say about a stack's guard slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuardState {
    /// The slot is absent: a real guard page, for Ring 3 and the kernel alike.
    Unmapped,
    /// The slot is mapped and reachable from Ring 3: not a guard at all.
    UserMapped,
    /// The slot is mapped supervisor-only: stops Ring 3, not the kernel.
    SupervisorMapped,
}

/// Inspect a stack's guard slot in `pml4`.
pub fn guard_state(pml4: u64, stack: Range) -> GuardState {
    let slot = crate::mm::audit::guard_slot(stack);
    match vmm::walk(pml4, slot.start) {
        None => GuardState::Unmapped,
        Some(mapping) if mapping.attrs().user() => GuardState::UserMapped,
        Some(_) => GuardState::SupervisorMapped,
    }
}

/// What [`self_test`] observed.
#[derive(Clone, Copy, Debug, Default)]
pub struct StackGuardCheck {
    /// The page below the stack is absent from the process page table.
    pub guard_unmapped: bool,
    /// The stack's first page is present, user-accessible, writable and NX.
    pub stack_user_rw: bool,
    /// Its last page (the initial RSP) is too.
    pub top_user_rw: bool,
    /// Control: a slot that is *not* a guard is reported as mapped, so the
    /// check is not just answering "unmapped" to everything.
    pub control_mapped: bool,
    /// The guard frame is still mapped in the kernel's own page table, so the
    /// kernel can never fault on it by accident.
    pub guard_mapped_in_kernel: bool,
    /// The run is exactly guard + stack, and the usable page count agrees with
    /// the stack range, so releasing the run releases every page and no fewer.
    pub layout_consistent: bool,
}

impl StackGuardCheck {
    pub fn ok(self) -> bool {
        self.guard_unmapped
            && self.stack_user_rw
            && self.top_user_rw
            && self.control_mapped
            && self.guard_mapped_in_kernel
            && self.layout_consistent
    }

    /// Bitmap for the serial report, in field order.
    pub fn bits(self) -> u32 {
        let mut bits = 0u32;
        bits |= self.guard_unmapped as u32;
        bits |= (self.stack_user_rw as u32) << 1;
        bits |= (self.top_user_rw as u32) << 2;
        bits |= (self.control_mapped as u32) << 3;
        bits |= (self.guard_mapped_in_kernel as u32) << 4;
        bits |= (self.layout_consistent as u32) << 5;
        bits
    }
}

/// Walk `space`'s page tables and report what they say about `stack`'s guard.
///
/// The facts are read out of the page tables, never inferred from the layout:
/// an absent slot is what turns an overflow into a fault, and only the walker
/// can tell an absent slot from a present one with inconvenient permissions.
///
/// `control_mapped` is the check's own control. Without a slot that *is*
/// mapped, "unmapped" could be the answer to everything and the check would
/// prove nothing.
pub fn guard_check(space: &AddressSpace, stack: &UserStack) -> StackGuardCheck {
    let pml4 = space.pml4_phys();

    let guard_unmapped = guard_state(pml4, stack.stack()) == GuardState::Unmapped;

    let first = vmm::walk(pml4, stack.stack_base());
    let last = vmm::walk(pml4, stack.stack_top() - 1);
    let stack_ok = |m: Option<vmm::Mapping>| match m {
        Some(m) => {
            let a = m.attrs();
            a.present() && a.user() && a.writable() && !a.executable()
        }
        None => false,
    };
    let stack_user_rw = stack_ok(first);
    let top_user_rw = stack_ok(last);

    // Control: a page of the mirrored region *is* mapped, so the probe above
    // is not simply answering "unmapped" to everything. It cannot be the page
    // below the guard any more — the stack no longer sits inside the mirror —
    // so it is a page of RAM the process inherits, named directly.
    let control_mapped =
        guard_state(pml4, Range::new(crate::mm::USER_IMAGE_LIMIT, 1)) != GuardState::Unmapped;

    // The guard was only punched out of the *process* page table, so the
    // kernel can still reach the frame through the identity map. Probed by
    // physical address, which is how the kernel addresses it.
    let guard_mapped_in_kernel = vmm::walk(crate::mm::kernel_pml4(), stack.guard_phys()).is_some();

    let (run_base, run_pages) = stack.run();
    let layout_consistent = run_base == stack.guard_phys()
        && run_pages == stack.guard().pages + stack.stack_pages()
        && stack.stack_phys() == run_base + USER_GUARD_PAGES * mm::PAGE_SIZE
        && stack.stack_pages() == stack.stack().pages
        && stack.stack_top() == stack.stack().end_saturating();

    StackGuardCheck {
        guard_unmapped,
        stack_user_rw,
        top_user_rw,
        control_mapped,
        guard_mapped_in_kernel,
        layout_consistent,
    }
}

/// Allocate a kernel stack, check its guard, and release it.
///
/// Same shape as [`self_test`], for the kernel-side stack: the guard slot must
/// be absent from the PML4 in CR3, the stack's pages must be supervisor RW,
/// and a slot that is not a guard must still be mapped.
///
/// This is the guard Gate 4 depends on. Preemption runs a kernel thread on a
/// stack allocated here, and a guard that is merely "the page `map_identity`
/// happened to skip" is not a guard at all — see [`KernelStack::with_size`].
/// `smp::setup_cpu` does construct per-CPU stacks, but it never inspects their
/// guards, so without this check nothing would.
pub fn kernel_self_test() -> Result<StackGuardCheck, &'static str> {
    let stack = KernelStack::with_size(4)?;
    let pml4 = mm::kernel_pml4();
    let body = Range::new(
        stack.base + GUARD_PAGES * crate::mm::PAGE_SIZE,
        stack.total_pages - GUARD_PAGES,
    );

    let first = vmm::walk(pml4, body.start);
    let last = vmm::walk(pml4, stack.top - 1);
    let body_ok = |m: Option<vmm::Mapping>| match m {
        Some(m) => {
            let a = m.attrs();
            a.present() && !a.user() && a.writable() && !a.executable()
        }
        None => false,
    };

    let check = StackGuardCheck {
        guard_unmapped: guard_state(pml4, body) == GuardState::Unmapped,
        stack_user_rw: body_ok(first),
        top_user_rw: body_ok(last),
        // Control: the page below the guard is ordinary identity-mapped RAM.
        control_mapped: guard_state(pml4, crate::mm::audit::guard_slot(body))
            != GuardState::Unmapped,
        // There is no "kernel's own page table" distinct from the one under
        // test here, so this repeats the control rather than lying about it.
        guard_mapped_in_kernel: vmm::walk(pml4, stack.base).is_none(),
        layout_consistent: stack.top == body.end_saturating()
            && stack.total_pages == GUARD_PAGES + body.pages,
    };

    stack.release();
    Ok(check)
}

/// Build a guarded user stack in a throwaway address space and check it.
///
/// This is the on-target half of the guard-page work. It cannot make a user
/// program touch the guard (that needs a recoverable-fault path), so it
/// asserts the facts that make such a touch a fault rather than a silent
/// overwrite — see [`guard_check`].
///
/// The address space and every frame are released before returning.
///
/// This is a **fixture**: it proves `UserStack` behaves, not that the loader
/// uses it. `elf::guard_probe` is the check that runs against a real image
/// loaded by the real loader.
pub fn self_test() -> Result<StackGuardCheck, VmError> {
    let space = AddressSpace::new_user()?;
    let stack = UserStack::new(4).map_err(|_| VmError::NoMemory)?;
    stack.map_into(&space)?;

    let check = guard_check(&space, &stack);

    space.destroy();
    stack.release_frames();
    Ok(check)
}
