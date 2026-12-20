//! Kernel heap allocator wrapper.
//!
//! Thin wrapper around `aios_mm_heap::HeapState` that provides:
//! - a statically-reserved 8 MiB backing region (`HEAP_MEM`),
//! - an IRQ-masking `IrqDiagSpinLock` (`heap.alloc`, rank 4) so a timer
//!   tick cannot re-enter the allocator on the CPU that holds it,
//! - the `#[global_allocator]` `GlobalAlloc` implementation,
//! - convenience accessors for metrics used by the test battery.
//!
//! The allocation algorithm itself lives in the `aios-mm-heap` crate so it
//! can be host-tested without dragging in kernel-specific code (x86_64 asm,
//! UEFI types, etc.).

use aios_mm_heap::HeapState;
use core::alloc::{GlobalAlloc, Layout};
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::lock_src::KernelLock;
use crate::sync_diag::{AbandonedRelease, CpuId, IrqDiagSpinLock};

const HEAP_SIZE: usize = 8 * 1024 * 1024;

#[repr(C, align(4096))]
struct HeapBuf {
    mem: [u8; HEAP_SIZE],
}

/// The heap storage.
///
/// `static mut` on purpose: on `x86_64-unknown-uefi` rustc places an
/// *immutable* static with a constant initializer in `.rdata`. A `static mut`
/// lands in `.data`, whose zero-filled tail the loader provides.
static mut HEAP_MEM: HeapBuf = HeapBuf {
    mem: [0; HEAP_SIZE],
};

/// Rank 4, inside `sched.runq` (rank 3) and outside `console` (rank 5).
///
/// Allocation happens with `sched.runq` held (`ipc` send/recv, `spawn`,
/// `reap`) and with `shm.reg` held. Both are outer to this lock, so those
/// paths stay in order. The guard masks interrupts before the spin, which
/// is what a bare `sync::SpinLock` did not do: a timer tick that allocated
/// on the same CPU deadlocked with no timeout.
#[global_allocator]
static ALLOCATOR: IrqDiagSpinLock<HeapState, KernelLock> =
    IrqDiagSpinLock::new_named("heap.alloc", HeapState::new());

/// True while the owner is inside a mutating `HeapState` call. Exception
/// recovery longjmps past Rust drops, so this flag is the proof that unlocking
/// an abandoned allocator guard would expose a half-mutated free list.
static HEAP_MUTATING: AtomicBool = AtomicBool::new(false);

/// Successful owner-confirmed emergency allocator releases, per CPU, so a
/// guest test cannot mistake another CPU's recovery for its own.
static ABANDONED_HEAP_RELEASES: [AtomicU64; crate::percpu::MAX_CPUS] =
    [const { AtomicU64::new(0) }; crate::percpu::MAX_CPUS];

/// Fixed unmapped user VA for the one-shot guest fault probe.
pub(crate) const HEAP_PF_TEST_VA: u64 = 0x0000_7000_0000_0000;
const HEAP_PF_DISARMED: u64 = u64::MAX;

/// One-shot guest fault injection. The armed value is the process's packed
/// PID/generation identity; a single CAS both publishes and consumes it, so a
/// mismatched process cannot steal or disarm another process's probe.
static HEAP_PF_IDENTITY: AtomicU64 = AtomicU64::new(HEAP_PF_DISARMED);

/// Marks a `HeapState` mutation. Declared after the allocator guard so normal
/// scope exit clears this flag before the guard publishes `locked = false`.
struct HeapMutation;

impl HeapMutation {
    fn begin() -> Self {
        HEAP_MUTATING.store(true, Ordering::Release);
        Self
    }
}

impl Drop for HeapMutation {
    fn drop(&mut self) {
        HEAP_MUTATING.store(false, Ordering::Release);
    }
}

pub fn init() {
    // The heap bytes are `mem`. `repr(C)` places that field at offset 0,
    // so this pointer matches the wrapper's address.
    let start = core::ptr::addr_of!(HEAP_MEM.mem) as usize;
    let end = start + HEAP_SIZE;

    {
        let mut state = ALLOCATOR.lock();
        let _mutation = HeapMutation::begin();
        unsafe {
            state.init(start, end);
        }
    }

    crate::kprintln!(
        "allocator: kernel heap at 0x{:x} ({} KiB) — free-list",
        start,
        HEAP_SIZE / 1024
    );
}

/// Sum of sizes of all currently allocated blocks (including metadata).
///
/// With the reclaiming allocator this is **live footprint**, not cumulative.
/// The `[HEAP]` marker in `ipctest::run_all` uses this value.
pub fn used_bytes() -> usize {
    let state = ALLOCATOR.lock();
    let v = state.used_bytes();
    drop(state);
    v
}

/// Total size of the reservation.
pub fn size_bytes() -> usize {
    HEAP_SIZE
}

/// Maximum live footprint observed since boot.
pub fn peak_used_bytes() -> usize {
    let state = ALLOCATOR.lock();
    let v = state.peak_used_bytes();
    drop(state);
    v
}

/// Number of allocations that returned null.
pub fn alloc_failures() -> usize {
    let state = ALLOCATOR.lock();
    let v = state.alloc_failures();
    drop(state);
    v
}

/// Diagnostic owner snapshot. `NO_CPU` can also occur transiently while a
/// normal guard clears ownership before publishing `locked = false`, so this
/// is not by itself proof that the allocator is free.
pub(crate) fn allocator_owner() -> CpuId {
    ALLOCATOR.diag().owner()
}

/// Successful emergency releases on `cpu` since boot.
pub(crate) fn abandoned_heap_releases(cpu: CpuId) -> u64 {
    ABANDONED_HEAP_RELEASES
        .get(cpu as usize)
        .map(|counter| counter.load(Ordering::Acquire))
        .unwrap_or(0)
}

/// Release an abandoned `heap.alloc` guard only when no free-list mutation is
/// active.
///
/// # Safety
/// The caller must prove this CPU is the sole owner, the free list is
/// quiescent, and the original guard will never resume or drop.
pub(crate) unsafe fn release_abandoned_allocator(cpu: CpuId) -> AbandonedRelease {
    if HEAP_MUTATING.load(Ordering::Acquire) {
        return AbandonedRelease::Busy;
    }
    // SAFETY: the caller's inventory policy admitted only a sole heap.alloc
    // for this CPU, and the mutation check above proves the free list is not
    // mid-update. The exception path will never resume the abandoned guard.
    let released = unsafe { ALLOCATOR.release_abandoned(cpu) };
    if released == AbandonedRelease::Released {
        if let Some(counter) = ABANDONED_HEAP_RELEASES.get(cpu as usize) {
            counter.fetch_add(1, Ordering::Release);
        }
    }
    released
}

/// Run a non-allocating probe while holding the real allocator lock. Guest
/// tests use this to prove repairable `#PF` returns keep normal guard ownership.
pub(crate) fn with_test_allocator<R>(f: impl FnOnce() -> R) -> R {
    let _guard = ALLOCATOR.lock();
    f()
}

/// Deliberately touch an unmapped user VA while holding the real allocator
/// lock. The armed test syscall never returns on the intended path.
///
/// # Safety
/// `va` must be the exact unmapped user address selected by the kernel test.
pub(crate) unsafe fn test_fault_under_allocator(va: u64) -> u8 {
    let _guard = ALLOCATOR.lock();
    core::ptr::read_volatile(va as *const u8)
}

/// Arm the one-shot allocator-fault probe for one packed process identity.
pub(crate) fn arm_heap_pf_test(identity: u64) -> bool {
    if identity == HEAP_PF_DISARMED {
        return false;
    }
    HEAP_PF_IDENTITY
        .compare_exchange(
            HEAP_PF_DISARMED,
            identity,
            Ordering::AcqRel,
            Ordering::Acquire,
        )
        .is_ok()
}

/// Consume the probe only when both identity and fixed VA match. A mismatch
/// leaves the arm intact, so an unrelated syscall cannot cancel the test.
pub(crate) fn take_heap_pf_test(identity: u64, va: u64) -> bool {
    if identity == HEAP_PF_DISARMED {
        return false;
    }
    va == HEAP_PF_TEST_VA
        && HEAP_PF_IDENTITY
            .compare_exchange(
                identity,
                HEAP_PF_DISARMED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
}

/// Cancel a still-unconsumed probe for its original process identity.
pub(crate) fn disarm_heap_pf_test(identity: u64) -> bool {
    if identity == HEAP_PF_DISARMED {
        return false;
    }
    HEAP_PF_IDENTITY
        .compare_exchange(
            identity,
            HEAP_PF_DISARMED,
            Ordering::AcqRel,
            Ordering::Acquire,
        )
        .is_ok()
}

// ── GlobalAlloc implementation ──────────────────────────────────────────────

unsafe impl GlobalAlloc for IrqDiagSpinLock<HeapState, KernelLock> {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = {
            let mut state = self.lock();
            let _mutation = HeapMutation::begin();
            state.allocate(layout)
        };
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, _layout: Layout) {
        let mut state = self.lock();
        let _mutation = HeapMutation::begin();
        state.deallocate(ptr);
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if ptr.is_null() {
            return self.alloc(Layout::from_size_align_unchecked(new_size, layout.align()));
        }
        if new_size == 0 {
            self.dealloc(ptr, layout);
            return ptr::null_mut();
        }

        let in_place = {
            let mut state = self.lock();
            let _mutation = HeapMutation::begin();
            state.realloc_in_place(ptr, layout, new_size)
        };
        if !in_place.is_null() {
            return in_place;
        }

        let new_layout = match Layout::from_size_align(new_size, layout.align()) {
            Ok(l) => l,
            Err(_) => return ptr::null_mut(),
        };
        let new_ptr = self.alloc(new_layout);
        if !new_ptr.is_null() {
            let copy_len = layout.size().min(new_size);
            core::ptr::copy_nonoverlapping(ptr, new_ptr, copy_len);
            self.dealloc(ptr, layout);
        }
        new_ptr
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let ptr = self.alloc(layout);
        if !ptr.is_null() {
            core::ptr::write_bytes(ptr, 0, layout.size());
        }
        ptr
    }
}
