//! Kernel futex-like wait/wake buckets (`SYS_WAIT`, `SYS_WAKE`).
//!
//! Waiters are keyed by `(phys_page, page_offset)` so publisher and subscriber
//! mappings at distinct virtual addresses synchronize cleanly.
//!
//! # Locking
//!
//! Each bucket lock is class `waitq`, rank 1 (`docs/lock-ordering.md`):
//! - Task context only (never taken in interrupt context).
//! - Acquires `sched.runq` (rank 3) strictly inside `waitq.*` when parking or
//!   waking a thread, and drops `waitq.*` before returning to the scheduler or
//!   issuing cross-CPU reschedule IPIs (`at most one IPI per target CPU`).

use crate::lock_src::KernelLock;
use crate::mm::audit::{USER_MIN, USER_TOP};
use crate::mm::vmm;
use crate::sync_diag::DiagSpinLock;
use crate::waitq_model::{
    self, BucketQueue, WaitEntry, WaitKey, WAITQ_BUCKETS, WAIT_CANCELLED, WAIT_DIFFERED, WAIT_ERR,
    WAIT_TIMED_OUT, WAIT_WOKEN,
};
use core::sync::atomic::{AtomicU32, Ordering};

static BUCKETS: [DiagSpinLock<BucketQueue, KernelLock>; WAITQ_BUCKETS] = [
    DiagSpinLock::new_named("waitq.0", BucketQueue::new()),
    DiagSpinLock::new_named("waitq.1", BucketQueue::new()),
    DiagSpinLock::new_named("waitq.2", BucketQueue::new()),
    DiagSpinLock::new_named("waitq.3", BucketQueue::new()),
    DiagSpinLock::new_named("waitq.4", BucketQueue::new()),
    DiagSpinLock::new_named("waitq.5", BucketQueue::new()),
    DiagSpinLock::new_named("waitq.6", BucketQueue::new()),
    DiagSpinLock::new_named("waitq.7", BucketQueue::new()),
];

/// Validate `addr` for the current process, returning `(key, bucket_idx, cr3)`
/// if `addr` is 4-byte aligned, owned, present/user in the page tables, and (if
/// `require_write`) writable.
fn resolve_key(addr: u64, require_write: bool) -> Option<(WaitKey, usize, u64)> {
    if !waitq_model::validate_word_addr(addr, USER_MIN, USER_TOP) {
        return None;
    }
    if !crate::proc::current_owns_range(addr, 4) {
        return None;
    }
    let cr3 = crate::proc::pml4_of(crate::proc::current_pid())?;
    let m = vmm::walk(cr3, addr)?;
    let attrs = m.attrs();
    if !attrs.present() || !attrs.user() {
        return None;
    }
    if require_write && !attrs.writable() {
        return None;
    }
    let phys_addr = (m.phys & !(vmm::PAGE_SIZE - 1)) | (addr & (vmm::PAGE_SIZE - 1));
    let key = WaitKey::new(phys_addr);
    let idx = waitq_model::bucket_index(key);
    Some((key, idx, cr3))
}

/// Remove a specific `(tid, gen)` entry from `bucket_idx`, called outside
/// `sched.runq` after a timeout, exit, or kill clears `waitq_active`.
pub fn remove_entry(bucket_idx: u8, tid: u16, gen: u64) {
    let idx = bucket_idx as usize;
    if idx >= WAITQ_BUCKETS {
        return;
    }
    let mut b = BUCKETS[idx].lock();
    let _ = b.remove_tid_gen(tid, gen);
}

/// Cancel all blocked waiters belonging to `cr3` whose waited physical page
/// falls inside `[phys_base, phys_base + pages * 4096)`.
pub fn cancel_cr3_phys_range(cr3: u64, phys_base: u64, pages: u64) {
    if cr3 == 0 || pages == 0 {
        return;
    }
    let mut ipi_mask = 0u64;
    for b_lock in &BUCKETS {
        let mut b = b_lock.lock();
        b.drain_cr3_phys_range(
            cr3,
            phys_base,
            pages,
            |entry| match crate::proc::resolve_waitq_wake(entry.tid, entry.gen, WAIT_CANCELLED) {
                Some(maybe_cpu) => {
                    if let Some(cpu) = maybe_cpu {
                        if cpu < 64 {
                            ipi_mask |= 1u64 << cpu;
                        }
                    }
                    true
                }
                None => false,
            },
        );
    }
    if ipi_mask != 0 {
        crate::proc::send_waitq_ipis(ipi_mask);
    }
}

/// `SYS_WAIT(addr, expected, deadline_ms)`:
/// Atomically compares `*addr == expected`; if equal and deadline has not
/// passed, parks the current thread until woken, timed out, or cancelled.
pub fn wait_word(
    frame: &crate::syscall::SyscallFrame,
    addr: u64,
    expected: u32,
    deadline_ms: u64,
) -> u64 {
    crate::lock_src::assert_unlocked_for_sleep("wait_word");
    let Some((key, bucket_idx, cr3)) = resolve_key(addr, false) else {
        return WAIT_ERR;
    };
    let Some((tid, gen)) = crate::proc::prepare_waitq_park(frame) else {
        return WAIT_ERR;
    };

    let parked = {
        let mut bucket = BUCKETS[bucket_idx].lock();
        // Re-validate the VA->PA mapping while holding the bucket lock, before
        // touching physical memory or enqueueing: another CPU may have unmapped
        // the PTE and run `cancel_cr3_phys_range` between `resolve_key` and
        // acquiring `bucket`, in which case parking would strand the waiter.
        let still_mapped = match vmm::walk(cr3, addr) {
            Some(m) => {
                let attrs = m.attrs();
                attrs.present() && attrs.user() && (m.phys & !(vmm::PAGE_SIZE - 1)) == key.phys_page
            }
            None => false,
        };
        if !still_mapped {
            return WAIT_CANCELLED;
        }
        // Kernel identity-maps usable physical RAM; both `resolve_key` and the
        // re-walk above verified `addr` is user-accessible and 4-byte aligned,
        // so `phys_page + offset` is a valid 4-byte aligned physical word.
        let word_ptr = (key.phys_page + key.offset as u64) as *const AtomicU32;
        let current = unsafe { (*word_ptr).load(Ordering::Acquire) };
        if current != expected {
            return WAIT_DIFFERED;
        }
        if deadline_ms != 0 && crate::syscall::clock_ms_now() >= deadline_ms {
            return WAIT_TIMED_OUT;
        }
        if !bucket.push(WaitEntry { key, tid, gen, cr3 }) {
            return WAIT_ERR;
        }
        if !crate::proc::commit_waitq_park(tid, bucket_idx as u8, gen, deadline_ms) {
            let _ = bucket.remove_tid_gen(tid, gen);
            false
        } else {
            true
        }
    };

    if !parked {
        return WAIT_CANCELLED;
    }
    crate::proc::return_to_scheduler_pub();
}

/// `SYS_WAKE(addr, count)`:
/// Wakes up to `count` threads waiting on the writable 32-bit word at `addr`.
/// Bounded to a single bucket lock, at most `count` live wakes, and at most one
/// reschedule IPI per distinct target CPU.
pub fn wake_word(addr: u64, count: u64) -> u64 {
    let Some((key, bucket_idx, _cr3)) = resolve_key(addr, true) else {
        return WAIT_ERR;
    };
    if count == 0 {
        return 0;
    }
    let mut ipi_mask = 0u64;
    let woken = {
        let mut bucket = BUCKETS[bucket_idx].lock();
        bucket.pop_matching(key, count, |entry| {
            match crate::proc::resolve_waitq_wake(entry.tid, entry.gen, WAIT_WOKEN) {
                Some(maybe_cpu) => {
                    if let Some(cpu) = maybe_cpu {
                        if cpu < 64 {
                            ipi_mask |= 1u64 << cpu;
                        }
                    }
                    true
                }
                None => false,
            }
        })
    };
    if ipi_mask != 0 {
        crate::proc::send_waitq_ipis(ipi_mask);
    }
    woken
}

/// Stage E4c1: wake up to `count` threads waiting on the word `key` names,
/// for a kernel writer that already resolved the word to its physical
/// address: the joinable thread-exit control word (Stage E5b,
/// `thread_kernel::live::Live::wake_control_key`). Same order as
/// `wake_word`: the bucket lock (rank 1), `sched.runq` (rank 3) inside it
/// per woken thread, the bucket lock dropped before any reschedule IPI.
/// Never called with `sched.runq` held.
pub(crate) fn wake_key(key: WaitKey, count: u64) -> u64 {
    if count == 0 {
        return 0;
    }
    let bucket_idx = waitq_model::bucket_index(key);
    let mut ipi_mask = 0u64;
    let woken = {
        let mut bucket = BUCKETS[bucket_idx].lock();
        bucket.pop_matching(key, count, |entry| {
            match crate::proc::resolve_waitq_wake(entry.tid, entry.gen, WAIT_WOKEN) {
                Some(maybe_cpu) => {
                    if let Some(cpu) = maybe_cpu {
                        if cpu < 64 {
                            ipi_mask |= 1u64 << cpu;
                        }
                    }
                    true
                }
                None => false,
            }
        })
    };
    if ipi_mask != 0 {
        crate::proc::send_waitq_ipis(ipi_mask);
    }
    woken
}
