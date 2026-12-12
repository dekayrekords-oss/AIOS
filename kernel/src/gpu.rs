//! Phase 18: GPU multitenancy.
//!
//! GPU scheduling and memory budgeting per-agent. This is a stub that
//! tracks GPU memory allocations per UID and enforces a simple quota.

#![allow(dead_code)]

use alloc::collections::BTreeMap;
use alloc::string::String;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicU64, Ordering};

const DEFAULT_GPU_BUDGET: u64 = 64 * 1024 * 1024; // 64 MiB

static NEXT_GPU_ID: AtomicU64 = AtomicU64::new(1);

/// A GPU memory allocation.
pub struct GpuAllocation {
    pub id: u64,
    pub uid: u64,
    pub size: u64,
    pub tag: String,
}

/// GPU scheduler state.
pub struct GpuScheduler {
    allocations: BTreeMap<u64, GpuAllocation>,
    budgets: BTreeMap<u64, u64>, // uid -> bytes allowed
}

impl GpuScheduler {
    const fn new() -> Self {
        Self {
            allocations: BTreeMap::new(),
            budgets: BTreeMap::new(),
        }
    }

    pub fn set_budget(&mut self, uid: u64, bytes: u64) {
        self.budgets.insert(uid, bytes);
    }

    pub fn allocate(&mut self, uid: u64, size: u64, tag: &str) -> Result<u64, &'static str> {
        let budget = self
            .budgets
            .get(&uid)
            .copied()
            .unwrap_or(DEFAULT_GPU_BUDGET);
        let used: u64 = self
            .allocations
            .values()
            .filter(|a| a.uid == uid)
            .map(|a| a.size)
            .sum();
        if used + size > budget {
            return Err("gpu budget exceeded");
        }
        let id = NEXT_GPU_ID.fetch_add(1, Ordering::SeqCst);
        self.allocations.insert(
            id,
            GpuAllocation {
                id,
                uid,
                size,
                tag: String::from(tag),
            },
        );
        Ok(id)
    }

    pub fn dealloc(&mut self, id: u64) -> bool {
        self.allocations.remove(&id).is_some()
    }

    pub fn used(&self, uid: u64) -> u64 {
        self.allocations
            .values()
            .filter(|a| a.uid == uid)
            .map(|a| a.size)
            .sum()
    }
}

struct GpuWrapper(UnsafeCell<GpuScheduler>);
unsafe impl Sync for GpuWrapper {}

static GPU: GpuWrapper = GpuWrapper(UnsafeCell::new(GpuScheduler::new()));

fn gpu() -> &'static mut GpuScheduler {
    unsafe { &mut *GPU.0.get() }
}

pub fn init() {
    crate::kprintln!(
        "Phase 18: GPU multitenancy initialized (default budget {} MiB)",
        DEFAULT_GPU_BUDGET / (1024 * 1024)
    );
}

pub fn allocate(uid: u64, size: u64, tag: &str) -> Result<u64, &'static str> {
    gpu().allocate(uid, size, tag)
}

pub fn status() {
    let g = gpu();
    crate::kprintln!("GPU allocations: {}", g.allocations.len());
    for (id, alloc) in &g.allocations {
        crate::kprintln!(
            "  [{}] uid={} size={} tag={}",
            id,
            alloc.uid,
            alloc.size,
            alloc.tag
        );
    }
}
