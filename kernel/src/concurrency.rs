//! Phase 16: concurrency MVP.
//!
//! Kernel threads and per-service async task queues. The Phase 3 scheduler
//! was cooperative round-robin; Phase 16 adds true thread creation and a
//! simple async task queue for driver services.

#![allow(dead_code)]

use crate::mm;

use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

static NEXT_TID: AtomicU64 = AtomicU64::new(1);

/// A kernel thread TCB (thread control block).
pub struct Thread {
    pub tid: u64,
    pub pid: u16,
    pub name: alloc::string::String,
    pub stack_base: u64,
    pub stack_pages: u64,
    pub state: ThreadState,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ThreadState {
    Runnable,
    Blocked,
    Exited(u64),
}

/// An async task (for per-service event loops).
pub struct Task {
    pub id: u64,
    pub name: alloc::string::String,
    pub state: TaskState,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TaskState {
    Pending,
    Ready,
    Running,
    Done,
}

static NEXT_TASK_ID: AtomicU64 = AtomicU64::new(1);

struct ConcurrencyState {
    threads: Vec<Thread>,
    tasks: Vec<Task>,
}

impl ConcurrencyState {
    const fn new() -> Self {
        Self {
            threads: Vec::new(),
            tasks: Vec::new(),
        }
    }

    fn spawn_thread(&mut self, pid: u16, name: &str) -> (u64, u64) {
        let tid = NEXT_TID.fetch_add(1, Ordering::SeqCst);
        let stack_pages = 64;
        let stack_base = mm::pmm_alloc(stack_pages).unwrap_or(0);
        let thread = Thread {
            tid,
            pid,
            name: alloc::string::String::from(name),
            stack_base,
            stack_pages,
            state: ThreadState::Runnable,
        };
        self.threads.push(thread);
        (tid, stack_base)
    }

    fn create_task(&mut self, name: &str) -> u64 {
        let id = NEXT_TASK_ID.fetch_add(1, Ordering::SeqCst);
        self.tasks.push(Task {
            id,
            name: alloc::string::String::from(name),
            state: TaskState::Pending,
        });
        id
    }

    fn thread_count(&self) -> usize {
        self.threads.len()
    }

    fn task_count(&self) -> usize {
        self.tasks.len()
    }
}

use core::cell::UnsafeCell;

struct ConcurrencyWrapper(UnsafeCell<ConcurrencyState>);
unsafe impl Sync for ConcurrencyWrapper {}

static STATE: ConcurrencyWrapper = ConcurrencyWrapper(UnsafeCell::new(ConcurrencyState::new()));

fn state() -> &'static mut ConcurrencyState {
    unsafe { &mut *STATE.0.get() }
}

/// Spawn a kernel thread. Returns (tid, stack_base).
pub fn spawn_thread(pid: u16, name: &str) -> (u64, u64) {
    state().spawn_thread(pid, name)
}

/// Create an async task for a service event loop.
pub fn create_task(name: &str) -> u64 {
    state().create_task(name)
}

/// Initialize the concurrency subsystem.
pub fn init() {
    crate::kprintln!("Phase 16: concurrency MVP initialized (threads + async tasks)");
}

/// Print thread/task status.
pub fn status() {
    let s = state();
    crate::kprintln!("threads ({}):", s.thread_count());
    for t in &s.threads {
        crate::kprintln!("  [{}] pid={} {} state={:?}", t.tid, t.pid, t.name, t.state);
    }
    crate::kprintln!("async tasks ({}):", s.task_count());
    for t in &s.tasks {
        crate::kprintln!("  [{}] {} state={:?}", t.id, t.name, t.state);
    }
}
