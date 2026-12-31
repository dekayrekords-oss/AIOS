//! Shared memory channels between processes.
//!
//! Provides kernel-managed shared memory regions that can be created by one
//! process and mapped into another's address space. The backing physical
//! frames are reference-counted so they survive as long as any mapping exists.
#![allow(dead_code)]
//!
//! # Design
//!
//! * A [`SharedRegion`] owns a contiguous range of physical frames.
//! * `map_into_cr3(cr3, vaddr)` installs the frames into an address space
//!   (identified by its root PML4 physical address `cr3`) at `vaddr` with
//!   user read+write permissions.
//! * `unmap_cr3(cr3, vaddr)` removes the mapping (TLB flushed per page).
//! * The physical frames are freed only when the last reference is dropped.
//!
//! Process convenience wrappers map through [`crate::proc::pml4_of(pid)`], so
//! a caller can name a target by pid. The address-space-level API is the
//! primitive, so host-tests and the IPC battery can exercise it against a
//! throwaway `AddressSpace` as well.
//!
//! # Locking
//!
//! The registry is guarded by `shm.reg` (class `shm`, rank 0, task context
//! only; see `docs/lock-ordering.md`). Two rules shape every function here:
//!
//! * The guard is **never** held across `shootdown_global`. That wait takes
//!   `sched.shootdown` and spins for remote acknowledgements, and shm is
//!   outermost — holding it there is a hold-time and deadlock hazard (matrix
//!   §6.9). So the PTE edits and the shootdown run between two short guarded
//!   sections, which is also why a mapping is *recorded before* its PTEs
//!   exist: a stale record only ever retains frames, which is the safe
//!   direction for reclaim, while PTEs without a record would let the frames
//!   be reused under a live user mapping.
//! * Nothing prints while the guard is held. `console` is innermost by rank,
//!   so printing under `shm.reg` is legal, but serial output is slow and this
//!   lock names a frame's owner to the reclaim path.
//!
//! A region is present in the table exactly while it is live: retiring it
//! removes it, so there is no "inactive but still listed" state to reason
//! about.
//!
//! Mapping records are also the book of who owns which user virtual address:
//! no two live records name overlapping spans of one address space, which is
//! what makes `unmap_cr3`'s clear-the-span-and-drop-the-record correct. Both
//! halves of that invariant are enforced in `map_into_cr3`, before the
//! reference is taken.
//!
//! Each record also carries a publication state. MAP installs a `Publishing`
//! record before its first PTE write and makes it `Active` only after the last
//! one. UNMAP atomically claims an `Active` or `Retained` record as `Unmapping`;
//! incomplete work returns it to `Retained`, while the caller that removes the
//! record is the only caller that releases its frame reference. This closes
//! both MAP-vs-UNMAP and concurrent-UNMAP-vs-commit races without holding
//! `shm.reg` across page-table walks, waitqueue cancellation, or shootdown
//! waits. Waiter cancellation runs after the last PTE clear but before the
//! record becomes `Retained` or is removed, so it cannot target a reused frame
//! range after a concurrent unmap commits.
//!
//! Raw CR3 operations take a per-root read lease on `shm.aspace_ops`;
//! address-space destruction takes that root's write lease. This extends the
//! same exclusion to standalone `AddressSpace` values, which cannot own a
//! `ProcTable` `AspacePin`, without refusing unrelated processes' mappings.

use crate::lock_src::KernelLock;
use crate::mm::shm_model::{self, ShmProt, USER_SHM_BASE, USER_SHM_LIMIT};
use crate::mm::vmm::{self, flags};
use crate::mm::PAGE_SIZE;
use crate::sync_diag::{DiagSpinLock, DiagSpinLockGuard};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

/// Times `unmap_cr3` refused to free because shootdown was not complete.
static UNMAP_RETAINED: AtomicU64 = AtomicU64::new(0);

/// Maximum number of shared regions in the global table (`M2-1`: raised from 64 to 128).
pub const MAX_SHARED_REGIONS: usize = 128;

/// A unique handle for a shared memory region.
pub type RegionId = u64;

/// Reference count for shared frames.
struct RefCountedFrames {
    phys: u64,
    pages: u64,
    flags: u64,
    refcount: AtomicU32,
}

impl RefCountedFrames {
    fn new(phys: u64, pages: u64, region_flags: u64) -> Self {
        RefCountedFrames {
            phys,
            pages,
            flags: region_flags,
            refcount: AtomicU32::new(1),
        }
    }

    fn is_pinned(&self) -> bool {
        (self.flags & shm_model::SHM_PINNED) != 0
    }

    fn is_huge(&self) -> bool {
        (self.flags & shm_model::SHM_HUGE) != 0
    }

    fn add_ref(&self) {
        self.refcount.fetch_add(1, Ordering::Relaxed);
    }

    /// Returns true if this was the last reference (caller should free).
    fn release(&self) -> bool {
        self.refcount.fetch_sub(1, Ordering::AcqRel) == 1
    }

    fn count(&self) -> u32 {
        self.refcount.load(Ordering::Relaxed)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum MappingState {
    /// MAP has published the record but is still writing PTEs.
    Publishing,
    /// The mapping is fully installed and may be unmapped.
    Active,
    /// One caller owns the PTE-clear/shootdown/commit sequence.
    Unmapping,
    /// A prior unmap retained the record and frame reference for retry.
    Retained,
}

/// The process whose `shm_pages` quota is charged for a region's frames, and
/// the generation that owns the charge.
///
/// The charge used to hang off the creator's *last handle close*, which let a
/// `BestEffort` process loop create → grant → close past its 16 MiB ceiling
/// while the grantee still pinned the frames. It now follows the **frames**:
/// the region carries it, and it is given back only when the frames are
/// actually returned (`retire_frames`), i.e. when the last handle reference
/// and the last mapping are gone. The generation is part of the key because
/// pids are recycled; a stale charge must never be taken off a successor's
/// counter.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ShmCharge {
    pub pid: u16,
    pub generation: u32,
    /// The same frame lifetime also owns a pinned-page charge.
    pub pinned: bool,
}

#[derive(Clone, Copy, Debug)]
struct Mapping {
    cr3: u64,
    vaddr: u64,
    state: MappingState,
}

/// A shared memory region: physical frames reference-counted and optionally
/// mapped into one or more address spaces.
struct SharedRegion {
    id: RegionId,
    owner_pid: u16,
    frames: RefCountedFrames,
    mappings: Vec<Mapping>,
    /// Which process's `shm_pages` counter is charged for these frames, if
    /// any. Set to the creator on `SYS_SHM_CREATE` and released only when the
    /// frames retire, so a grantee's handle keeps the creator's charge alive.
    charge: Option<ShmCharge>,
}

/// Return a retired region's frames and give the charged process its pages
/// back, in that order.
///
/// Both halves run **off** `shm.reg`, exactly like `free_frames`: the counter
/// lives in the process table (`sched.runq`), and the quota must not be
/// credited before the frames are actually back in the pool — otherwise a
/// concurrent create could pass its check on a page that is about to be
/// freed twice.
fn retire_frames(phys: u64, pages: u64, charge: Option<ShmCharge>) -> bool {
    let freed = free_frames(phys, pages);
    // Credit only when the frames really went back to the pool. A refused
    // return leaves them allocated but already out of the region table, so
    // crediting here would let the creator allocate a replacement for memory
    // that is still out. The slot keeps the charge instead (conservative: the
    // frames and the charge leak together rather than the quota lying).
    if freed {
        if let Some(charge) = charge {
            crate::proc::release_shm_charge(charge, pages);
        }
    }
    freed
}

/// Serializes SHM page-table work with destruction of the same CR3 root.
///
/// `AspacePin` closes the process-authorization race, but the raw `cr3`
/// primitives are also public to standalone `AddressSpace` fixtures. Those do
/// not have a `ProcTable` entry, so every raw map/unmap takes a read lease and
/// every destruction takes the write lease. State is per root: tearing down one
/// process must not refuse an unrelated process's map. Multiple unmaps may still
/// overlap (the concurrent-unmap regression depends on it); teardown excludes
/// all of them across preflight, record cleanup, and page-table free.
struct AspaceOpsState {
    cr3: u64,
    readers: usize,
    writer: bool,
    writers_waiting: usize,
}

static ASPACE_OPS: DiagSpinLock<Vec<AspaceOpsState>, KernelLock> =
    DiagSpinLock::new_named("shm.aspace_ops", Vec::new());

fn aspace_ops_index(states: &[AspaceOpsState], cr3: u64) -> Option<usize> {
    states.iter().position(|state| state.cr3 == cr3)
}

fn aspace_ops_slot(states: &mut Vec<AspaceOpsState>, cr3: u64) -> usize {
    if let Some(index) = aspace_ops_index(states, cr3) {
        index
    } else {
        states.push(AspaceOpsState {
            cr3,
            readers: 0,
            writer: false,
            writers_waiting: 0,
        });
        states.len() - 1
    }
}

struct AspaceReadGuard {
    cr3: u64,
}

impl Drop for AspaceReadGuard {
    fn drop(&mut self) {
        let mut states = ASPACE_OPS.lock();
        let index = aspace_ops_index(&states, self.cr3)
            .expect("SHM address-space read lease lost its state");
        let state = &mut states[index];
        state.readers = state
            .readers
            .checked_sub(1)
            .expect("SHM address-space read lease underflow");
        if state.readers == 0 && !state.writer && state.writers_waiting == 0 {
            states.remove(index);
        }
    }
}

#[must_use]
pub(crate) struct AspaceWriteGuard {
    cr3: u64,
}

impl Drop for AspaceWriteGuard {
    fn drop(&mut self) {
        let mut states = ASPACE_OPS.lock();
        let index = aspace_ops_index(&states, self.cr3)
            .expect("SHM address-space write lease lost its state");
        let state = &mut states[index];
        assert!(state.writer, "SHM address-space write lease was not active");
        state.writer = false;
        if state.readers == 0 && state.writers_waiting == 0 {
            states.remove(index);
        }
    }
}

fn acquire_aspace_read(cr3: u64) -> Result<AspaceReadGuard, &'static str> {
    let mut states = ASPACE_OPS.lock();
    let index = aspace_ops_slot(&mut states, cr3);
    let state = &mut states[index];
    if state.writer || state.writers_waiting != 0 {
        return Err("shared: address space teardown in progress");
    }
    state.readers = state
        .readers
        .checked_add(1)
        .ok_or("shared: address space operation table full")?;
    Ok(AspaceReadGuard { cr3 })
}

pub(crate) fn acquire_aspace_write(cr3: u64) -> AspaceWriteGuard {
    let mut states = ASPACE_OPS.lock();
    let mut index = aspace_ops_slot(&mut states, cr3);
    states[index].writers_waiting = states[index].writers_waiting.saturating_add(1);
    loop {
        let state = &mut states[index];
        if !state.writer && state.readers == 0 {
            state.writer = true;
            state.writers_waiting = state.writers_waiting.saturating_sub(1);
            return AspaceWriteGuard { cr3 };
        }
        drop(states);
        core::hint::spin_loop();
        states = ASPACE_OPS.lock();
        index = aspace_ops_index(&states, cr3)
            .expect("waiting SHM address-space write lease lost its state");
    }
}

/// Global shared-memory state.
struct SharedState {
    regions: Vec<SharedRegion>,
    next_id: RegionId,
}

/// Where a `destroy` call ended up, decided under the guard and acted on
/// after it is dropped (freeing frames and printing both stay off the lock).
enum Retire {
    /// A concurrent unmap already held and released the last reference.
    Gone,
    /// Mappings are still outstanding: keep the region and every frame.
    Retained { phys: u64, mappings: usize },
    /// This call dropped the last reference; the frames go back to the PMM.
    Free {
        phys: u64,
        pages: u64,
        charge: Option<ShmCharge>,
    },
    /// The owner reference is gone but another mapping still pins the frames.
    Kept,
}

static SHARED: DiagSpinLock<SharedState, KernelLock> = DiagSpinLock::new_named(
    "shm.reg",
    SharedState {
        regions: Vec::new(),
        next_id: 1,
    },
);

fn lock_shared() -> DiagSpinLockGuard<'static, SharedState, KernelLock> {
    SHARED.lock()
}

fn region_index(s: &SharedState, region_id: RegionId) -> Option<usize> {
    s.regions.iter().position(|r| r.id == region_id)
}

fn mark_mapping_retained(region_id: RegionId, cr3: u64, vaddr: u64) {
    let mut s = lock_shared();
    let Some(i) = region_index(&s, region_id) else {
        return;
    };
    if let Some(mapping) = s.regions[i]
        .mappings
        .iter_mut()
        .find(|mapping| mapping.cr3 == cr3 && mapping.vaddr == vaddr)
    {
        if mapping.state == MappingState::Unmapping {
            mapping.state = MappingState::Retained;
        }
    }
}

fn finish_mapping_publication(
    region_id: RegionId,
    cr3: u64,
    vaddr: u64,
) -> Result<(), &'static str> {
    let mut s = lock_shared();
    let i = region_index(&s, region_id).ok_or("shared: region not found")?;
    let mapping = s.regions[i]
        .mappings
        .iter_mut()
        .find(|mapping| mapping.cr3 == cr3 && mapping.vaddr == vaddr)
        .ok_or("shared: mapping not found")?;
    if mapping.state != MappingState::Publishing {
        return Err("shared: mapping publication state changed");
    }
    mapping.state = MappingState::Active;
    Ok(())
}

/// True when a live record already owns any page of `[vaddr, vaddr + pages)`
/// in the address space rooted at `cr3`.
///
/// The record list is the kernel's only book of who owns which user VA, and
/// `unmap_cr3` clears the whole span its region names — so two records whose
/// spans overlap cannot both be honest. Unmapping either one would remove
/// translations the other still claims, and a second record for one
/// `(cr3, vaddr)` takes a reference the single `retain` + `release` pair in
/// `unmap_cr3` can never hand back: `destroy` then returns `Ok(())` from
/// `Retire::Kept` with the region still listed, still mapped nowhere, its
/// frames pinned for the life of the boot and its slot still counted against
/// `MAX_SHARED_REGIONS`.
fn slot_claimed(s: &SharedState, cr3: u64, vaddr: u64, pages: u64) -> bool {
    let end = vaddr.saturating_add(pages.saturating_mul(PAGE_SIZE));
    s.regions.iter().any(|r| {
        let span = r.frames.pages.saturating_mul(PAGE_SIZE);
        r.mappings.iter().any(|mapping| {
            mapping.cr3 == cr3 && mapping.vaddr < end && vaddr < mapping.vaddr.saturating_add(span)
        })
    })
}

/// Forget every mapping record naming the address space rooted at `cr3`, and
/// return how many were dropped. Called from `AddressSpace::destroy`, the one
/// choke point every teardown path goes through.
///
/// A record is a reference *and* a claim on a range of one space's page
/// tables, so it cannot outlive that space: a stale record left `unmap_cr3`
/// (directly, or through `destroy`) walking a root frame the PMM had already
/// handed to its next tenant, zeroing PTEs in whatever those bytes became. No
/// shootdown is needed here — every translation being forgotten dies with the
/// tables the caller is freeing, and this is the only path that drops a record
/// without clearing a PTE.
///
/// A region whose last mapping dies this way loses that reference too, so it
/// can retire here even though nobody called `destroy`; the owner reference is
/// separate, which is why a region with a live owner survives with its frames
/// still pinned.
pub(crate) fn forget_cr3(cr3: u64) -> usize {
    let mut dropped = 0usize;
    let mut retired: Vec<(RegionId, u64, u64, Option<ShmCharge>)> = Vec::new();
    {
        let mut s = lock_shared();
        let mut i = 0;
        while i < s.regions.len() {
            let before = s.regions[i].mappings.len();
            s.regions[i].mappings.retain(|mapping| mapping.cr3 != cr3);
            let n = before - s.regions[i].mappings.len();
            if n == 0 {
                i += 1;
                continue;
            }
            dropped += n;
            let region = &mut s.regions[i];
            let mut gone = false;
            for _ in 0..n {
                if region.frames.release() {
                    gone = true;
                    break;
                }
            }
            if gone {
                retired.push((
                    region.id,
                    region.frames.phys,
                    region.frames.pages,
                    region.charge,
                ));
                // `remove(i)` shifts everything after it down, so the next
                // region arrives at the same index.
                s.regions.remove(i);
                continue;
            }
            i += 1;
        }
    }
    // Freeing and printing both stay off the guard: `pmm` is rank 2, `console`
    // is innermost, and this runs from whichever task context is destroying
    // the space. The quota credit (`sched.runq`, rank 3) rides with the frame
    // return for the same reason.
    for (id, phys, pages, charge) in retired {
        // Only the frame return can fail here -- the region is already out of
        // the table -- so the success line is gated on it. Printing "retired"
        // unconditionally was the defect: it asserted the frames were back
        // when `free_frames` had just been refused.
        if retire_frames(phys, pages, charge) {
            crate::kprintln!("[SHARED] retired region {id} with its last mapping");
        }
    }
    if dropped > 0 {
        crate::kprintln!("[SHARED] forgot {dropped} mapping(s) of cr3=0x{cr3:x}");
    }
    dropped
}

/// How many live mapping records name the address space rooted at `cr3`.
pub fn mapping_count(cr3: u64) -> usize {
    let s = lock_shared();
    s.regions
        .iter()
        .map(|r| r.mappings.iter().filter(|rec| rec.cr3 == cr3).count())
        .sum()
}

/// Resolve every SHM mapping owned by `cr3` before its page tables are freed.
///
/// A normal unmap retains both its mapping record and frame reference when PTE
/// clearing or the global shootdown does not complete. Address-space teardown
/// must not bypass that retention through [`forget_cr3`]: doing so can return
/// the frames while a stale translation is still live. Retry each mapping
/// through the production completion-gated path instead, and refuse teardown
/// until no record remains.
pub(crate) fn prepare_cr3_for_destroy(cr3: u64) -> Result<(), &'static str> {
    let _aspace_ops = acquire_aspace_write(cr3);
    prepare_cr3_for_destroy_locked(cr3)
}

/// Caller holds the address-space write lease.
pub(crate) fn prepare_cr3_for_destroy_locked(cr3: u64) -> Result<(), &'static str> {
    let mappings: Vec<(RegionId, u64)> = {
        let s = lock_shared();
        s.regions
            .iter()
            .flat_map(|region| {
                region.mappings.iter().filter_map(|mapping| {
                    (mapping.cr3 == cr3).then_some((region.id, mapping.vaddr))
                })
            })
            .collect()
    };

    for (region_id, vaddr) in mappings {
        match unmap_cr3_impl(region_id, cr3, vaddr) {
            Ok(()) => {}
            // Another unmap or region destroy may already have committed the
            // exact record. The final count below distinguishes that benign
            // completion from a record that is genuinely still retained.
            Err("shared: mapping not found") | Err("shared: region not found") => {}
            Err(e) => return Err(e),
        }
    }

    if mapping_count(cr3) == 0 {
        Ok(())
    } else {
        Err("shared: mappings retained during address-space teardown")
    }
}

/// Times [`free_frames`] was refused a return of a retired region's frames.
///
/// Reads 0 for the whole boot except inside
/// `shared.free_refusals_injectable`, which takes the refusal path on purpose
/// and moves it by exactly one. The tally is monotonic and process-global,
/// which is why the zero-assertion case is registered *before* that one.
static FREE_REFUSALS: AtomicU32 = AtomicU32::new(0);
const FREE_REFUSAL_LOG_LIMIT: u32 = 8;

/// Shared-region frame returns the allocator refused so far.
///
/// The accessor a case or a status line reads. A counter with no reader is how
/// the DMA pool's first refusal tally ended up decoration, so this one has a
/// test on both sides: zero before any injection, and non-zero on demand.
pub fn shared_free_refusals() -> u32 {
    FREE_REFUSALS.load(Ordering::Relaxed)
}

/// Return a region's frames to the allocator, reporting a refusal.
///
/// Returns `true` when the frames went back, so a caller can decline to print
/// a retirement that did not happen. Never called with `shm.reg` held: `pmm`
/// is rank 2 and must stay out of this subsystem's hold times.
///
/// `pub(crate)` only so `shared.free_refusals_injectable` can drive the refusal
/// path from inside the crate; nothing outside this module calls it.
pub(crate) fn free_frames(phys: u64, pages: u64) -> bool {
    // The trait method, not the inherent `FrameAlloc::free` shim: that shim is
    // `.is_ok()`, which collapses `OutOfRange` and `DoubleFree` into one
    // `false` and so throws away the distinction `pmm::free_frame`'s doc says
    // matters -- different refusals mean different bugs and different next
    // questions. Naming the class is the point of counting it.
    //
    // A refusal does not return the frames: `FrameAllocator::free` fails before
    // it touches the bitmap. Before this change the answer was discarded with
    // `let _ =` and every caller printed that the region had been retired.
    match crate::mm::with(|fa| {
        <crate::mm::FrameAlloc as crate::mm::FrameAllocator>::free(
            fa,
            crate::mm::PhysFrame::from_addr(phys),
            pages,
        )
    }) {
        Ok(()) => true,
        Err(e) => {
            let n = FREE_REFUSALS.fetch_add(1, Ordering::Relaxed) + 1;
            if n <= FREE_REFUSAL_LOG_LIMIT {
                crate::kprintln!(
                    "shared: could not return region frames phys={:#x} pages={}: {:?} (count={})",
                    phys,
                    pages,
                    e,
                    n
                );
            }
            false
        }
    }
}

/// Create a new shared memory region of `pages` 4KiB pages, zero-initialised.
///
/// Returns the region handle on success. The caller owns the region and
/// must eventually call [`destroy`] to release the backing frames (though
/// unmapping the last mapping also frees them).
pub fn create(pages: u64) -> Result<RegionId, &'static str> {
    create_with_flags_and_headroom(pages, 0, 0)
}

/// Create a shared memory region with explicit `SYS_SHM_CREATE` flags
/// (`SHM_PINNED`, `SHM_HUGE`), checking `SHM_PMM_HEADROOM_PAGES` when `pages`
/// exceeds the legacy 1024-page small-region threshold.
pub fn create_with_flags(pages: u64, region_flags: u64) -> Result<RegionId, &'static str> {
    let headroom = if pages > 1024 {
        shm_model::SHM_PMM_HEADROOM_PAGES
    } else {
        0
    };
    create_with_flags_and_headroom(pages, region_flags, headroom)
}

/// Create a shared memory region with explicit `region_flags` (`SHM_PINNED`,
/// `SHM_HUGE`) while ensuring at least `headroom_pages` remain free in PMM.
pub fn create_with_flags_and_headroom(
    pages: u64,
    region_flags: u64,
    headroom_pages: u64,
) -> Result<RegionId, &'static str> {
    create_with_owner(pages, region_flags, headroom_pages, 0)
}

/// Create a shared memory region attributed to `owner_pid` (`0` = kernel).
pub(crate) fn create_with_owner(
    pages: u64,
    region_flags: u64,
    headroom_pages: u64,
    owner_pid: u16,
) -> Result<RegionId, &'static str> {
    create_with_owner_and_charge(pages, region_flags, headroom_pages, owner_pid, None)
}

/// Create a shared memory region and record which process's SHM quota is
/// charged for its frames (`SYS_SHM_CREATE`).
///
/// The charge is taken by the caller *before* this runs, under the same lock as
/// the quota check, so two CPUs cannot race past the ceiling. It is given back
/// by [`retire_frames`] when the frames leave the pool, not when the creator
/// closes its last handle: a granted handle pins the same frames, and crediting
/// the creator early is exactly the loophole that let one process pin unbounded
/// memory through a helper it granted handles to.
pub(crate) fn create_with_owner_and_charge(
    pages: u64,
    region_flags: u64,
    headroom_pages: u64,
    owner_pid: u16,
    charge: Option<ShmCharge>,
) -> Result<RegionId, &'static str> {
    // The charge is released only on the failure paths that did not leave the
    // frames allocated; `create_with_owner_inner` owns that decision because a
    // refused `free_frames` must not be credited.
    create_with_owner_inner(pages, region_flags, headroom_pages, owner_pid, charge)
}

/// Give a caller-taken charge back when a create never published its region.
fn credit_refused_create(charge: Option<ShmCharge>, pages: u64) {
    if let Some(charge) = charge {
        crate::proc::release_shm_charge(charge, pages);
    }
}

fn create_with_owner_inner(
    pages: u64,
    region_flags: u64,
    headroom_pages: u64,
    owner_pid: u16,
    charge: Option<ShmCharge>,
) -> Result<RegionId, &'static str> {
    if let Err(why) = shm_model::validate_create(pages, region_flags) {
        // No frames were ever taken, so the caller's charge must go back.
        credit_refused_create(charge, pages);
        return Err(why);
    }
    // The headroom is claimed *inside* the allocator's own critical section
    // (`M2-1` SHOULD 1): sampling `free_pages()` here and allocating later was
    // two acquisitions, so concurrent creators could each see enough headroom
    // and jointly eat into it.
    let frame = if (region_flags & shm_model::SHM_HUGE) != 0 {
        crate::mm::alloc_aligned_frame_range_reserving(
            pages,
            shm_model::HUGE_PAGE_SIZE,
            headroom_pages,
        )
        .map_err(|why| match why {
            crate::mm::ReserveRefusal::Headroom => "shared: insufficient PMM headroom",
            crate::mm::ReserveRefusal::NoFrames => "shared: out of contiguous 2 MiB huge memory",
        })
    } else {
        crate::mm::alloc_frame_range_reserving(pages, headroom_pages).map_err(|why| match why {
            crate::mm::ReserveRefusal::Headroom => "shared: insufficient PMM headroom",
            crate::mm::ReserveRefusal::NoFrames => "shared: out of memory",
        })
    };
    let frame = match frame {
        Ok(frame) => frame,
        Err(why) => {
            credit_refused_create(charge, pages);
            return Err(why);
        }
    };
    // Zero before publishing: no other CPU can name these frames yet.
    unsafe {
        core::ptr::write_bytes(
            frame.start as *mut u8,
            0,
            (pages as usize) * (PAGE_SIZE as usize),
        );
    }
    let id = {
        let mut s = lock_shared();
        if s.regions.len() >= MAX_SHARED_REGIONS {
            drop(s);
            // Only credit the charge if the frames really went back to the
            // pool. A refused return leaves them allocated but out of the
            // region table, so crediting would let the caller allocate a
            // replacement for memory that is still out.
            if !free_frames(frame.start, pages) {
                return Err("shared: table full (frame return refused)");
            }
            credit_refused_create(charge, pages);
            return Err("shared: table full");
        }
        let id = s.next_id;
        s.next_id = s.next_id.wrapping_add(1);
        if s.next_id == 0 {
            s.next_id = 1;
        }
        s.regions.push(SharedRegion {
            id,
            owner_pid,
            frames: RefCountedFrames::new(frame.start, pages, region_flags),
            mappings: Vec::new(),
            charge,
        });
        id
    };
    crate::kprintln!(
        "[SHARED] created region {id}: {} pages flags=0x{:x} at 0x{:x}",
        pages,
        region_flags,
        frame.start
    );
    Ok(id)
}

/// Map a shared region into an address space rooted at `cr3`, at `vaddr`.
///
/// `vaddr` must be page-aligned. The region is mapped with user read+write
/// permissions, so it is visible to any Ring-3 code running on that address
/// space. Returns `Ok(())` on success.
///
/// A map whose span overlaps a live record — including one this same region
/// already holds at this same `cr3` — is refused with
/// `"shared: target range already mapped"`, before a reference is taken or a
/// PTE is touched. The case worth naming is a retry after a partially-failed
/// map, which does leave a record behind: unmapping that record first is both
/// how the slot is freed and how the pinned frames come back.
///
/// Stage E5a: a span that overlaps the user stack guard or the thread-stack
/// window, or any page `cr3` already maps, is refused before a reference is
/// taken or a PTE is touched.
/// # Safety
///
/// The caller must guarantee that `cr3` names the same live address-space root
/// for the entire call. A numeric CR3 is reusable after teardown; hold an
/// `AspacePin` or exclusively own the `AddressSpace` until this returns.
pub unsafe fn map_into_cr3(region_id: RegionId, cr3: u64, vaddr: u64) -> Result<(), &'static str> {
    if vaddr % PAGE_SIZE != 0 {
        return Err("shared: vaddr not page-aligned");
    }
    let _aspace_ops = acquire_aspace_read(cr3)?;
    let (pages, phys, is_huge) = {
        let mut s = lock_shared();
        let Some(i) = region_index(&s, region_id) else {
            return Err("shared: region not found");
        };
        // Stage E5a (E4a review SHOULD-1): never into the user stack guard or
        // the thread-stack window (every slot's guard and usable range), the
        // same refusals as the hinted map.
        let span = s.regions[i].frames.pages;
        if overlaps_user_stack_guard(vaddr, span) {
            return Err("shared: vaddr overlaps user stack guard");
        }
        if crate::thread_model::overlaps_stack_window(vaddr, span) {
            return Err("shared: vaddr overlaps thread stack window");
        }
        // Claim the span before taking the reference, so one record always
        // names exactly one reference and one span.
        if slot_claimed(&s, cr3, vaddr, span) {
            return Err("shared: target range already mapped");
        }
        // Stage E5a (SHOULD-1): never overwrite a page the table already
        // maps (the kernel mirror included), checked before any reference
        // or PTE, as the hinted map does.
        for p in 0..span {
            if vmm::walk(cr3, vaddr.saturating_add(p * PAGE_SIZE)).is_some() {
                return Err("shared: target range already mapped in page table");
            }
        }
        let is_huge = s.regions[i].frames.is_huge();
        if is_huge
            && (!vaddr.is_multiple_of(shm_model::HUGE_PAGE_SIZE)
                || !s.regions[i]
                    .frames
                    .phys
                    .is_multiple_of(shm_model::HUGE_PAGE_SIZE)
                || !s.regions[i]
                    .frames
                    .pages
                    .is_multiple_of(shm_model::HUGE_PAGE_PAGES))
        {
            return Err("shared: huge region mapping requires 2 MiB alignment");
        }
        let region = &mut s.regions[i];
        region.frames.add_ref();
        region.mappings.push(Mapping {
            cr3,
            vaddr,
            state: MappingState::Publishing,
        });
        (region.frames.pages, region.frames.phys, is_huge)
    };

    if is_huge {
        let chunks = pages / shm_model::HUGE_PAGE_PAGES;
        for c in 0..chunks {
            let v = vaddr + c * shm_model::HUGE_PAGE_SIZE;
            let p = phys + c * shm_model::HUGE_PAGE_SIZE;
            if pt_map_huge(cr3, v, p, flags::USER_RW).is_err() {
                let _ = finish_mapping_publication(region_id, cr3, vaddr);
                crate::kprintln!("[SHARED] huge map failed region {region_id} at chunk {c}");
                return Err("shared: mapping failed");
            }
            unsafe {
                vmm::invlpg(v);
            }
        }
    } else {
        for i in 0..pages {
            let v = vaddr + i * PAGE_SIZE;
            let p = phys + i * PAGE_SIZE;
            if pt_map(cr3, v, p, flags::USER_RW).is_err() {
                // The partial record stays on purpose: [`unmap_cr3`] can retire
                // what was installed, and the frames stay pinned meanwhile. Mark
                // it Active first so unmap is allowed to claim the partial span.
                let _ = finish_mapping_publication(region_id, cr3, vaddr);
                crate::kprintln!("[SHARED] map failed region {region_id} at page {i}");
                return Err("shared: mapping failed");
            }
            // Local INVLPG is not enough on its own (the global flush follows),
            // but this CPU must not take a fault on a PTE it just wrote.
            unsafe {
                vmm::invlpg(v);
            }
        }
    }

    finish_mapping_publication(region_id, cr3, vaddr)?;

    // A remote CPU may have cached *not-present* for these VAs, and a
    // USER_RW mapping is kernel-visible whichever space it lives in, so this
    // is a global flush. It must not happen under `shm.reg` (see Locking).
    let range = crate::mm::shootdown::VaRange::new(vaddr, pages);
    let outcome = match range {
        Some(r) => crate::mm::shootdown_rt::shootdown_global(crate::mm::shootdown::Op::Unmap, r),
        None => crate::mm::shootdown_rt::Outcome::NoSpace,
    };
    if !outcome.is_complete() {
        UNMAP_RETAINED.fetch_add(1, Ordering::Relaxed);
        crate::kprintln!(
            "[SHARED] map shootdown incomplete region {region_id} phys=0x{phys:x} {outcome:?}"
        );
        return Err("shared: tlb shootdown incomplete on map");
    }
    crate::kprintln!(
        "[SHARED] mapped region {region_id} into cr3=0x{cr3:x} at 0x{vaddr:x} ({} pages)",
        pages
    );
    Ok(())
}

/// Map a shared region into process `pid`'s address space at `vaddr`.
/// Stage E5a: refused, like [`map_into_cr3`], inside the thread-stack window
/// or the user stack guard, and over any page the process already maps.
pub fn map_into(region_id: RegionId, pid: u16, vaddr: u64) -> Result<(), &'static str> {
    let pin = crate::proc::pin_aspace(pid).ok_or("shared: process not found")?;
    // SAFETY: `pin` keeps this exact root live and unrecycled through the call.
    unsafe { map_into_cr3(region_id, pin.pml4(), vaddr) }
}

/// Count the pages of `[vaddr, vaddr + pages)` that the page table rooted at
/// `cr3` still maps.
///
/// This exists because `vmm::unmap_page`'s error is a *reason*, not a
/// statement about the leaf. An absent intermediate table and a huge page both
/// return `Err`, and only the second leaves a live translation behind; the
/// caller that is about to hand frames to the allocator needs the second
/// question, not the first.
pub fn mapped_leaves(cr3: u64, vaddr: u64, pages: u64) -> u64 {
    let mut n = 0u64;
    let mut i = 0u64;
    while i < pages {
        let va = vaddr + i * PAGE_SIZE;
        match vmm::walk(cr3, va) {
            Some(m) => {
                let covered = (m.size / PAGE_SIZE).min(pages - i).max(1);
                n += covered;
                i += covered;
            }
            None => i += 1,
        }
    }
    n
}

/// Unmap a shared region from an address space rooted at `cr3`.
///
/// Refuses with `"shared: unmap refused, frames retained"` if the span is
/// still mapped after the unmap loop, and takes the same retain path an
/// incomplete shootdown takes, so a leaf that could not be punched out never
/// becomes memory the allocator reissues.
static QUIET_USER_UNMAP: AtomicU32 = AtomicU32::new(0);

// Deterministic rendezvous for the concurrent-unmap regression. The first
// caller after `arm_unmap_commit_race` pauses after its authorization check but
// before it claims the record or removes a PTE, with no registry or scheduler
// lock held. A second caller can therefore win the commit while the first is
// still in flight.
static UNMAP_RACE_ARMED: AtomicBool = AtomicBool::new(false);
static UNMAP_RACE_ARRIVED: AtomicBool = AtomicBool::new(false);
static UNMAP_RACE_RESUME: AtomicBool = AtomicBool::new(false);
static UNMAP_RACE_REGION: AtomicU64 = AtomicU64::new(0);

pub fn arm_unmap_commit_race(region_id: RegionId) {
    UNMAP_RACE_REGION.store(region_id, Ordering::Release);
    UNMAP_RACE_RESUME.store(false, Ordering::Release);
    UNMAP_RACE_ARRIVED.store(false, Ordering::Release);
    UNMAP_RACE_ARMED.store(true, Ordering::Release);
}

pub fn unmap_commit_race_arrived() -> bool {
    UNMAP_RACE_ARRIVED.load(Ordering::Acquire)
}

pub fn resume_unmap_commit_race() {
    UNMAP_RACE_RESUME.store(true, Ordering::Release);
}

pub fn clear_unmap_commit_race() {
    UNMAP_RACE_ARMED.store(false, Ordering::Release);
    UNMAP_RACE_RESUME.store(true, Ordering::Release);
    UNMAP_RACE_ARRIVED.store(false, Ordering::Release);
}

fn rendezvous_unmap_commit(region_id: RegionId) {
    if UNMAP_RACE_ARMED.load(Ordering::Acquire)
        && UNMAP_RACE_REGION.load(Ordering::Acquire) == region_id
        && UNMAP_RACE_ARMED.swap(false, Ordering::AcqRel)
    {
        UNMAP_RACE_ARRIVED.store(true, Ordering::Release);
        // Syscall context enters with interrupts masked. Enable them only for
        // this rendezvous so the controller's global shootdown can be
        // acknowledged on this remote CPU; restore the caller's exact flags
        // before returning to the unmap path.
        let flags = crate::arch::x86_64::smp::flags_and_cli();
        unsafe {
            core::arch::asm!("sti", options(nomem, nostack));
        }
        while !UNMAP_RACE_RESUME.load(Ordering::Acquire) {
            core::hint::spin_loop();
        }
        crate::arch::x86_64::smp::restore_flags(flags);
    }
}

/// # Safety
///
/// The caller must guarantee that `cr3` names the same live address-space root
/// for the entire call. Hold an `AspacePin` or exclusively own the
/// `AddressSpace`; the per-root gate cannot distinguish a recycled numeric CR3
/// by itself.
pub unsafe fn unmap_cr3(region_id: RegionId, cr3: u64, vaddr: u64) -> Result<(), &'static str> {
    if vaddr % PAGE_SIZE != 0 {
        return Err("shared: vaddr not page-aligned");
    }
    let _aspace_ops = acquire_aspace_read(cr3)?;
    unmap_cr3_impl(region_id, cr3, vaddr)
}

/// Caller holds an address-space read lease or the teardown write lease.
fn unmap_cr3_impl(region_id: RegionId, cr3: u64, vaddr: u64) -> Result<(), &'static str> {
    {
        let s = lock_shared();
        let Some(i) = region_index(&s, region_id) else {
            return Err("shared: region not found");
        };
        let mapping = s.regions[i]
            .mappings
            .iter()
            .find(|mapping| mapping.cr3 == cr3 && mapping.vaddr == vaddr)
            .ok_or("shared: mapping not found")?;
        match mapping.state {
            MappingState::Publishing => {
                return Err("shared: map publication in progress");
            }
            MappingState::Unmapping => {
                return Err("shared: unmap already in progress");
            }
            MappingState::Active | MappingState::Retained => {}
        }
    }

    rendezvous_unmap_commit(region_id);

    // Claim the exact mapping before touching a PTE. A second caller that
    // raced the check above can only observe Unmapping (or the record gone)
    // and must not release this caller's frame reference.
    let (pages, phys, is_huge) = {
        let mut s = lock_shared();
        let i = region_index(&s, region_id).ok_or("shared: mapping not found")?;
        let region = &mut s.regions[i];
        let is_huge = region.frames.is_huge();
        let mapping = region
            .mappings
            .iter_mut()
            .find(|mapping| mapping.cr3 == cr3 && mapping.vaddr == vaddr)
            .ok_or("shared: mapping not found")?;
        match mapping.state {
            MappingState::Active | MappingState::Retained => {
                mapping.state = MappingState::Unmapping;
            }
            MappingState::Publishing => {
                return Err("shared: map publication in progress");
            }
            MappingState::Unmapping => {
                return Err("shared: unmap already in progress");
            }
        }
        (region.frames.pages, region.frames.phys, is_huge)
    };

    let mut refused = 0u64;
    if is_huge {
        let chunks = pages / shm_model::HUGE_PAGE_PAGES;
        for c in 0..chunks {
            if pt_unmap_huge(cr3, vaddr + c * shm_model::HUGE_PAGE_SIZE).is_err() {
                refused += 1;
            }
        }
    } else {
        for i in 0..pages {
            if pt_unmap(cr3, vaddr + i * PAGE_SIZE).is_err() {
                refused += 1;
            }
        }
    }
    // `refused` alone does not decide anything: a dropped error is only a
    // problem if the leaf is still there, and the table is the authority on
    // that. So the probe runs only when something refused, which keeps the
    // common path at one store per page.
    //
    // Today `refused` can only ever mean "the intermediate table was absent",
    // which is the harmless case - see `m8-huge-census.sh`, which asserts
    // `flags::HUGE` is tested in five places and written into an entry in
    // none. The check is a post-condition, not a workaround for a live fault:
    // if huge mappings ever arrive, this is the line that keeps the discard
    // above from becoming a use-after-free.
    let survivors = if refused == 0 {
        0
    } else {
        mapped_leaves(cr3, vaddr, pages)
    };
    if survivors > 0 {
        mark_mapping_retained(region_id, cr3, vaddr);
        UNMAP_RETAINED.fetch_add(1, Ordering::Relaxed);
        crate::kprintln!(
            "[SHARED] unmap retained region {region_id} phys=0x{phys:x} \
             ({survivors} of {pages} leaves still mapped after {refused} refusals); frames kept"
        );
        return Err("shared: unmap refused, frames retained");
    }

    // `unmap_page` invalidates on this CPU only, which is not enough: this
    // region is mapped USER_RW and can be mapped into several address spaces
    // at once, so every online CPU is a potential holder however unrelated the
    // work it is running. That is a *global* flush, not a per-space one — the
    // model's global path targets all of them by definition.
    //
    // Incomplete / Busy / NoSpace must not return the frames to PMM: a stale
    // writable translation would then alias whatever is allocated next.
    // The mapping record and refcount stay so a later unmap/destroy can retry
    // the shootdown. The span's PTEs are known clear - the check above read
    // the table and would have retained otherwise - so re-running `unmap_page`
    // on a retry is a no-op write by measurement, not by assumption.
    let range = crate::mm::shootdown::VaRange::new(vaddr, pages);
    let outcome = match range {
        Some(r) => crate::mm::shootdown_rt::shootdown_global(crate::mm::shootdown::Op::Unmap, r),
        None => crate::mm::shootdown_rt::Outcome::NoSpace,
    };
    if !outcome.is_complete() {
        // The PTEs are clear even though the shootdown retained the record.
        // Cancel before publishing `Retained`, so no retry can free/reuse the
        // physical range before this cancellation finishes.
        crate::waitq::cancel_cr3_phys_range(cr3, phys, pages);
        mark_mapping_retained(region_id, cr3, vaddr);
        UNMAP_RETAINED.fetch_add(1, Ordering::Relaxed);
        crate::kprintln!(
            "[SHARED] unmap retained region {region_id} phys=0x{phys:x} \
             (shootdown incomplete {outcome:?})"
        );
        return Err("shared: tlb shootdown incomplete, frames retained");
    }

    // Keep the established successful-path order: finish the remote flush
    // before waking a waiter that could immediately issue another SHM operation.
    // The record is still `Unmapping`, so cancellation cannot race a reused range.
    crate::waitq::cancel_cr3_phys_range(cr3, phys, pages);

    // The record commit is the exactly-once point. Two callers can both pass
    // the existence check and complete their PTE/shootdown work; only the one
    // that actually removes this mapping may release its frame reference.
    let release_owner = {
        let mut s = lock_shared();
        let Some(i) = region_index(&s, region_id) else {
            return Err("shared: mapping not found");
        };
        let region = &mut s.regions[i];
        let Some(pos) = region
            .mappings
            .iter()
            .position(|mapping| mapping.cr3 == cr3 && mapping.vaddr == vaddr)
        else {
            return Err("shared: mapping not found");
        };
        if region.mappings[pos].state != MappingState::Unmapping {
            return Err("shared: unmap claim lost");
        }
        region.mappings.remove(pos);
        if region.frames.release() {
            let frames = (region.frames.phys, region.frames.pages, region.charge);
            s.regions.remove(i);
            Some(frames)
        } else {
            None
        }
    };
    if let Some((phys, pages, charge)) = release_owner {
        // Same shape as `forget_cr3` and `destroy`: the mapping and the record
        // are already gone, so only the frame return can fail, and it reports
        // itself. The "[SHARED] unmapped region" line below stays unconditional
        // because the unmap did happen.
        if retire_frames(phys, pages, charge) {
            crate::kprintln!("[SHARED] destroyed region {region_id}");
        }
    }
    if QUIET_USER_UNMAP.load(Ordering::Relaxed) == 0 {
        crate::kprintln!("[SHARED] unmapped region {region_id} from cr3=0x{cr3:x}");
    }
    Ok(())
}

/// Unmap a shared region from process `pid`'s address space.
pub fn unmap(region_id: RegionId, pid: u16, vaddr: u64) -> Result<(), &'static str> {
    let pin = crate::proc::pin_aspace(pid).ok_or("shared: process not found")?;
    // SAFETY: `pin` keeps this exact root live and unrecycled through the call.
    unsafe { unmap_cr3(region_id, pin.pml4(), vaddr) }
}

/// Take an additional handle reference on `region_id` (used when granting
/// an `ObjectKind::Memory` handle to another process).
pub fn add_handle_ref(region_id: RegionId) -> Result<(), &'static str> {
    let s = lock_shared();
    let i = region_index(&s, region_id).ok_or("shared: region not found")?;
    s.regions[i].frames.add_ref();
    Ok(())
}

/// Release one handle reference on `region_id`. Frees backing frames once
/// neither handles nor mappings remain. Returns `Ok(true)` if reclaimed.
pub fn release_handle_ref(region_id: RegionId) -> Result<bool, &'static str> {
    let retire = {
        let mut s = lock_shared();
        let Some(i) = region_index(&s, region_id) else {
            return Err("shared: region not found");
        };
        if s.regions[i].frames.release() {
            let r = s.regions.remove(i);
            Some((r.frames.phys, r.frames.pages, r.charge))
        } else {
            None
        }
    };
    if let Some((phys, pages, charge)) = retire {
        if retire_frames(phys, pages, charge) {
            crate::kprintln!("[SHARED] released region {region_id}");
        }
        Ok(true)
    } else {
        Ok(false)
    }
}

/// True when `[addr, addr + len)` lies completely within one mapped SHM region
/// belonging to `cr3`.
pub fn cr3_owns_range(cr3: u64, addr: u64, len: u64) -> bool {
    if cr3 == 0 || len == 0 {
        return false;
    }
    let Some(end) = addr.checked_add(len) else {
        return false;
    };
    let s = lock_shared();
    for r in &s.regions {
        let bytes = r.frames.pages.saturating_mul(PAGE_SIZE);
        for mapping in &r.mappings {
            if mapping.state == MappingState::Active
                && mapping.cr3 == cr3
                && addr >= mapping.vaddr
                && end <= mapping.vaddr.saturating_add(bytes)
            {
                return true;
            }
        }
    }
    false
}

// Every page-table write this file makes to a user address space goes through
// these four, each under `vmm.pt` (rank 1) for the one write only: no `shm`
// lock is held at their call sites, and a failure path that takes `shm.reg`
// runs after the guard is gone.

fn pt_map(cr3: u64, vaddr: u64, paddr: u64, attrs: u64) -> Result<(), &'static str> {
    let _pt = vmm::lock_pt();
    vmm::map_page(cr3, vaddr, paddr, attrs)
}

fn pt_map_huge(cr3: u64, vaddr: u64, paddr: u64, attrs: u64) -> Result<(), &'static str> {
    let _pt = vmm::lock_pt();
    vmm::map_huge_page(cr3, vaddr, paddr, attrs)
}

fn pt_unmap(cr3: u64, vaddr: u64) -> Result<(), &'static str> {
    let _pt = vmm::lock_pt();
    vmm::unmap_page(cr3, vaddr)
}

fn pt_unmap_huge(cr3: u64, vaddr: u64) -> Result<(), &'static str> {
    let _pt = vmm::lock_pt();
    vmm::unmap_huge_page(cr3, vaddr)
}

/// Whether `[vaddr, vaddr + pages * PAGE_SIZE)` overlaps the deliberately
/// unmapped guard page below the standard user stack.
fn overlaps_user_stack_guard(vaddr: u64, pages: u64) -> bool {
    let guard =
        crate::mm::stack::USER_STACK_VA_TOP - crate::mm::stack::USER_STACK_PAGES * PAGE_SIZE;
    let guard_end = guard + PAGE_SIZE;
    let end = vaddr.saturating_add(pages.saturating_mul(PAGE_SIZE));
    vaddr < guard_end && guard < end
}

/// Map `region_id` into `cr3` for a Ring-3 process with explicit or kernel-chosen
/// virtual address and enforced RO (`USER_RO`) or RW (`USER_RW`) page flags.
///
/// Enforces at-most-once mapping per `(region_id, cr3)` and checks page-table
/// non-occupancy when a non-zero hint is provided.
/// # Safety
///
/// The caller must guarantee that `cr3` names the same live address-space root
/// for the entire call. Production callers hold an `AspacePin`; standalone
/// fixtures must exclusively own the `AddressSpace`.
pub unsafe fn map_into_cr3_with_prot(
    region_id: RegionId,
    cr3: u64,
    vaddr_hint: Option<u64>,
    prot: ShmProt,
) -> Result<u64, &'static str> {
    if cr3 == 0 {
        return Err("shared: missing address space");
    }
    let _aspace_ops = acquire_aspace_read(cr3)?;
    let pte_flags = match prot {
        ShmProt::ReadOnly => flags::USER_RO,
        ShmProt::ReadWrite => flags::USER_RW,
    };

    let (vaddr, pages, phys, is_huge) = {
        let mut s = lock_shared();
        let Some(idx) = region_index(&s, region_id) else {
            return Err("shared: region not found");
        };
        if s.regions[idx]
            .mappings
            .iter()
            .any(|mapping| mapping.cr3 == cr3)
        {
            return Err("shared: region already mapped in process");
        }
        let pages = s.regions[idx].frames.pages;
        let phys = s.regions[idx].frames.phys;
        let is_huge = s.regions[idx].frames.is_huge();
        let align = if is_huge {
            shm_model::HUGE_PAGE_SIZE
        } else {
            PAGE_SIZE
        };
        if is_huge
            && (!phys.is_multiple_of(shm_model::HUGE_PAGE_SIZE)
                || !pages.is_multiple_of(shm_model::HUGE_PAGE_PAGES))
        {
            return Err("shared: huge region backing not 2 MiB aligned");
        }

        let mut existing: Vec<(u64, u64)> = Vec::new();
        for r in &s.regions {
            for mapping in &r.mappings {
                if mapping.cr3 == cr3 {
                    existing.push((mapping.vaddr, r.frames.pages));
                }
            }
        }

        let target = match vaddr_hint {
            Some(hint) => {
                if shm_model::validate_hint_vaddr_aligned(
                    hint,
                    pages,
                    crate::mm::audit::USER_TOP,
                    align,
                )
                .is_none()
                {
                    return Err("shared: invalid vaddr hint");
                }
                if overlaps_user_stack_guard(hint, pages) {
                    return Err("shared: vaddr hint overlaps user stack guard");
                }
                if crate::thread_model::overlaps_stack_window(hint, pages) {
                    return Err("shared: vaddr hint overlaps thread stack window");
                }
                if slot_claimed(&s, cr3, hint, pages) {
                    return Err("shared: target range already mapped");
                }
                hint
            }
            None => shm_model::choose_auto_vaddr_aligned(
                &existing,
                pages,
                USER_SHM_BASE,
                USER_SHM_LIMIT,
                align,
            )
            .ok_or("shared: out of user virtual address space")?,
        };

        for p in 0..pages {
            if vmm::walk(cr3, target + p * PAGE_SIZE).is_some() {
                return Err("shared: target range already mapped in page table");
            }
        }

        let region = &mut s.regions[idx];
        region.frames.add_ref();
        region.mappings.push(Mapping {
            cr3,
            vaddr: target,
            state: MappingState::Publishing,
        });
        (target, pages, phys, is_huge)
    };

    let map_res = if is_huge {
        let chunks = pages / shm_model::HUGE_PAGE_PAGES;
        let mut mapped_chunks = 0u64;
        let mut failed_at = None;
        for c in 0..chunks {
            let v = vaddr + c * shm_model::HUGE_PAGE_SIZE;
            let p = phys + c * shm_model::HUGE_PAGE_SIZE;
            if pt_map_huge(cr3, v, p, pte_flags).is_err() {
                failed_at = Some(c * shm_model::HUGE_PAGE_PAGES);
                break;
            }
            mapped_chunks += 1;
            unsafe {
                vmm::invlpg(v);
            }
        }
        if let Some(at) = failed_at {
            for j in 0..mapped_chunks {
                let _ = pt_unmap_huge(cr3, vaddr + j * shm_model::HUGE_PAGE_SIZE);
            }
            Err(at)
        } else {
            Ok(())
        }
    } else {
        let mut mapped_pages = 0u64;
        let mut failed_at = None;
        for i in 0..pages {
            let v = vaddr + i * PAGE_SIZE;
            let p = phys + i * PAGE_SIZE;
            if pt_map(cr3, v, p, pte_flags).is_err() {
                failed_at = Some(i);
                break;
            }
            mapped_pages += 1;
            unsafe {
                vmm::invlpg(v);
            }
        }
        if let Some(at) = failed_at {
            for j in 0..mapped_pages {
                let _ = pt_unmap(cr3, vaddr + j * PAGE_SIZE);
            }
            Err(at)
        } else {
            Ok(())
        }
    };

    if let Err(i) = map_res {
        let retire = {
            let mut s = lock_shared();
            if let Some(idx) = region_index(&s, region_id) {
                let region = &mut s.regions[idx];
                if let Some(pos) = region
                    .mappings
                    .iter()
                    .position(|mapping| mapping.cr3 == cr3 && mapping.vaddr == vaddr)
                {
                    if region.mappings[pos].state == MappingState::Publishing {
                        region.mappings.remove(pos);
                        if region.frames.release() {
                            let r = s.regions.remove(idx);
                            Some((r.frames.phys, r.frames.pages, r.charge))
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some((rp, rpages, charge)) = retire {
            retire_frames(rp, rpages, charge);
        }
        crate::kprintln!("[SHARED] user map failed region {region_id} at page {i}");
        return Err("shared: mapping failed");
    }

    finish_mapping_publication(region_id, cr3, vaddr)?;

    // Mapping into previously unmapped user VAs requires no remote TLB
    // shootdown: x86_64 never caches not-present entries across a page walk,
    // and local `invlpg` already invalidated this CPU. Removing the shootdown
    // here guarantees only `vmm::map_page` can fail, whose rollback above leaves
    // nothing mapped and removes the `(cr3, vaddr)` record cleanly.
    Ok(vaddr)
}

/// Unmap `region_id` from `cr3`, returning `(vaddr, phys_base, pages)` on success.
///
/// # Safety
///
/// The caller must guarantee that `cr3` names the same live address-space root
/// for the entire call. Hold an `AspacePin` or exclusively own the
/// `AddressSpace`.
pub unsafe fn unmap_region_for_cr3(
    region_id: RegionId,
    cr3: u64,
) -> Result<(u64, u64, u64), &'static str> {
    if cr3 == 0 {
        return Err("shared: missing address space");
    }
    let (vaddr, phys, pages) = {
        let s = lock_shared();
        let Some(i) = region_index(&s, region_id) else {
            return Err("shared: region not found");
        };
        let r = &s.regions[i];
        let Some(mapping) = r.mappings.iter().find(|mapping| mapping.cr3 == cr3) else {
            return Err("shared: mapping not found");
        };
        let vaddr = mapping.vaddr;
        (vaddr, r.frames.phys, r.frames.pages)
    };
    QUIET_USER_UNMAP.fetch_add(1, Ordering::Relaxed);
    // SAFETY: this unsafe entry point requires the caller to keep `cr3` live.
    let res = unsafe { unmap_cr3(region_id, cr3, vaddr) };
    QUIET_USER_UNMAP.fetch_sub(1, Ordering::Relaxed);
    res?;
    Ok((vaddr, phys, pages))
}

/// Destroy a shared region: unmap from every address space, then release the
/// backing frames.
///
/// # Safety
///
/// Mapping records contain reusable numeric CR3 values. The caller must ensure
/// that every recorded root either remains live for the whole call or is
/// destroyed only through the preflighted `AddressSpace::destroy` path, which
/// removes its records before recycling the root. Standalone fixtures must not
/// race this call with address-space teardown.
pub unsafe fn destroy(region_id: RegionId) -> Result<(), &'static str> {
    // Snapshot the mapping list and drop the guard: `unmap_cr3` acquires
    // `shm.reg` itself and the lock is not re-entrant.
    let mappings: Vec<(u64, u64)> = {
        let s = lock_shared();
        let Some(i) = region_index(&s, region_id) else {
            return Err("shared: region not found");
        };
        s.regions[i]
            .mappings
            .iter()
            .map(|mapping| (mapping.cr3, mapping.vaddr))
            .collect()
    };

    // Unmap from all address spaces first. A failed shootdown must not
    // drop the owner ref: mappings still name a live USER_RW translation.
    let mut retained = false;
    for (cr3, vaddr) in mappings {
        // SAFETY: this unsafe entry point requires recorded roots to stay live
        // or to be removed by preflighted teardown before numeric CR3 reuse.
        if let Err(e) = unsafe { unmap_cr3(region_id, cr3, vaddr) } {
            // A concurrent winner may already have removed this exact record.
            // Every other refusal leaves work or a retained frame reference.
            retained |= !matches!(e, "shared: mapping not found" | "shared: region not found");
        }
    }

    let outcome = {
        let mut s = lock_shared();
        match region_index(&s, region_id) {
            None => Retire::Gone,
            Some(i) => {
                let region = &mut s.regions[i];
                if retained || !region.mappings.is_empty() {
                    Retire::Retained {
                        phys: region.frames.phys,
                        mappings: region.mappings.len(),
                    }
                } else if region.frames.release() {
                    let frames = (region.frames.phys, region.frames.pages, region.charge);
                    s.regions.remove(i);
                    Retire::Free {
                        phys: frames.0,
                        pages: frames.1,
                        charge: frames.2,
                    }
                } else {
                    Retire::Kept
                }
            }
        }
    };

    match outcome {
        Retire::Gone | Retire::Kept => Ok(()),
        Retire::Retained { phys, mappings } => {
            UNMAP_RETAINED.fetch_add(1, Ordering::Relaxed);
            crate::kprintln!(
                "[SHARED] destroy retained region {region_id} phys=0x{phys:x} mappings={mappings}"
            );
            Err("shared: tlb shootdown incomplete, frames retained")
        }
        Retire::Free {
            phys,
            pages,
            charge,
        } => {
            // Still `Ok(())`: the region is out of the table under the lock, so
            // the destroy succeeded and a caller could not meaningfully retry
            // it. What can fail is the frame return, and `free_frames` counts
            // and names that instead of this print claiming it happened.
            if retire_frames(phys, pages, charge) {
                crate::kprintln!("[SHARED] destroyed region {region_id}");
            }
            Ok(())
        }
    }
}

/// True when `[phys, phys+pages)` overlaps a live shared region's frames.
pub fn phys_is_shared(phys: u64, pages: u64) -> bool {
    if pages == 0 {
        return false;
    }
    let end = phys.saturating_add(pages.saturating_mul(PAGE_SIZE));
    let s = lock_shared();
    s.regions.iter().any(|r| {
        let r_end = r
            .frames
            .phys
            .saturating_add(r.frames.pages.saturating_mul(PAGE_SIZE));
        phys < r_end && r.frames.phys < end
    })
}

pub fn phys_base(region_id: RegionId) -> Option<u64> {
    let s = lock_shared();
    region_index(&s, region_id).map(|i| s.regions[i].frames.phys)
}

/// Query the page count of a shared region.
pub fn page_count(region_id: RegionId) -> Option<u64> {
    let s = lock_shared();
    region_index(&s, region_id).map(|i| s.regions[i].frames.pages)
}

/// Whether `region_id` was created with `SHM_PINNED`.
pub fn is_pinned(region_id: RegionId) -> Option<bool> {
    let s = lock_shared();
    region_index(&s, region_id).map(|i| s.regions[i].frames.is_pinned())
}

/// Whether `region_id` was created with `SHM_HUGE` (2 MiB PD leaf pages).
pub fn is_huge(region_id: RegionId) -> Option<bool> {
    let s = lock_shared();
    region_index(&s, region_id).map(|i| s.regions[i].frames.is_huge())
}

/// Owner metadata `(owner_pid, pages)` for quota refund on close/reap.
pub(crate) fn owner_and_pages(region_id: RegionId) -> Option<(u16, u64)> {
    let s = lock_shared();
    region_index(&s, region_id).map(|i| (s.regions[i].owner_pid, s.regions[i].frames.pages))
}

/// The number of live regions.
pub fn active_count() -> usize {
    let s = lock_shared();
    s.regions.len()
}

/// Number of address-space mappings currently attached to `region_id`.
pub fn region_mapping_count(region_id: RegionId) -> usize {
    let s = lock_shared();
    region_index(&s, region_id)
        .map(|i| s.regions[i].mappings.len())
        .unwrap_or(0)
}

/// How many unmaps retained frames because shootdown was not complete.
pub fn unmap_retained() -> u64 {
    UNMAP_RETAINED.load(Ordering::Relaxed)
}

/// Print status of all shared regions.
pub fn status() {
    let snapshot = {
        let s = lock_shared();
        let rows: Vec<(u64, u64, u64, u32, usize)> = s
            .regions
            .iter()
            .map(|r| {
                (
                    r.id,
                    r.frames.pages,
                    r.frames.phys,
                    r.frames.count(),
                    r.mappings.len(),
                )
            })
            .collect();
        (s.regions.len(), s.next_id, rows)
    };
    let (active, next_id, rows) = snapshot;
    crate::kprintln!("Shared memory: {active} active region(s), next_id={next_id}");
    for (id, pages, phys, refs, mappings) in rows {
        crate::kprintln!(
            "  region {id} pages={pages} phys=0x{phys:x} refs={refs} mappings={mappings}"
        );
    }
}

pub fn init() {
    crate::kprintln!("[SHARED] shared memory subsystem ready");
}
