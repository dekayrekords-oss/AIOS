//! Port lifetime: the pure reclamation state machine.
//!
//! # Why this is a separate module
//!
//! Every decision about *when a port dies* is a decision about counters, and
//! counters are exactly the thing that cannot be tested through a serial port.
//! This module holds those decisions and nothing else: no `crate::`
//! dependencies, no allocator, no locks, no architecture. That is the same
//! bargain `sched_model.rs` and `sync_diag.rs` strike, and for the same reason —
//! so `xtask/src/ipc_lifetime_tests.rs` can compile *this exact file* into the
//! host crate and drive it from real threads under real barriers, rather than
//! testing a paraphrase of the rules.
//!
//! What is deliberately **not** here: the message queue, the `Vec`s, the
//! scheduler, the lock. Those are `ipc.rs` and `proc.rs`. This module decides
//! *whether an object is still reachable*; `ipc.rs` drops the queue's memory
//! when this module says it is unreachable, and returns the id to the free
//! list. Keeping the decision separate from the destruction is what makes the
//! decision testable without a use-after-free to observe.
//!
//! # The invariant
//!
//! A port is unreachable when **all three** counters are zero:
//!
//! | Counter | Taken by | Released by |
//! |---|---|---|
//! | `refs` | one per live handle in any process's table | that handle's close, or the holder's `reap` |
//! | `waiters` | one per thread parked in `sched_block_on` | that thread being woken, exiting, or killed |
//! | `ops` | one per in-flight operation between resolve and act | the operation completing |
//!
//! Two of these three (`refs`, `waiters`) existed before `ops` did, and the
//! omission is the defect this module exists to make impossible to repeat. The
//! `ops` counter is what makes *authorization* and *use* one atomic step: a
//! handle resolves to a port id under the lock, and the queue it names is not
//! allowed to die during the gap before the operation touches it. Without it,
//! resolve-and-use is a probe/release/act/reacquire sequence, and the id can be
//! recycled onto a different object in the gap — the check was made about one
//! port and the access lands on another.
//!
//! # Why the counters are saturating
//!
//! Every arithmetic op here saturates rather than wrapping or panicking. A
//! counter that wrapped would silently turn "many holders" into "no holders"
//! and reclaim a live port; one that panicked in the kernel would take down a
//! CPU holding the scheduler lock. Saturating arithmetic fails in the safe
//! direction: a count can be too high, never too low, and too high only means
//! the port is not reclaimed yet.
//!
//! An *underflow* is a different matter and is treated as a defect signal
//! rather than clamped: `release_*` on a slot that is not live is refused and
//! reports `Reclaim::No`, so an unmatched release is visible to a test instead
//! of being absorbed into a silent no-op.

/// Ports the registry can hold at once.
///
/// Fixed rather than grown, for the same reason `sched_model::RunQueue` is
/// fixed: the registry is touched from `close_handle` and `reap`, where
/// allocating would be a fault-in-a-fault. It is far above `MAX_PROCS`, so
/// exhaustion is not reachable by any program here — but it is a *defined*
/// refusal (`"port table full"`) rather than an abort, because a kernel that
/// cannot answer "no" is a kernel that hangs.
pub const MAX_PORTS: usize = 256;

/// Whether a slot holds a port.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Life {
    /// No port. The id may be handed out again.
    Free,
    /// A port exists. Its queue has not been dropped.
    Live,
}

/// One registry slot's lifetime counters.
///
/// `PartialEq`/`Eq` so a test can assert one slot's counters equal another's,
/// which is how the reclamation tests compare a slot against the state that
/// would have meant a use-after-free.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Slot {
    pub life: Life,
    /// Live handles naming this port, across all processes.
    pub refs: usize,
    /// Threads parked in `sched_block_on` on this port.
    pub waiters: usize,
    /// Operations between a successful resolve and the access it authorizes.
    pub ops: usize,
    /// Monotonic per-slot stamp, bumped on every creation.
    ///
    /// Not consulted by any decision here — it exists so a test can tell
    /// "this id still names the object I validated" from "this id was recycled
    /// onto a different object". That distinction is the whole content of the
    /// id-reuse hazard, and without a stamp it is invisible.
    pub stamp: u64,
}

/// What a release decided about the object.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Reclaim {
    /// Something still holds the port. Nothing was destroyed.
    No,
    /// The port became unreachable at this release. The caller must now drop
    /// the queue's memory and return the id to the free list.
    ///
    /// Returned rather than performed, so the decision is testable without a
    /// destructor to observe, and so exactly one place in `ipc.rs` owns the
    /// destruction.
    Yes,
}

/// The port lifetime state machine. No locks: the caller serializes.
#[derive(Clone, Debug)]
pub struct LifetimeTable {
    slots: [Slot; MAX_PORTS],
    /// Ids whose port was reclaimed, LIFO, for reuse.
    free_ids: [u64; MAX_PORTS],
    free_len: usize,
    next_id: u64,
    live: usize,
    peak_live: usize,
    created: u64,
    reclaimed: u64,
    /// Lifetime high-water mark of in-flight operations. A test asserts it
    /// returns to zero across a balanced workload, because a leaked `ops` is a
    /// port that can never be reclaimed — and a leak is silent.
    ops_outstanding: usize,
}

impl LifetimeTable {
    pub const fn new() -> Self {
        const EMPTY: Slot = Slot {
            life: Life::Free,
            refs: 0,
            waiters: 0,
            ops: 0,
            stamp: 0,
        };
        LifetimeTable {
            slots: [EMPTY; MAX_PORTS],
            free_ids: [0; MAX_PORTS],
            free_len: 0,
            next_id: 1,
            live: 0,
            peak_live: 0,
            created: 0,
            reclaimed: 0,
            ops_outstanding: 0,
        }
    }

    /// Slot index for a port id, or `None` if the id is not in range.
    ///
    /// Ids are 1-based and dense, which is what lets a bare subtraction index
    /// the array. `0` is deliberately not a port: it is `INVALID_HANDLE` on the
    /// handle side, and a syscall that passes it must be told "invalid port"
    /// rather than silently naming slot 0.
    pub fn index_of(port_id: u64) -> Option<usize> {
        port_id.checked_sub(1).map(|v| v as usize)
    }

    /// The counters for a live port, or `None` if nothing lives there.
    pub fn lookup(&self, port_id: u64) -> Option<Slot> {
        let i = Self::index_of(port_id)?;
        let s = self.slots.get(i)?;
        (s.life == Life::Live).then_some(*s)
    }

    /// True when `port_id` names a port that still exists.
    pub fn is_live(&self, port_id: u64) -> bool {
        self.lookup(port_id).is_some()
    }

    /// The creation stamp for an id, live or not.
    ///
    /// Exists for tests that must distinguish a validated id from a recycled
    /// one. Both are "live"; only the stamp says whether they are the same
    /// object.
    #[cfg(test)]
    pub fn stamp_of(&self, port_id: u64) -> Option<u64> {
        Self::index_of(port_id)
            .and_then(|i| self.slots.get(i))
            .map(|s| s.stamp)
    }

    /// True when nothing holds the port: no handles, no waiters, no in-flight
    /// operations.
    ///
    /// The single definition of unreachable. `settle` is its only caller, which
    /// is what makes this the *one* reclamation decision rather than several
    /// functions that each hold a subtly different opinion.
    pub fn is_unreachable(&self, port_id: u64) -> bool {
        self.lookup(port_id)
            .is_some_and(|s| s.refs == 0 && s.waiters == 0 && s.ops == 0)
    }

    /// Create a port and return its id.
    ///
    /// Starts with all three counters at zero. That is deliberate and is the
    /// reason `create_port_handle` must install the owner's handle in the *same*
    /// critical section: a port that exists with nothing holding it is
    /// unreachable, and the next release anywhere would reclaim it.
    pub fn create(&mut self) -> Result<u64, &'static str> {
        let id = if self.free_len > 0 {
            self.free_len -= 1;
            self.free_ids[self.free_len]
        } else {
            if self.slots.iter().all(|s| s.life == Life::Live) {
                return Err("port table full");
            }
            let id = self.next_id;
            self.next_id = self.next_id.wrapping_add(1);
            id
        };
        let i = Self::index_of(id).ok_or("port id out of range")?;
        let prev = self.slots[i].stamp;
        self.slots[i] = Slot {
            life: Life::Live,
            refs: 0,
            waiters: 0,
            ops: 0,
            stamp: prev.wrapping_add(1),
        };
        self.live += 1;
        self.peak_live = self.peak_live.max(self.live);
        self.created += 1;
        Ok(id)
    }

    /// Take one handle reference.
    pub fn add_ref(&mut self, port_id: u64) -> Result<(), &'static str> {
        let s = self.slot_mut(port_id).ok_or("port not found")?;
        s.refs = s.refs.saturating_add(1);
        Ok(())
    }

    /// Release one handle reference, reclaiming if that was the last one.
    pub fn release_ref(&mut self, port_id: u64) -> Reclaim {
        let Some(s) = self.slot_mut(port_id) else {
            return Reclaim::No;
        };
        s.refs = s.refs.saturating_sub(1);
        self.settle(port_id)
    }

    /// Record a thread parked on the port.
    #[cfg(test)]
    pub fn add_waiter(&mut self, port_id: u64) -> Result<(), &'static str> {
        let s = self.slot_mut(port_id).ok_or("port not found")?;
        s.waiters = s.waiters.saturating_add(1);
        Ok(())
    }

    /// Record a waiter leaving, reclaiming if that was the last one.
    pub fn release_waiter(&mut self, port_id: u64) -> Reclaim {
        let Some(s) = self.slot_mut(port_id) else {
            return Reclaim::No;
        };
        s.waiters = s.waiters.saturating_sub(1);
        self.settle(port_id)
    }

    /// Begin an operation that has validated authority and is about to act.
    ///
    /// This is the transient reference. It is taken under the same lock that
    /// performed the authorization and it is what stops the port from dying
    /// before the access lands. Holding it across a lock release is safe *and*
    /// necessary: the whole point is to span the gap where the lock is not held.
    pub fn begin_op(&mut self, port_id: u64) -> Result<(), &'static str> {
        let s = self.slot_mut(port_id).ok_or("port not found")?;
        s.ops = s.ops.saturating_add(1);
        self.ops_outstanding = self.ops_outstanding.saturating_add(1);
        Ok(())
    }

    /// End an operation, reclaiming if it was the last reference of any kind.
    pub fn end_op(&mut self, port_id: u64) -> Reclaim {
        let Some(s) = self.slot_mut(port_id) else {
            return Reclaim::No;
        };
        s.ops = s.ops.saturating_sub(1);
        self.ops_outstanding = self.ops_outstanding.saturating_sub(1);
        self.settle(port_id)
    }

    /// Convert an operation reference into a waiter reference.
    ///
    /// Used by the blocking receive: the caller validated the port, decided to
    /// park on it, and must not hold both. Doing this as a *conversion* rather
    /// than release-then-acquire is what closes the window in which a port with
    /// a thread committed to parking on it counts zero references — the window
    /// the old "release, then re-acquire" park left open, and the reason a
    /// parked receiver could be stranded by a concurrent final close.
    pub fn op_becomes_waiter(&mut self, port_id: u64) -> Result<(), &'static str> {
        // Scoped so the slot borrow ends before the table-level counter is
        // touched: `ops_outstanding` is a whole-table invariant and must agree
        // with the sum of the per-slot `ops`, so it is updated here rather than
        // derived, and a stale copy of it is the bug this ordering prevents.
        {
            let s = self.slot_mut(port_id).ok_or("port not found")?;
            if s.ops == 0 {
                return Err("no operation to convert");
            }
            s.ops -= 1;
            s.waiters = s.waiters.saturating_add(1);
        }
        self.ops_outstanding = self.ops_outstanding.saturating_sub(1);
        Ok(())
    }

    /// **The single reclamation decision.**
    ///
    /// Called from every release path and nowhere else. Returns `Yes` exactly
    /// once per port: the release that observes all three counters at zero.
    /// `ipc.rs` turns that into "drop the queue, free the id".
    fn settle(&mut self, port_id: u64) -> Reclaim {
        if !self.is_unreachable(port_id) {
            return Reclaim::No;
        }
        let i = Self::index_of(port_id).expect("a live id is in range");
        // Keep `stamp` and the id; drop only the liveness. A stamp that resets
        // would make two different objects on one id indistinguishable to a
        // test, which is the confusion this field exists to prevent.
        self.slots[i].life = Life::Free;
        self.live = self.live.saturating_sub(1);
        self.reclaimed += 1;
        // The id returns to the free list only here, and only for a port that
        // was unreachable. That is the entire id-reuse guarantee: no id is ever
        // handed out again while an operation, a handle, or a waiter can still
        // name it.
        self.push_free(port_id);
        Reclaim::Yes
    }

    /// Force-destroy regardless of handles and waiters.
    ///
    /// Handles become stale, which is the defined outcome a caller observes as
    /// `"port closed"` and can tell from `"stale handle"`. It refuses while an
    /// operation is in flight: a CPU that has validated authority and not yet
    /// touched the queue is *using* the object, and dropping it underneath that
    /// CPU is a use-after-free that no surviving counter can prevent, because
    /// the counter that would prevent it lives in the object being freed.
    pub fn force_reclaim(&mut self, port_id: u64) -> Result<Reclaim, &'static str> {
        let i = Self::index_of(port_id).ok_or("port not found")?;
        let Some(s) = self.slots.get(i) else {
            return Err("port not found");
        };
        if s.life != Life::Live {
            return Err("port not found");
        }
        if s.ops != 0 {
            return Err("port busy");
        }
        self.slots[i].life = Life::Free;
        self.live = self.live.saturating_sub(1);
        self.reclaimed += 1;
        self.push_free(port_id);
        Ok(Reclaim::Yes)
    }

    /// `(live, peak_live, created, reclaimed)`.
    ///
    /// The tuple is what a repeated-lifecycle test measures: cycles must
    /// return `live` to its baseline, which is the only way to tell a working
    /// reclamation path from a functional test that leaks.
    pub fn stats(&self) -> (usize, usize, u64, u64) {
        (self.live, self.peak_live, self.created, self.reclaimed)
    }

    /// Operations begun and not yet ended, across the whole table.
    #[cfg(test)]
    pub fn ops_outstanding(&self) -> usize {
        self.ops_outstanding
    }

    /// Every live port's counters, for a whole-machine invariant check.
    #[cfg(test)]
    pub fn live_slots(&self) -> impl Iterator<Item = (u64, Slot)> + '_ {
        self.slots
            .iter()
            .enumerate()
            .filter(|(_, s)| s.life == Life::Live)
            .map(|(i, s)| (i as u64 + 1, *s))
    }

    fn push_free(&mut self, port_id: u64) {
        if self.free_len < MAX_PORTS {
            self.free_ids[self.free_len] = port_id;
            self.free_len += 1;
        }
    }

    fn slot_mut(&mut self, port_id: u64) -> Option<&mut Slot> {
        let i = Self::index_of(port_id)?;
        let s = self.slots.get_mut(i)?;
        (s.life == Life::Live).then_some(s)
    }
}

impl Default for LifetimeTable {
    fn default() -> Self {
        Self::new()
    }
}
