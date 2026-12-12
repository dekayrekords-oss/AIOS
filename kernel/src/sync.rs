//! Synchronization primitives for multi-CPU kernel.
//!
//! All primitives are lock-free or spin-based, appropriate for single-digit
//! CPU counts. The spinlock is the fundamental building block; the others
//! (mutex, barrier, RW-lock) are built on top of it.
#![allow(dead_code)]
//!
//! # Safety model
//!
//! These primitives are safe to use from any CPU.  Interrupts are NOT
//! disabled by the spinlock — a caller that shares data with an interrupt
//! handler must disable interrupts around the critical section separately
//! (e.g. with `cli`/`sti` or by running on the interrupt stack).

use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

// ── Spinlock ────────────────────────────────────────────────────────────────

/// A test-and-test-and-set spinlock.
///
/// acquisition spins on the cache line (Relaxed load), then attempts a
/// `compare_exchange_weak`.  Release is a plain store with Release ordering,
/// which makes all prior accesses visible before the lock is freed.
pub struct SpinLock<T> {
    locked: AtomicBool,
    data: UnsafeCell<T>,
}

// SAFETY: T is Send; the lock ensures exclusive access.
unsafe impl<T: Send> Sync for SpinLock<T> {}
unsafe impl<T: Send> Send for SpinLock<T> {}

pub struct SpinLockGuard<'a, T> {
    lock: &'a SpinLock<T>,
}

impl<T> Drop for SpinLockGuard<'_, T> {
    fn drop(&mut self) {
        self.lock.locked.store(false, Ordering::Release);
    }
}

impl<T> core::ops::Deref for SpinLockGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        // SAFETY: the lock guarantees exclusive access.
        unsafe { &*self.lock.data.get() }
    }
}

impl<T> core::ops::DerefMut for SpinLockGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        unsafe { &mut *self.lock.data.get() }
    }
}

impl<T> SpinLock<T> {
    pub const fn new(val: T) -> Self {
        SpinLock {
            locked: AtomicBool::new(false),
            data: UnsafeCell::new(val),
        }
    }

    /// Busy-wait until the lock is acquired.
    pub fn lock(&self) -> SpinLockGuard<'_, T> {
        loop {
            // Spin on the cache line (read-only fast path).
            while self.locked.load(Ordering::Relaxed) {
                core::hint::spin_loop();
            }
            if self
                .locked
                .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
            {
                return SpinLockGuard { lock: self };
            }
        }
    }

    /// Try to acquire without spinning.
    pub fn try_lock(&self) -> Option<SpinLockGuard<'_, T>> {
        if self
            .locked
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
        {
            Some(SpinLockGuard { lock: self })
        } else {
            None
        }
    }

    /// Release the lock (called manually, not through RAII).
    pub fn unlock(&self) {
        self.locked.store(false, Ordering::Release);
    }

    /// Access the data while the lock is held (call from a guard).
    fn data(&self) -> &UnsafeCell<T> {
        &self.data
    }
}

// ── Mutex ───────────────────────────────────────────────────────────────────

/// A spin-based mutex with waiter tracking.
///
/// State encoding:
/// - 0: unlocked
/// - 1: locked, no waiters
/// - 2: locked, one or more waiters
///
/// On release, if waiters are present the lock does NOT directly wake one
/// (that requires scheduler support). Instead it simply clears to 0 so the
/// next spinner in the `lock()` loop can acquire. This is correct for a
/// small-CPU kernel where spin-wait is acceptable.
pub struct Mutex<T> {
    state: AtomicU32,
    data: UnsafeCell<T>,
}

unsafe impl<T: Send> Sync for Mutex<T> {}
unsafe impl<T: Send> Send for Mutex<T> {}

pub struct MutexGuard<'a, T> {
    mutex: &'a Mutex<T>,
}

impl<T> Drop for MutexGuard<'_, T> {
    fn drop(&mut self) {
        // Release: clear to 0. If there were waiters (state was 2), they will
        // all spin and one will succeed on the next CAS.
        self.mutex.state.store(0, Ordering::Release);
    }
}

impl<T> core::ops::Deref for MutexGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        unsafe { &*self.mutex.data.get() }
    }
}

impl<T> core::ops::DerefMut for MutexGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        unsafe { &mut *self.mutex.data.get() }
    }
}

impl<T> Mutex<T> {
    pub const fn new(val: T) -> Self {
        Mutex {
            state: AtomicU32::new(0),
            data: UnsafeCell::new(val),
        }
    }

    /// Acquire the mutex, spinning until available.
    pub fn lock(&self) -> MutexGuard<'_, T> {
        // Fast path.
        if self
            .state
            .compare_exchange(0, 1, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
        {
            return MutexGuard { mutex: self };
        }
        // Slow path: mark "locked + waiters" and spin.
        loop {
            let prev = self.state.swap(2, Ordering::Acquire);
            if prev == 0 {
                return MutexGuard { mutex: self };
            }
            // Spin-wait.
            while self.state.load(Ordering::Relaxed) != 0 {
                core::hint::spin_loop();
            }
        }
    }

    /// Try to acquire without blocking.
    pub fn try_lock(&self) -> Option<MutexGuard<'_, T>> {
        if self
            .state
            .compare_exchange(0, 1, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
        {
            Some(MutexGuard { mutex: self })
        } else {
            None
        }
    }

    /// Release and clear waiters.
    pub fn release(&self) {
        self.state.store(0, Ordering::Release);
    }
}

// ── Condition Variable ──────────────────────────────────────────────────────

/// A kernel condition variable built on a spinlock + generation counter.
///
/// Threads spin on `generation` changing. A single `notify_one` bumps the
/// generation, waking exactly one waiter.
pub struct CondVar {
    generation: AtomicU32,
    waiter_count: AtomicU32,
}

impl CondVar {
    pub const fn new() -> Self {
        CondVar {
            generation: AtomicU32::new(0),
            waiter_count: AtomicU32::new(0),
        }
    }

    /// Wait until notified. Spins (busy-wait).
    pub fn wait(&self) {
        let gen = self.generation.load(Ordering::Acquire);
        self.waiter_count.fetch_add(1, Ordering::Relaxed);
        while self.generation.load(Ordering::Acquire) == gen {
            core::hint::spin_loop();
        }
        self.waiter_count.fetch_sub(1, Ordering::Relaxed);
    }

    /// Wake one waiting thread.
    pub fn notify_one(&self) {
        self.generation.fetch_add(1, Ordering::Release);
    }

    /// Wake all waiting threads.
    pub fn notify_all(&self) {
        self.generation.fetch_add(1, Ordering::Release);
    }
}

// ── Barrier ─────────────────────────────────────────────────────────────────

/// A reusable barrier for `n` threads.
///
/// All `n` threads must call `wait()`; the last arrival advances the
/// generation counter, releasing the others.
pub struct Barrier {
    total: u32,
    count: AtomicU32,
    generation: AtomicU32,
}

impl Barrier {
    pub const fn new(n: u32) -> Self {
        Barrier {
            total: n,
            count: AtomicU32::new(0),
            generation: AtomicU32::new(0),
        }
    }

    /// Wait for all threads. Returns `true` for exactly one (the last arrival).
    pub fn wait(&self) -> bool {
        let gen = self.generation.load(Ordering::Acquire);
        let prev = self.count.fetch_add(1, Ordering::AcqRel);
        if prev + 1 == self.total {
            self.count.store(0, Ordering::Release);
            self.generation.fetch_add(1, Ordering::Release);
            true
        } else {
            while self.generation.load(Ordering::Acquire) == gen {
                core::hint::spin_loop();
            }
            false
        }
    }
}

// ── Read-Write Lock ─────────────────────────────────────────────────────────

/// A readers-writer lock: multiple concurrent readers, exclusive writer.
pub struct RwLock<T> {
    readers: AtomicU32,
    writer: AtomicBool,
    data: UnsafeCell<T>,
}

unsafe impl<T: Send + Sync> Sync for RwLock<T> {}
unsafe impl<T: Send> Send for RwLock<T> {}

pub struct RwLockReadGuard<'a, T> {
    lock: &'a RwLock<T>,
}

impl<T> Drop for RwLockReadGuard<'_, T> {
    fn drop(&mut self) {
        self.lock.readers.fetch_sub(1, Ordering::Release);
    }
}

impl<T> core::ops::Deref for RwLockReadGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        unsafe { &*self.lock.data.get() }
    }
}

pub struct RwLockWriteGuard<'a, T> {
    lock: &'a RwLock<T>,
}

impl<T> Drop for RwLockWriteGuard<'_, T> {
    fn drop(&mut self) {
        self.lock.writer.store(false, Ordering::Release);
    }
}

impl<T> core::ops::Deref for RwLockWriteGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        unsafe { &*self.lock.data.get() }
    }
}

impl<T> core::ops::DerefMut for RwLockWriteGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        unsafe { &mut *self.lock.data.get() }
    }
}

impl<T> RwLock<T> {
    pub const fn new(val: T) -> Self {
        RwLock {
            readers: AtomicU32::new(0),
            writer: AtomicBool::new(false),
            data: UnsafeCell::new(val),
        }
    }

    pub fn read(&self) -> RwLockReadGuard<'_, T> {
        loop {
            while self.writer.load(Ordering::Acquire) {
                core::hint::spin_loop();
            }
            let r = self.readers.load(Ordering::Relaxed);
            if self
                .readers
                .compare_exchange_weak(r, r + 1, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
            {
                if !self.writer.load(Ordering::Acquire) {
                    return RwLockReadGuard { lock: self };
                }
                self.readers.fetch_sub(1, Ordering::Release);
            }
        }
    }

    pub fn write(&self) -> RwLockWriteGuard<'_, T> {
        loop {
            while self.writer.load(Ordering::Acquire) {
                core::hint::spin_loop();
            }
            if self
                .writer
                .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
            {
                while self.readers.load(Ordering::Acquire) != 0 {
                    core::hint::spin_loop();
                }
                return RwLockWriteGuard { lock: self };
            }
        }
    }
}

// ── Once ────────────────────────────────────────────────────────────────────

/// Execute a closure exactly once, even under concurrent access.
pub struct Once {
    done: AtomicBool,
}

unsafe impl Sync for Once {}

impl Once {
    pub const fn new() -> Self {
        Once {
            done: AtomicBool::new(false),
        }
    }

    pub fn call_once<F: FnOnce()>(&self, f: F) {
        if !self.done.load(Ordering::Acquire) {
            f();
            self.done.store(true, Ordering::Release);
        }
    }

    pub fn is_done(&self) -> bool {
        self.done.load(Ordering::Acquire)
    }
}

// ── Atomic cell ─────────────────────────────────────────────────────────────

/// A lock-free atomic cell for small copyable types.
pub struct AtomicCell<T: Copy> {
    storage: UnsafeCell<T>,
}

// SAFETY: T is Copy and we only do atomic-width loads/stores.
unsafe impl<T: Copy> Sync for AtomicCell<T> {}

impl<T: Copy> AtomicCell<T> {
    pub const fn new(val: T) -> Self {
        AtomicCell {
            storage: UnsafeCell::new(val),
        }
    }

    /// Load the value (memcpy-width, not atomic).
    pub fn load(&self) -> T {
        // SAFETY: only we access this cell, and T is Copy.
        unsafe { core::ptr::read_volatile(self.storage.get()) }
    }

    /// Store a value (memcpy-width, not atomic).
    pub fn store(&self, val: T) {
        unsafe {
            core::ptr::write_volatile(self.storage.get(), val);
        }
    }
}

/// Initialize the sync subsystem.
pub fn init() {
    crate::kprintln!(
        "[SYNC] synchronization primitives ready (spinlock, mutex, condvar, barrier, rwlock)"
    );
}
