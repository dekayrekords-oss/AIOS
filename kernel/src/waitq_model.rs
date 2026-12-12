//! Pure, host-testable wait-queue data structures and single-completion rules
//! for `SYS_WAIT` and `SYS_WAKE`.
//!
//! No `crate::` dependencies and no allocator: `xtask/src/waitq_tests.rs`
//! compiles this exact file on the host.

/// Number of hash buckets (power of two).
pub const WAITQ_BUCKETS: usize = 8;

/// Fixed slot capacity per bucket (strictly exceeds `proc::MAX_THREADS = 32`
/// so a single hot word can park every user thread without allocating).
pub const BUCKET_CAP: usize = 48;

/// Page size (4 KiB).
pub const PAGE_SIZE: u64 = 4096;

/// `SYS_WAIT` return codes (`ROBOTICS_BUS_SPEC.md` §3.5).
pub const WAIT_WOKEN: u64 = 0;
pub const WAIT_DIFFERED: u64 = 1;
pub const WAIT_TIMED_OUT: u64 = 2;
pub const WAIT_CANCELLED: u64 = 3;
pub const WAIT_ERR: u64 = u64::MAX;

/// Wait key: physical 4 KiB page + 4-byte aligned offset within that page.
///
/// Shared regions mapped at different virtual addresses in publisher and
/// subscriber resolve to the same physical frame and offset, so waiters and
/// wakers meet on the same key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WaitKey {
    pub phys_page: u64,
    pub offset: u16,
}

impl WaitKey {
    pub const fn new(phys_addr: u64) -> Self {
        Self {
            phys_page: phys_addr & !(PAGE_SIZE - 1),
            offset: (phys_addr & (PAGE_SIZE - 1)) as u16,
        }
    }
}

/// Deterministic bucket hash in `0..WAITQ_BUCKETS`.
pub const fn bucket_index(key: WaitKey) -> usize {
    let x = key.phys_page ^ ((key.offset as u64) << 12);
    let h = x.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    ((h ^ (h >> 32)) as usize) & (WAITQ_BUCKETS - 1)
}

/// Validate a userspace `u32` futex word pointer (`addr`):
/// must be non-zero, 4-byte aligned, and `[addr, addr + 4)` strictly within
/// `[user_min, user_top]`. Because `addr` is 4-byte aligned, `[addr, addr+4)`
/// never crosses a 4 KiB page boundary.
pub const fn validate_word_addr(addr: u64, user_min: u64, user_top: u64) -> bool {
    if addr < user_min || (addr & 3) != 0 {
        return false;
    }
    match addr.checked_add(3) {
        Some(end) => end <= user_top,
        None => false,
    }
}

/// One queued waiter inside a [`BucketQueue`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WaitEntry {
    pub key: WaitKey,
    pub tid: u16,
    pub gen: u64,
    pub cr3: u64,
}

/// Fixed-capacity FIFO wait queue for one hash bucket.
pub struct BucketQueue {
    len: usize,
    entries: [Option<WaitEntry>; BUCKET_CAP],
}

impl BucketQueue {
    pub const fn new() -> Self {
        Self {
            len: 0,
            entries: [None; BUCKET_CAP],
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    fn remove_at(&mut self, idx: usize) {
        for j in idx..(self.len - 1) {
            self.entries[j] = self.entries[j + 1];
        }
        self.entries[self.len - 1] = None;
        self.len -= 1;
    }

    /// Push `entry`, replacing any stale prior entry belonging to the same `tid`.
    pub fn push(&mut self, entry: WaitEntry) -> bool {
        let mut i = 0;
        while i < self.len {
            if self.entries[i].map(|e| e.tid == entry.tid).unwrap_or(false) {
                self.remove_at(i);
            } else {
                i += 1;
            }
        }
        if self.len >= BUCKET_CAP {
            return false;
        }
        self.entries[self.len] = Some(entry);
        self.len += 1;
        true
    }

    /// Remove the entry matching `(tid, gen)`. Returns true if found.
    pub fn remove_tid_gen(&mut self, tid: u16, gen: u64) -> bool {
        for i in 0..self.len {
            if let Some(e) = self.entries[i] {
                if e.tid == tid && e.gen == gen {
                    self.remove_at(i);
                    return true;
                }
            }
        }
        false
    }

    /// Pop matching entries for `key` in FIFO order until `count` live wakes
    /// succeed (as reported by `wake_fn(entry) -> bool`) or the queue ends.
    /// Stale entries for which `wake_fn` returns `false` are discarded without
    /// consuming `count`.
    pub fn pop_matching<F>(&mut self, key: WaitKey, count: u64, mut wake_fn: F) -> u64
    where
        F: FnMut(WaitEntry) -> bool,
    {
        if count == 0 {
            return 0;
        }
        let mut woken = 0u64;
        let mut i = 0;
        while i < self.len && woken < count {
            if let Some(e) = self.entries[i] {
                if e.key == key {
                    self.remove_at(i);
                    if wake_fn(e) {
                        woken += 1;
                    }
                    continue;
                }
            }
            i += 1;
        }
        woken
    }

    /// Remove all entries mapped in `cr3` whose physical page lies inside
    /// `[phys_base, phys_base + pages * 4096)` and pass each to `cancel_fn`.
    pub fn drain_cr3_phys_range<F>(
        &mut self,
        cr3: u64,
        phys_base: u64,
        pages: u64,
        mut cancel_fn: F,
    ) -> u64
    where
        F: FnMut(WaitEntry) -> bool,
    {
        if cr3 == 0 || pages == 0 {
            return 0;
        }
        let phys_end = phys_base.saturating_add(pages.saturating_mul(PAGE_SIZE));
        let mut cancelled = 0u64;
        let mut i = 0;
        while i < self.len {
            if let Some(e) = self.entries[i] {
                if e.cr3 == cr3 && e.key.phys_page >= phys_base && e.key.phys_page < phys_end {
                    self.remove_at(i);
                    if cancel_fn(e) {
                        cancelled += 1;
                    }
                    continue;
                }
            }
            i += 1;
        }
        cancelled
    }
}

/// Pure single-completion tracker modeling a parked thread's `waitq_active` /
/// `waitq_gen` transition under `sched.runq`. Used by host tests to exhaustively
/// verify single-completion across `wake`, `timeout`, `cancel`, and `kill`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompletionEvent {
    Wake,
    Timeout,
    Cancel,
    Kill,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WaitSlotState {
    pub active: bool,
    pub gen: u64,
    pub completions: u32,
    pub outcome: Option<u64>,
    pub killed: bool,
}

impl WaitSlotState {
    pub const fn parked(gen: u64) -> Self {
        Self {
            active: true,
            gen,
            completions: 0,
            outcome: None,
            killed: false,
        }
    }

    pub fn try_complete(&mut self, gen: u64, ev: CompletionEvent) -> bool {
        if !self.active || self.gen != gen {
            return false;
        }
        self.active = false;
        self.completions += 1;
        match ev {
            CompletionEvent::Wake => self.outcome = Some(WAIT_WOKEN),
            CompletionEvent::Timeout => self.outcome = Some(WAIT_TIMED_OUT),
            CompletionEvent::Cancel => self.outcome = Some(WAIT_CANCELLED),
            CompletionEvent::Kill => {
                self.outcome = None;
                self.killed = true;
            }
        }
        true
    }
}
