//! Kernel capability handles and IPC (Phase 2b).
//!
//! Each process owns a handle table mapping opaque `Handle` values to kernel
//! objects. Handles carry rights that the syscall gate checks before every
//! operation. The first objects are IPC ports — kernel-managed FIFO message
//! queues that let user processes talk to each other or to kernel drivers.

use crate::proc;
use alloc::vec::Vec;
use core::cell::UnsafeCell;

/// Capability rights for handle operations.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct Rights(u16);
impl Rights {
    pub const READ: Self = Self(1 << 0);
    pub const WRITE: Self = Self(1 << 1);
    pub const GRANT: Self = Self(1 << 3);
    pub const IPC: Self = Self(1 << 2);
    pub const ALL: Self = Self(0xFFFF);
    pub const fn empty() -> Self {
        Self(0)
    }
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
    pub const fn bits(self) -> u16 {
        self.0
    }

    /// The union of two rights sets.
    ///
    /// `const` so an owning process's full right set can be written as a
    /// constant and used in a `const` grant mask, which is what makes
    /// "created ports are send+receive+grant" a single named fact rather than
    /// a bitwise expression repeated at each site.
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Build a rights set from raw bits, as a grant mask arrives from Ring 3.
    ///
    /// Every bit is preserved rather than filtered against a known set: the
    /// reduction in [`HandleTable::duplicate`] and `proc::grant_port_handle`
    /// intersects this with the granter's actual rights, so an unknown bit
    /// simply reduces away to nothing. Masking here instead would turn
    /// "ask for something impossible" into "silently get something smaller",
    /// which is the wrong place to discover it.
    pub const fn from_bits(bits: u16) -> Self {
        Self(bits)
    }
}

impl core::ops::BitAnd for Rights {
    type Output = Rights;
    fn bitand(self, rhs: Rights) -> Self {
        Rights(self.0 & rhs.0)
    }
}

impl core::ops::BitOr for Rights {
    type Output = Rights;
    fn bitor(self, rhs: Rights) -> Self {
        Rights(self.0 | rhs.0)
    }
}

/// An opaque handle to a kernel object. Index into the owning process's table.
///
/// Packed as `(generation << HANDLE_SLOT_BITS) | (slot + 1)`: a 1-based slot in
/// the low bits so [`INVALID_HANDLE`] stays 0, the generation above it so a
/// value that outlives its allocation cannot name whatever later occupies the
/// slot. `proc::close_handle` still takes this `u64`.
pub type Handle = u64;
pub const INVALID_HANDLE: Handle = 0;
pub const MAX_HANDLES: usize = 64;

/// Bits of a handle reserved for the slot index.
///
/// `MAX_HANDLES` is 64, and slots are encoded as `slot + 1`, so 7 bits cover
/// every slot with room for the never-issued 0. The remaining high bits carry
/// the generation, which is what makes a stale handle distinguishable.
const HANDLE_SLOT_BITS: u32 = 7;

/// 1-based slot bits encoded in `handle`. 0 if `handle` is invalid.
pub fn handle_slot(handle: Handle) -> u32 {
    (handle & ((1u64 << HANDLE_SLOT_BITS) - 1)) as u32
}

/// Slot generation encoded in `handle`. 0 for a handle that carries none.
pub fn handle_generation(handle: Handle) -> u32 {
    (handle >> HANDLE_SLOT_BITS) as u32
}

/// Kinds of kernel objects that can be referenced by a handle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum ObjectKind {
    #[default]
    None,
    Port,
    Process,
    Memory,
    File,
}

/// One slot in a process handle table.
#[derive(Clone, Copy, Default)]
pub struct HandleEntry {
    pub kind: ObjectKind,
    pub object_id: u64,
    pub rights: Rights,
    generation: u32,
}

/// Per-process handle table.
pub struct HandleTable {
    entries: [HandleEntry; MAX_HANDLES],
    next_id: u64,
}

impl HandleTable {
    pub const fn new() -> Self {
        HandleTable {
            entries: [HandleEntry {
                kind: ObjectKind::None,
                object_id: 0,
                rights: Rights::empty(),
                generation: 0,
            }; MAX_HANDLES],
            next_id: 1,
        }
    }

    /// Pack a slot index and its generation into one caller-visible handle.
    ///
    /// The slot occupies the low bits so `get`/`close` can index directly; the
    /// generation rides along so a stale value is distinguishable from a live
    /// one. `Handle` is `u64` and `MAX_HANDLES` is 64, so the split is
    /// lossless with room to spare for the generation.
    fn encode(slot: usize, generation: u32) -> Handle {
        // Generation starts at 1, so a fresh slot's handle is never 0 and can
        // never collide with `INVALID_HANDLE`.
        (((generation as u64) << HANDLE_SLOT_BITS) | (slot as u64 + 1)) as Handle
    }

    /// Split a handle back into `(slot, generation)`, rejecting anything that
    /// does not have the shape of a handle this table could have produced.
    fn decode(handle: Handle) -> Result<(usize, u32), &'static str> {
        if handle == INVALID_HANDLE {
            return Err("invalid handle");
        }
        // The generation is a u32 above the 7 slot bits. Bits outside that
        // 39-bit packed width are not alternate encodings of a live handle.
        if handle >> (HANDLE_SLOT_BITS + 32) != 0 {
            return Err("invalid handle");
        }
        let slot_bits = handle & ((1u64 << HANDLE_SLOT_BITS) - 1);
        // Slot 0 is encoded as 0, which no allocation ever produces, so it
        // cannot be confused with a valid handle.
        if slot_bits == 0 {
            return Err("invalid handle");
        }
        let generation = (handle >> HANDLE_SLOT_BITS) as u32;
        if generation == 0 {
            return Err("invalid handle");
        }
        Ok((slot_bits as usize - 1, generation))
    }

    /// True when two handles name the same slot, regardless of generation.
    ///
    /// Exists so a test can assert that it really did provoke slot reuse — the
    /// precondition for the ABA — without also assuming the generation is
    /// present. Testing `a == b` would be self-fulfilling: with the fix the
    /// handles differ by design, and without it they are identical, so that
    /// comparison would pass in exactly the broken case.
    pub fn same_slot(a: Handle, b: Handle) -> bool {
        let mask = (1u64 << HANDLE_SLOT_BITS) - 1;
        (a & mask) != 0 && (a & mask) == (b & mask)
    }

    pub fn allocate(&mut self, kind: ObjectKind, rights: Rights) -> Option<Handle> {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        self.allocate_with_object(kind, id, rights)
    }

    /// Allocate a handle naming a **specific** object rather than a fresh one.
    ///
    /// This is what makes a grant a grant: the receiver gets a handle into
    /// *their own* table, in *their own* generation sequence, pointing at the
    /// port the granter named. Nothing about the granter's table is reachable
    /// through it, and the receiver cannot name any other object with it.
    ///
    /// Everything else — slot search, generation advance, the wrap-skip — is
    /// deliberately the same code [`Self::allocate`] uses, so a granted handle
    /// is indistinguishable from a created one in every respect that matters
    /// (staleness, reuse, `INVALID_HANDLE` avoidance).
    pub fn allocate_with_object(
        &mut self,
        kind: ObjectKind,
        object_id: u64,
        rights: Rights,
    ) -> Option<Handle> {
        for (i, entry) in self.entries.iter_mut().enumerate() {
            if entry.kind == ObjectKind::None {
                entry.kind = kind;
                entry.object_id = object_id;
                entry.rights = rights;
                // Advance the generation *after* deciding this is the slot's
                // new occupant, so the handle we mint cannot match a previous
                // allocation of the same slot even if the table is recycled
                // many times over one boot.
                entry.generation = entry.generation.wrapping_add(1);
                if entry.generation == 0 {
                    // Wrapped past u32::MAX. Skip 0 rather than mint a handle
                    // that `decode` would reject, and rather than hand out a
                    // generation that aliases an ancient one.
                    entry.generation = 1;
                }
                return Some(Self::encode(i, entry.generation));
            }
        }
        None
    }

    pub fn get(&self, handle: Handle, rights: Rights) -> Result<&HandleEntry, &'static str> {
        let (idx, generation) = Self::decode(handle)?;
        if idx >= self.entries.len() {
            return Err("handle out of range");
        }
        let entry = &self.entries[idx];
        if entry.kind == ObjectKind::None {
            return Err("handle not allocated");
        }
        // The load-bearing check. Without it, a handle kept across a close
        // would silently address whatever now occupies the slot, with that
        // object's rights — a stale identifier targeting a new object.
        if entry.generation != generation {
            return Err("stale handle");
        }
        if !entry.rights.contains(rights) {
            return Err("insufficient rights");
        }
        Ok(entry)
    }

    pub fn close(&mut self, handle: Handle) -> Result<(), &'static str> {
        let (idx, generation) = Self::decode(handle)?;
        if idx >= self.entries.len() {
            return Err("handle out of range");
        }
        let entry = &self.entries[idx];
        // A name for a slot that is already free names nothing: closing it again
        // is a caller bug, and reporting success would hide it.
        if entry.kind == ObjectKind::None {
            return Err("handle not allocated");
        }
        // Refuse to close a slot that has moved on. Otherwise a stale close
        // would retire somebody else's live object.
        if entry.generation != generation {
            return Err("stale handle");
        }
        // The generation is deliberately *not* reset: leaving it in place is
        // what makes the next allocation of this slot mint a different handle.
        self.entries[idx].kind = ObjectKind::None;
        self.entries[idx].rights = Rights::empty();
        self.entries[idx].object_id = 0;
        Ok(())
    }

    /// Second name for the same kernel object, rights attenuated to `rights`.
    ///
    /// `rights` must be a non-empty subset of the source handle's rights.
    /// Excess bits are rejected rather than silently masked: a caller that asks
    /// for WRITE on a READ-only name would otherwise get a working handle for
    /// something else entirely, and the mistake would surface as a policy hole
    /// rather than an error. See [`Self::reduce_rights`] for the one operation
    /// that *is* a mask.
    pub fn duplicate(&mut self, handle: Handle, rights: Rights) -> Result<Handle, &'static str> {
        let (kind, object_id) = {
            let entry = self.get(handle, Rights::empty())?;
            if rights.is_empty() {
                return Err("no rights to transfer");
            }
            if !entry.rights.contains(rights) {
                return Err("excess rights");
            }
            (entry.kind, entry.object_id)
        };
        // The same object_id, a different slot and generation: that is the whole
        // point of a duplicate, and why it cannot go through `allocate`.
        self.allocate_with_object(kind, object_id, rights)
            .ok_or("handle table full")
    }

    /// Invalidate every live name in this table for `object_id`.
    ///
    /// Subsequent `get`/`close` of those packed handles fail: their slot is
    /// free, and a name for a free slot is rejected as unallocated. Names in
    /// other tables are not walked (no process-table scan in this slice).
    pub fn revoke(&mut self, object_id: u64) -> Result<(), &'static str> {
        if object_id == 0 {
            return Err("invalid object");
        }
        let mut n = 0usize;
        for i in 0..MAX_HANDLES {
            if self.entries[i].kind != ObjectKind::None && self.entries[i].object_id == object_id {
                // Same shape as `close`, and deliberately not a generation bump
                // here: the advance happens when the slot is next allocated, so
                // a handle kept across a reuse is rejected as stale either way.
                self.entries[i].kind = ObjectKind::None;
                self.entries[i].rights = Rights::empty();
                self.entries[i].object_id = 0;
                n += 1;
            }
        }
        if n == 0 {
            Err("object not found")
        } else {
            Ok(())
        }
    }

    /// Intra-table move used when [`transfer`] is given the same table twice.
    fn move_handle(&mut self, handle: Handle, rights: Rights) -> Result<Handle, &'static str> {
        let (kind, object_id) = {
            let entry = self.get(handle, Rights::empty())?;
            if rights.is_empty() {
                return Err("no rights to transfer");
            }
            if !entry.rights.contains(rights) {
                return Err("excess rights");
            }
            (entry.kind, entry.object_id)
        };
        // Take the new name *before* releasing the old one, so a full table
        // leaves the source untouched. The source slot is still occupied during
        // the search, so the new name cannot land on it and steal its own row.
        let new = self
            .allocate_with_object(kind, object_id, rights)
            .ok_or("handle table full")?;
        self.close(handle)?;
        Ok(new)
    }

    pub fn count(&self) -> usize {
        self.entries
            .iter()
            .filter(|e| e.kind != ObjectKind::None)
            .count()
    }

    /// Narrow an existing entry's rights in place.
    ///
    /// Reduction only — rights can be taken away, never added. Used by the
    /// kernel when it hands a process an endpoint with a deliberately limited
    /// policy, so that path goes through the same reduction a user grant does
    /// rather than a private one.
    pub fn reduce_rights(&mut self, handle: Handle, to: Rights) -> Result<(), &'static str> {
        let (idx, generation) = Self::decode(handle)?;
        if idx >= self.entries.len() {
            return Err("handle out of range");
        }
        let entry = &mut self.entries[idx];
        if entry.kind == ObjectKind::None {
            return Err("handle not allocated");
        }
        if entry.generation != generation {
            return Err("stale handle");
        }
        entry.rights = entry.rights & to;
        if entry.rights.is_empty() {
            return Err("reduction would leave no rights");
        }
        Ok(())
    }

    /// The handle naming `object_id` with exactly `kind`.
    ///
    /// Returns the *caller-visible* handle (slot plus generation), not the slot
    /// index, so the value can be handed straight back to `get`/`close`.
    ///
    /// Port and shared-memory ids come from independent namespaces and may
    /// legitimately coincide. A port lookup must therefore match the object kind
    /// as well as the id; returning an earlier Memory handle would make a valid
    /// port capability unusable (and could hand an unrelated object to a caller
    /// that trusted the lookup's contract).
    pub fn find_naming_kind(&self, object_id: u64, kind: ObjectKind) -> Option<Handle> {
        self.entries
            .iter()
            .enumerate()
            .find(|(_, e)| e.kind == kind && e.object_id == object_id)
            .map(|(i, e)| Self::encode(i, e.generation))
    }

    /// The `object_id`s of every live entry of `kind`.
    ///
    /// Used by `reap` to release a departing process's port references before
    /// its table is discarded. Without it the table could simply be dropped and
    /// the references lost, leaving every count wrong.
    pub fn entries_naming_object_kind(&self, kind: ObjectKind) -> impl Iterator<Item = u64> + '_ {
        self.entries
            .iter()
            .filter(move |e| e.kind == kind)
            .map(|e| e.object_id)
    }

    /// How many live entries name `object_id`.
    ///
    /// Deliberately counts *entries*, not distinct objects, and does not look
    /// at rights: it answers "how many references exist", which is what port
    /// lifetime and revocation reasoning needs.
    pub fn count_naming(&self, object_id: u64) -> usize {
        self.entries
            .iter()
            .filter(|e| e.kind != ObjectKind::None && e.object_id == object_id)
            .count()
    }
}

/// Move `handle` from `src` to `dst` with attenuated `rights`.
///
/// Transactional: on failure neither table is changed. On success the source
/// name is gone and `dst` holds the only name, same `object_id`, requested
/// rights. Requested rights must be a non-empty subset of the source.
pub fn transfer(
    src: &mut HandleTable,
    handle: Handle,
    dst: &mut HandleTable,
    rights: Rights,
) -> Result<Handle, &'static str> {
    if core::ptr::eq(src, dst) {
        return src.move_handle(handle, rights);
    }
    let (kind, object_id) = {
        let entry = src.get(handle, Rights::empty())?;
        if rights.is_empty() {
            return Err("no rights to transfer");
        }
        if !entry.rights.contains(rights) {
            return Err("excess rights");
        }
        (entry.kind, entry.object_id)
    };
    // Allocate in the destination *first*: a full table must leave both tables
    // untouched, and the source name has to stay live until that is known.
    let new = dst
        .allocate_with_object(kind, object_id, rights)
        .ok_or("handle table full")?;
    // Cannot fail: `get` above just resolved this name as live and unexpired.
    src.close(handle)?;
    Ok(new)
}

// ---------------------------------------------------------------------------
// IPC message queues
// ---------------------------------------------------------------------------

pub const MAX_MSG_SIZE: usize = 256;

#[derive(Clone, Debug)]
pub struct Message {
    pub id: u64,
    pub sender: u16,
    /// `proc::pid_pack(sender)` at send time: pid + process generation.
    pub sender_id: u64,
    pub data: Vec<u8>,
}

struct MessageQueue {
    messages: Vec<Message>,
    capacity: usize,
    next_seq: u64,
}

impl MessageQueue {
    fn new(capacity: usize) -> Self {
        MessageQueue {
            messages: Vec::with_capacity(capacity),
            capacity,
            next_seq: 1,
        }
    }
    fn push(&mut self, sender: u16, sender_id: u64, data: &[u8]) -> Result<u64, &'static str> {
        if data.len() > MAX_MSG_SIZE {
            return Err("message too large");
        }
        if self.messages.len() >= self.capacity {
            return Err("queue full");
        }
        let id = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1);
        self.messages.push(Message {
            id,
            sender,
            sender_id,
            data: data.to_vec(),
        });
        Ok(id)
    }
    fn pop(&mut self) -> Option<Message> {
        if self.messages.is_empty() {
            None
        } else {
            Some(self.messages.remove(0))
        }
    }
    fn is_empty(&self) -> bool {
        self.messages.is_empty()
    }
    /// Consume a message id without queueing a message: used when a send was
    /// handed directly to a blocked receiver instead.
    fn next_id(&mut self) -> Result<u64, &'static str> {
        let id = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1);
        Ok(id)
    }
}

// ---------------------------------------------------------------------------
// Global IPC registry
// ---------------------------------------------------------------------------
//
// **Guarded by the scheduler lock** (`proc::lock_sched`), not a lock of its own.
// See `CLINE_IPC_FINDINGS.md` section I6.5 for why, and I6.6 for the unguarded
// `UnsafeCell` this replaces: the registry used to have *no* synchronization at
// all, which was already a latent SMP race, and adding a refcount underneath it
// would have turned that into a use-after-free.
//
// **Lifetime.** The *decision* about when a port dies lives in
// [`crate::ipc_lifetime`], which holds no allocator, no lock and no `crate:`
// dependency so the same file can be compiled into the host test crate and
// driven by real threads. This module owns only the thing that decision cannot
// own: the queue's memory. The split is deliberate — the decision is the part
// with the races in it, and separating it is what makes it testable without a
// use-after-free to observe.
//
// **Three references, not two.** A port is held by a live handle (`refs`), by a
// thread parked on it (`waiters`), and by an operation that has resolved a
// handle and not yet finished acting on the queue (`ops`). The third is what
// makes authorization and use one step: without it, resolve-then-use drops the
// lock in between and the id can be recycled onto a different port, so the
// rights were checked against one object and the access lands on another.
//
// **Reclamation never hands a live object's id to a new object.** `free_slots`
// only receives an id whose queue has been dropped, which only happens at a
// release that observed all three counters at zero. Handle generations cover
// the slot; this covers the object.

/// One registry slot: the queue, and nothing else.
///
/// The counters are **not** mirrored here. They live only in
/// [`crate::ipc_lifetime::LifetimeTable`], and a second copy would be a second
/// source of truth that could disagree with the first — which is precisely the
/// class of bug this refactor exists to remove, not to reintroduce one layer
/// down. Every count query below reads the table; every count mutation goes
/// through the table and then, if the table said the port died, drops the queue
/// here.
struct PortSlot {
    queue: Option<MessageQueue>,
}

pub(crate) struct IpcState {
    /// Queue storage, indexed by `port_id - 1`.
    slots: Vec<PortSlot>,
    /// The counters and the reclamation decision.
    ///
    /// The single authority for liveness. `slots` holds memory; this holds the
    /// answer to "may that memory go?". The two are only ever changed together,
    /// in `create`, `apply` and `force_reclaim`.
    life: crate::ipc_lifetime::LifetimeTable,
}

impl IpcState {
    pub(crate) fn index_of(port_id: u64) -> Option<usize> {
        crate::ipc_lifetime::LifetimeTable::index_of(port_id)
    }

    /// The counters for a live port, or `None` if nothing lives there.
    pub(crate) fn counts(&self, port_id: u64) -> Option<crate::ipc_lifetime::Slot> {
        self.life.lookup(port_id)
    }

    pub(crate) fn slot(&self, port_id: u64) -> Option<&PortSlot> {
        // Both halves must agree the port is live. Checking only
        // `queue.is_some()` would tolerate a slot whose queue outlived its
        // lifetime entry, which is the shape a half-applied reclaim takes.
        if !self.life.is_live(port_id) {
            return None;
        }
        let i = Self::index_of(port_id)?;
        self.slots.get(i).filter(|s| s.queue.is_some())
    }

    pub(crate) fn slot_mut(&mut self, port_id: u64) -> Option<&mut PortSlot> {
        if !self.life.is_live(port_id) {
            return None;
        }
        let i = Self::index_of(port_id)?;
        self.slots.get_mut(i).filter(|s| s.queue.is_some())
    }

    /// Take one handle reference. Callers hold the scheduler lock.
    pub fn add_ref(&mut self, port_id: u64) -> Result<(), &'static str> {
        self.life.add_ref(port_id)?;
        self.require_queue(port_id)
    }

    /// Release one handle reference, reclaiming if nothing holds the port.
    /// Returns `true` when this release reclaimed the port.
    pub fn release_ref(&mut self, port_id: u64) -> bool {
        let d = self.life.release_ref(port_id);
        self.apply(port_id, d)
    }

    /// Record a thread parked on the port.
    pub fn add_waiter(&mut self, port_id: u64) -> Result<(), &'static str> {
        self.life.add_waiter(port_id)?;
        self.require_queue(port_id)
    }

    /// Record a waiter leaving. Returns `true` if that freed the port.
    pub fn release_waiter(&mut self, port_id: u64) -> bool {
        let d = self.life.release_waiter(port_id);
        self.apply(port_id, d)
    }

    /// Begin an operation that has validated authority and is about to act.
    ///
    /// The transient reference. Taken under the lock that performed the
    /// authorization and released after the access, so the queue cannot be
    /// reclaimed in between. Holding it across a lock release is the point.
    pub fn begin_op(&mut self, port_id: u64) -> Result<(), &'static str> {
        self.life.begin_op(port_id)?;
        self.require_queue(port_id)
    }

    /// End an operation, reclaiming if it was the last reference of any kind.
    pub fn end_op(&mut self, port_id: u64) -> bool {
        let d = self.life.end_op(port_id);
        self.apply(port_id, d)
    }

    /// Hand an operation's reference to a thread that is parking on the port.
    ///
    /// A conversion, not a release followed by an acquire. See
    /// [`crate::ipc_lifetime::LifetimeTable::op_becomes_waiter`] for why the gap
    /// between the two matters.
    pub fn op_becomes_waiter(&mut self, port_id: u64) -> Result<(), &'static str> {
        self.life.op_becomes_waiter(port_id)?;
        self.require_queue(port_id)
    }

    /// Drop the queue if nothing holds it. Callers hold the scheduler lock.
    ///
    /// **The single reclamation point.** Deliberately allocation-free and
    /// syscall-free: it must not be able to block, because it runs on
    /// `close_handle` and `reap`, where blocking would be a deadlock.
    ///
    /// The *decision* belongs to [`crate::ipc_lifetime`]; this is only the
    /// destruction it authorises. It takes no decision of its own, so the
    /// source guard pinning "reclaim needs no handles and no waiters" has one
    /// place to look and cannot be satisfied by a second opinion.
    pub fn maybe_reclaim(&mut self, port_id: u64) -> bool {
        self.life.is_unreachable(port_id) && self.apply(port_id, crate::ipc_lifetime::Reclaim::Yes)
    }

    /// Force-destroy regardless of references. The caller has already woken
    /// any waiters, so none is left blocked on a slot with no queue.
    ///
    /// Refuses with `"port busy"` while an operation is in flight, so an
    /// explicit close cannot free a queue another CPU is midway through using.
    pub(crate) fn force_reclaim(&mut self, port_id: u64) -> Result<(), &'static str> {
        let d = self.life.force_reclaim(port_id)?;
        let freed = self.apply(port_id, d);
        debug_assert!(freed, "force_reclaim decided to keep the port");
        Ok(())
    }

    pub(crate) fn create(&mut self, capacity: usize) -> Result<u64, &'static str> {
        let id = self.life.create()?;
        let fresh = PortSlot {
            queue: Some(MessageQueue::new(capacity)),
        };
        match Self::index_of(id) {
            Some(idx) if idx < self.slots.len() => self.slots[idx] = fresh,
            Some(_) => self.slots.push(fresh),
            None => return Err("port id out of range"),
        }
        Ok(id)
    }

    /// Act on a reclamation decision: drop the queue if the port died.
    ///
    /// The one place that frees a queue. Every release funnels through here, so
    /// no path frees a queue without the table having decided it unreachable,
    /// and no path decides it without freeing.
    fn apply(&mut self, port_id: u64, decision: crate::ipc_lifetime::Reclaim) -> bool {
        if decision != crate::ipc_lifetime::Reclaim::Yes {
            return false;
        }
        // `Yes` is reported exactly once per port, so the id is known in range.
        // Dropping the `Vec<Message>` here returns every message buffer to the
        // allocator, under the scheduler lock, at the one point that may.
        if let Some(i) = Self::index_of(port_id) {
            if let Some(slot) = self.slots.get_mut(i) {
                slot.queue = None;
            }
        }
        true
    }

    /// Confirm the queue half still exists for a live port.
    ///
    /// A count taken against a slot with no queue would be a reference to
    /// nothing, so the two halves are cross-checked at every acquisition rather
    /// than trusted to stay in step.
    fn require_queue(&self, port_id: u64) -> Result<(), &'static str> {
        let i = Self::index_of(port_id).ok_or("port not found")?;
        match self.slots.get(i) {
            Some(s) if s.queue.is_some() => Ok(()),
            _ => Err("port not found"),
        }
    }
}

struct IpcWrapper(UnsafeCell<IpcState>);
unsafe impl Sync for IpcWrapper {}

static IPCCELL: IpcWrapper = IpcWrapper(UnsafeCell::new(IpcState {
    slots: Vec::new(),
    life: crate::ipc_lifetime::LifetimeTable::new(),
}));

/// The registry state. **Callers must already hold the scheduler lock.**
pub(crate) fn ipc_state() -> &'static mut IpcState {
    unsafe { &mut *IPCCELL.0.get() }
}

pub fn port_create() -> u64 {
    let _g = proc::lock_sched_pub();
    // `0` is the defined "no port" answer, so a full table is a refusal the
    // caller can observe rather than a silently wrapped id.
    ipc_state().create(16).unwrap_or(0)
}

/// Create a port with a specific queue capacity.
pub fn port_create_with_capacity(capacity: usize) -> u64 {
    let _g = proc::lock_sched_pub();
    ipc_state().create(capacity).unwrap_or(0)
}

/// True when `port_id` names a port that still exists.
///
/// Separate from `port_send`/`port_recv` succeeding, because authorization and
/// liveness are different questions: a caller can hold a perfectly valid handle
/// to a port that has since been closed, and "stale handle" and "closed port"
/// are different failures a caller may want to tell apart.
pub fn port_exists(port_id: u64) -> bool {
    let _g = proc::lock_sched_pub();
    ipc_state().life.is_live(port_id)
}

/// `(refs, waiters)` for `port_id`, or `None` if it does not exist.
///
/// The handle and waiter accounting, exposed so a test can assert it moved
/// rather than inferring it from the absence of an error.
pub fn port_counts(port_id: u64) -> Option<(usize, usize)> {
    let _g = proc::lock_sched_pub();
    ipc_state().counts(port_id).map(|c| (c.refs, c.waiters))
}

/// `(refs, waiters, ops)` for `port_id`, or `None` if it does not exist.
///
/// `ops` is the transient count: operations that have resolved a handle and not
/// yet finished acting on the queue. It is the counter whose absence made
/// resolve-then-use unsafe, so it is observable rather than internal.
pub fn port_counts_full(port_id: u64) -> Option<(usize, usize, usize)> {
    let _g = proc::lock_sched_pub();
    ipc_state()
        .counts(port_id)
        .map(|c| (c.refs, c.waiters, c.ops))
}

/// Take a handle reference to an existing port. Callers hold the scheduler lock.
pub(crate) fn port_add_ref(port_id: u64) -> Result<(), &'static str> {
    ipc_state().add_ref(port_id)
}

/// Release a handle reference. Returns `true` if that reclaimed the port.
pub(crate) fn port_release_ref(port_id: u64) -> bool {
    ipc_state().release_ref(port_id)
}

/// Take a reference that belongs to no process's handle table.
///
/// The manager-side pin [`crate::svcmgr`] needs to keep a service's target
/// ports alive between incarnations. Under this contract a port with zero
/// references is reclaimed by the very release that produced the zero, and a
/// crashed service's handles are exactly such a release: the reap retires the
/// last name on the port, the id is recycled, and the restart's re-grant then
/// names something that no longer exists. A registration that holds a pin owns
/// a name the incarnation cycle cannot take away.
///
/// Unlike [`port_add_ref`] this acquires the scheduler lock, because its caller
/// is control-plane code that does not already hold it.
pub fn port_pin(port_id: u64) -> Result<(), &'static str> {
    let _g = proc::lock_sched_pub();
    ipc_state().add_ref(port_id)
}

/// Release one [`port_pin`] reference. Returns `true` if that reclaimed the port.
pub fn port_unpin(port_id: u64) -> bool {
    let _g = proc::lock_sched_pub();
    ipc_state().release_ref(port_id)
}

/// Record a receiver parking on the port.
pub(crate) fn port_add_waiter(port_id: u64) -> Result<(), &'static str> {
    ipc_state().add_waiter(port_id)
}

/// Record a receiver leaving. Returns `true` if that freed the port.
pub(crate) fn port_release_waiter(port_id: u64) -> bool {
    ipc_state().release_waiter(port_id)
}

/// Begin an operation that has validated authority. Callers hold the lock.
pub(crate) fn port_begin_op(port_id: u64) -> Result<(), &'static str> {
    ipc_state().begin_op(port_id)
}

/// End an operation. Returns `true` if that reclaimed the port.
pub(crate) fn port_end_op(port_id: u64) -> bool {
    ipc_state().end_op(port_id)
}

/// Convert an operation reference into a waiter reference, for a parking recv.
pub(crate) fn port_op_becomes_waiter(port_id: u64) -> Result<(), &'static str> {
    ipc_state().op_becomes_waiter(port_id)
}

/// Pop the front message, but only when the receiver can hold it.
///
/// Callers hold the scheduler lock. This is the parking recv's re-check: a
/// message that arrived after the caller's first, unlocked look at the queue
/// has to be handed over inside the same critical section that would otherwise
/// park the thread, or the thread sleeps on a queue holding its own message.
///
/// `None` therefore means either "nothing queued" or "the front message is
/// larger than `max_len`"; the caller tells those apart with
/// [`Self::port_has_messages_locked`]. They must stay distinct because the
/// verdicts differ -- an empty queue is a wait, an oversized one is a refusal
/// that leaves the message queued for a better-matched receiver.
pub(crate) fn port_take_front_if_fits(port_id: u64, max_len: usize) -> Option<Message> {
    let slot = ipc_state().slot_mut(port_id)?;
    let queue = slot.queue.as_mut()?;
    if queue.messages.first()?.data.len() > max_len {
        return None;
    }
    queue.pop()
}

/// [`Self::port_has_messages`] with the lock already held.
pub(crate) fn port_has_messages_locked(port_id: u64) -> bool {
    match ipc_state().slot(port_id).and_then(|s| s.queue.as_ref()) {
        Some(q) => !q.is_empty(),
        None => false,
    }
}

/// Live ports, peak live ports, total created, total reclaimed.
///
/// The tuple is what Milestone 4 measures: repeated create/grant/close cycles
/// must leave `live` back at its baseline, which is the only way to tell a
/// working reclamation path from a functional test that leaks.
pub fn port_stats() -> (usize, usize, u64, u64) {
    let _g = proc::lock_sched_pub();
    ipc_state().life.stats()
}

/// Number of handles across all live processes that name `port_id`.
///
/// Used by the port lifetime rules to decide when a closed port's slot may be
/// released, and reported by the tests that assert revocation is visible.
pub fn port_refcount(port_id: u64) -> usize {
    crate::proc::handles_naming_port(port_id)
}

/// Close a port, discarding any pending messages, and wake every waiter.
pub fn port_close(port_id: u64) -> Result<(), &'static str> {
    // `0` is not a port at all, and is reported as such: `ipc.port_close_invalid`
    // pins that distinction, and it is a useful one -- "you named nothing" is a
    // different caller mistake from "that port is gone".
    if port_id == 0 {
        return Err("invalid port");
    }
    // Wake and reclaim in **one** critical section.
    //
    // The previous shape was probe → release → wake → re-acquire → reclaim, and
    // the gap was the defect: a receiver that parked after the wake walked the
    // wait list but before the reclaim was counted by neither, so the queue was
    // destroyed underneath a thread committed to sleeping on it. The id then
    // went back on the free list while that thread still named it.
    //
    // Holding the lock across the wake is safe because the wake is now
    // `wake_object_port_closed_locked` — the same work, minus its own
    // acquisition. The `place_and_notify` IPI it may send is sent with the lock
    // held, exactly as `wake_object` has always sent it; that was never the
    // hazard, the re-acquisition was.
    let mut sg = proc::lock_sched_pub();
    proc::wake_object_port_closed_locked(&mut sg, port_id);
    ipc_state().force_reclaim(port_id)
}

/// Times [`port_close_or_log`] found no port to close. Should stay at 0 outside
/// the case that induces one; a nonzero value means a handle table retired the
/// last name for a port the IPC state does not have -- the queue slot and any
/// message still in it then outlive every reachable reference to them.
static PORT_CLOSE_FAILURES: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

/// How many refusals [`port_close_or_log`] prints before going quiet. The tally
/// keeps counting; only the printing is bounded.
const PORT_CLOSE_FAILURE_LOG_LIMIT: u32 = 8;

/// [`PORT_CLOSE_FAILURES`]' tally. Consumed by `ipc.double_close_port`, which
/// is what makes it a channel rather than a word.
pub fn port_close_failures() -> u32 {
    PORT_CLOSE_FAILURES.load(core::sync::atomic::Ordering::Relaxed)
}

/// Close `port_id` and report a refusal instead of discarding it.
///
/// Register 1.31: both production callers of [`port_close`] drop the `Err`
/// because neither can push a failure onto its own caller at that point -- the
/// handle is already retired, or the syscall is already on its way out with the
/// sentinel. The reason still has to surface: `port_close` distinguishes
/// `"invalid port"` from `"port not found"`, and either one from those two
/// call sites is a disagreement between the handle table and the IPC state.
/// Printing happens after [`port_close`] has released the IPC lock.
pub fn port_close_or_log(port_id: u64) {
    if let Err(e) = port_close(port_id) {
        let n = PORT_CLOSE_FAILURES.fetch_add(1, core::sync::atomic::Ordering::Relaxed) + 1;
        if n <= PORT_CLOSE_FAILURE_LOG_LIMIT {
            crate::kprintln!("ipc: port {port_id} close refused: {e} (count={n})");
        }
    }
}

/// Number of pending messages on a port.
pub fn port_pending_count(port_id: u64) -> Result<usize, &'static str> {
    let _g = proc::lock_sched_pub();
    let slot = ipc_state().slot(port_id).ok_or("port not found")?;
    let queue = slot.queue.as_ref().ok_or("port not found")?;
    Ok(queue.messages.len())
}

/// Query the capacity of a port's queue.
pub fn port_capacity(port_id: u64) -> Result<usize, &'static str> {
    let _g = proc::lock_sched_pub();
    let slot = ipc_state().slot(port_id).ok_or("port not found")?;
    let queue = slot.queue.as_ref().ok_or("port not found")?;
    Ok(queue.capacity)
}

/// Recv waiters still armed on this port.
///
/// Read from the lifetime table, which is the only record of a waiter: a parked
/// receiver *is* a reference, so there is no second list to keep in step with it
/// and nothing stale to prune.
pub fn port_waiter_count(port_id: u64) -> usize {
    let _g = proc::lock_sched_pub();
    ipc_state().counts(port_id).map(|c| c.waiters).unwrap_or(0)
}

/// Send `data` to a port.
///
/// Rendezvous when a receiver is waiting: the message is copied straight into
/// that thread's recv slot by the wake itself, under the same lock acquisition
/// that found the waiter. Otherwise it is queued for the next `port_recv`.
///
/// Either way the message id returned is the one the queue would have
/// assigned, so a direct hand-off is indistinguishable from a queued send to
/// the caller.
///
/// Gate 6 contract decision, `docs/gate6-ipc-contract.md` §10: **send never
/// blocks**. A full queue is an immediate `Err("queue full")` from
/// `MessageQueue::push`, never a parked sender -- there is no reachable
/// "blocked sender" state in this design, and the battery asserts exactly
/// that in `ipc.full_queue_send_rejected`.
pub fn port_send(port_id: u64, sender: u16, data: &[u8]) -> Result<u64, &'static str> {
    if data.len() > MAX_MSG_SIZE {
        return Err("message too large");
    }
    if port_id == 0 {
        return Err("invalid port");
    }
    let mut sg = proc::lock_sched_pub();
    // Distinguish "never existed" from "existed and was closed". The two
    // slots are the same shape after reclamation, but the *caller-visible*
    // answers are not, and `ipc.send_to_closed_port` pins the wording.
    {
        let s = ipc_state();
        let i = IpcState::index_of(port_id).ok_or("invalid port")?;
        match s.slots.get(i) {
            Some(slot) if slot.queue.is_some() => {}
            Some(_) => return Err("port closed"),
            None => return Err("port not found"),
        }
    }
    // A pid with no process slot (a kernel-side test's forged sender) has no
    // generation to pack: it is identified by its bare pid.
    let ident = match crate::proc::pid_pack_locked(&mut sg, sender) {
        u64::MAX => u64::from(sender),
        packed => packed,
    };
    // Hand it over directly if somebody is waiting. The scheduler copies it into
    // the receiver's buffer as it resumes the receiver, which is the only moment
    // at which that buffer is addressable.
    //
    // **One critical section, start to finish.** This used to probe under the
    // registry lock, release it to call `wake_object` (which took the lock
    // itself), then re-acquire to touch the queue. Both sides of this merge hit
    // that gap independently: ours observed a 10,000-message cross-CPU stress
    // run silently skip a delivery ("expected=1042 got=1043", message 1042
    // permanently stuck) because a receiver registered in the gap after the
    // wake had already found nobody; theirs found the same window could let a
    // *different* CPU close the last handle, reclaim the queue and reuse the id
    // before the enqueue landed. The wake is now `wake_object_locked`, so the
    // whole decision is made under one acquisition and there is no window.
    if crate::proc::wake_object_locked(&mut sg, port_id, ident, data) {
        // Keep the queue's sequence numbers honest: a hand-off still consumes an
        // id, so ids stay monotonic and gap-free per port.
        let slot = ipc_state().slot_mut(port_id).ok_or("port closed")?;
        let queue = slot.queue.as_mut().ok_or("port closed")?;
        return queue.next_id();
    }
    let slot = ipc_state().slot_mut(port_id).ok_or("port not found")?;
    let queue = slot.queue.as_mut().ok_or("port closed")?;
    queue.push(sender, ident, data)
}

/// Pop a queued message, or report that the queue is empty.
///
/// Those are the only two outcomes: an empty queue is not an error, it is the
/// answer that tells the caller to park. Arming the wait and taking the port's
/// waiter reference happen in [`crate::proc::sched_block_on`], inside the same
/// critical section that publishes `blocked_on` — a reference taken *after* the
/// caller decided to park leaves a window in which the port looks unreachable
/// and can be reclaimed from under a thread that is about to sleep on it.
pub fn port_recv(port_id: u64) -> Option<Message> {
    let _g = proc::lock_sched_pub();
    let slot = ipc_state().slot_mut(port_id)?;
    slot.queue.as_mut()?.pop()
}

/// True when `port_id` names a live port with at least one queued message.
///
/// A closed or never-created port reads empty rather than erroring: this is a
/// poll, and the caller that wants the distinction asks [`port_exists`].
pub fn port_has_messages(port_id: u64) -> bool {
    let _g = proc::lock_sched_pub();
    port_has_messages_locked(port_id)
}

pub fn init() {
    crate::kprintln!("[IPC] capability handles + message queues ready");
}

/// Port-registry accounting: `(slots, live, created)`.
///
/// `slots` is the width of the queue vector, `live` the ports currently
/// reachable, and `created` how many ports have been made since boot. They are
/// three different numbers for two reasons. A reclaimed port keeps its vector
/// slot with `queue = None`, because the vector cannot shrink without
/// renumbering every live port — a port's id *is* its index — so `slots` is the
/// all-time high-water of ports open at once. And ids come back off a free list
/// before new ones are minted (see
/// [`crate::ipc_lifetime::LifetimeTable::create`]), so `created` counts ports,
/// not slots. Reporting only `created`, which `status` used to do, therefore
/// overstates how many ports are actually open.
pub fn port_table_stats() -> (usize, usize, u64) {
    let _g = proc::lock_sched_pub();
    let s = ipc_state();
    let (live, _, created, _) = s.life.stats();
    (s.slots.len(), live, created)
}

pub fn status() {
    let _g = proc::lock_sched_pub();
    let s = ipc_state();
    let total_msgs: usize = s
        .slots
        .iter()
        .filter_map(|sl| sl.queue.as_ref())
        .map(|q| q.messages.len())
        .sum();
    let (live, _, created, _) = s.life.stats();
    let slots = s.slots.len();
    // The prefix here is a contract, not just a log line. `xtask/src/soak.rs`
    // reads the leak counters by finding `" port(s), "`, and its own doc
    // comment states the kernel "emits `IPC: N port(s), M pending
    // message(s)`". `9c421b0` first printed `port(s) open, ... slot(s) ...
    // id(s) ...`, which contains no such token: the soak parsed nothing,
    // reported empty `ipc_ports`/`ipc_messages`, and still said `growth=ok`,
    // because "no counter grew" is trivially true when no counter was read.
    // Their `c618279`, on the same branch, repaired that; the fields therefore
    // go *after* the `pending message(s)` token, where the parser has already
    // stopped reading, and `xtask/src/source_guards.rs` keeps the two from
    // drifting apart again. Note that the first field's meaning changed with
    // this commit: it is open ports, not ids ever issued.
    //
    // The two trailing fields are the registry's shape rather than counters to
    // watch for growth. `created >= live` by construction, and the gap is
    // reclamation having returned ids to the free list — a widening gap is the
    // lifetime table working, not a leak. What the pair can catch is the two
    // halves of the registry disagreeing: `live > slots` would mean a port the
    // lifetime table counts as reachable has no queue storage, which is the
    // shape a half-applied create or reclaim takes.
    crate::kprintln!(
        "IPC: {} port(s), {} pending message(s) ({} slot(s) retained, {} id(s) issued)",
        live,
        total_msgs,
        slots,
        created
    );
}
