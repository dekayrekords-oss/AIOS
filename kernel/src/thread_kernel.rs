//! Kernel glue for syscalls 43-46. `dispatch_syscall` routes all four here
//! through `live::thread_syscall` (Stage D).
//!
//! `run` is the whole sequence, written once against the `Kernel` trait so
//! host tests drive the same code with a model that checks the lock order.
//! `live` implements the trait over `proc` and `mm` in the kernel build.
//!
//! - G0, a short scheduler guard: the caller's identity, from the scheduler.
//! - No guard and no pin: the register pre-gate and at most one
//!   `copy_from_user`. Stage E1: the copy comes before the pin, so a copy
//!   that faults and never returns cannot leave the address space pinned.
//! - No guard: the address-space pin, only for a call that walks. Taking it
//!   takes the scheduler lock itself.
//! - G1: identity again, the CPU policy (Stage E2), the group, the page walk
//!   under the pin, `trap`; for an accepted set-TLS, the FS base is installed
//!   before G1 ends. A thread exit that leaves other members live holds its
//!   group slot with an operation from before `trap`.
//! - Stage E5a: under G1 a spawn also takes its slot's retired stack
//!   record. Phase 1.5, with no guard and the pin held, reuses, reclaims or
//!   allocates, zeroes and maps the child's stack.
//! - Stage E5b, G2, only for a spawn: with a mapped stack the control word
//!   is walked again and the process checked (F3); the reservation commits
//!   `Mapped` (F4 if refused), the child is bound to its kernel thread (F5)
//!   and made runnable. Any refusal hands the stack back to the process as
//!   a retired record in the same G2 and commits `NoFrame` (`MapFailed` for
//!   a refused map).
//! - With no guard held the pin is dropped (its drop takes the lock), and
//!   only then may a process exit leave the syscall.
//! - Stage E5b: a thread exit that leaves other members live gives its
//!   operation and member to its kernel thread and writes a joinable
//!   child's control word under G1; with no guard and no pin it wakes the
//!   joiners, then leaves the thread (`leave_thread`).
//! - Stage E4a: with no CPU policy a thread exit (44), thread-self (45) or
//!   set-TLS (46) opens the group without a budget, as before Stage E2; a
//!   spawn (43) is refused (Unavailable), group or not.
//! - Stage E6a (NOTE-B): a spawn that will allocate a fresh stack takes, under
//!   G1, retired records of the process's other slots until the fresh run
//!   fits the retained-stack quota, and marks its group evicting (the
//!   process's other spawns are refused Unavailable meanwhile, a transient
//!   refusal like Busy). Phase 1.5 reclaims them before it allocates; G2
//!   clears the mark and hands back any it could not reclaim, and a refused
//!   hand-back is released after G2 like the slot's own.
#![cfg(thread_words)]

use crate::sched_model::cpu_budget::Limit;
use crate::syscall::SyscallFrame;
use crate::thread_adapter::{
    exit_registers, fetch, gate, spawn_control_va, Caller, Fetch, Leaf, ProcessService, Route, Scratch, Table,
    UserCopy, Walk,
};
use crate::thread_group::entry::Fault;
use crate::thread_group::{
    Allocation, Error, Group, Id, Op, Start, SET_TLS, THREAD_EXIT, THREAD_SELF, THREAD_SPAWN,
};
use crate::thread_model as policy;
use crate::thread_proc::{call_group_policy, GroupCpuPolicy, StackSlotState, ThreadStackRecord};

const PAGE_BYTES: usize = policy::PAGE_SIZE as usize;

// Page-table entry bits the walk reads (Intel SDM Vol. 3A, 4.5).
const PRESENT: u64 = 1;
const WRITABLE: u64 = 1 << 1;
const USER: u64 = 1 << 2;
const LARGE: u64 = 1 << 7;
const NO_EXECUTE: u64 = 1 << 63;
const ADDRESS: u64 = 0x000f_ffff_ffff_f000;

/// What a user-mode access to `page` gets through the 4-level tables at
/// `pml4`. `read(table, index)` is one entry of the table at physical
/// `table`, 0 when it cannot be read. Every level must be present, or `None`.
/// The access is the whole path's, not the leaf's: `user` and `writable` hold
/// only if U/S and R/W are set at every level (PML4, PDPT, PD, PT), and
/// `executable` only if no level sets NX. A PS bit ends the walk at the PDPT
/// (1 GiB) or PD (2 MiB); at the PML4 it is reserved and refused.
pub fn walk_user_page(pml4: u64, page: u64, read: impl Fn(u64, usize) -> u64) -> Option<Leaf> {
    let mut table = pml4;
    let (mut user, mut writable, mut executable) = (true, true, true);
    for level in 0..4u32 {
        let shift = 39 - 9 * level;
        let entry = read(table, ((page >> shift) & 0x1ff) as usize);
        if entry & PRESENT == 0 {
            return None;
        }
        user &= entry & USER != 0;
        writable &= entry & WRITABLE != 0;
        executable &= entry & NO_EXECUTE == 0;
        let large = level < 3 && entry & LARGE != 0;
        if large && level == 0 {
            return None;
        }
        if large || level == 3 {
            let span = 1u64 << shift;
            let frame = (entry & ADDRESS & !(span - 1)) | (page & (span - 1) & !(PAGE_BYTES as u64 - 1));
            return Some(Leaf { frame, user, writable, executable });
        }
        table = entry & ADDRESS;
    }
    None
}

/// One table slot per process slot.
pub const SLOTS: usize = 32;
pub type Threads = Table<ProcessService, SLOTS>;

// S1 (Stage E1): ceilings on the types the syscall path holds. `Scratch` is
// a local of `run`; a `Group` is built on the stack when a process first
// opens its slot; `Threads` is the static table and never on the stack.
pub const SCRATCH_BYTES: usize = 8192;
pub const GROUP_MAX_BYTES: usize = 5120;
pub const THREADS_MAX_BYTES: usize = 196_608;
const _: () = assert!(core::mem::size_of::<Scratch>() == SCRATCH_BYTES);
const _: () = assert!(SCRATCH_BYTES == 2 * PAGE_BYTES);
const _: () = assert!(core::mem::size_of::<Group<ProcessService>>() <= GROUP_MAX_BYTES);
const _: () = assert!(core::mem::size_of::<Threads>() <= THREADS_MAX_BYTES);

/// What the glue takes from the kernel.
pub trait Kernel {
    /// Proof that the scheduler lock is held; dropping it releases the lock.
    type Guard;
    /// A counted borrow of the caller's address space. Its drop takes the
    /// scheduler lock, so it is dropped only with no guard held.
    type Pin;
    fn lock(&mut self) -> Self::Guard;
    fn threads(guard: &mut Self::Guard) -> &mut Threads;
    fn identity(guard: &mut Self::Guard) -> Option<Caller>;
    fn pin(&mut self, pid: u16) -> Option<Self::Pin>;
    /// The one user copy. Never called with a guard held.
    fn copy(&mut self, address: u64, out: &mut [u8]) -> bool;
    /// Read-only walk of the pinned tables, under a scheduler guard: G1
    /// (the call's pages, and a thread exit's control word) or G2 (a
    /// spawn's control word, again before the commit).
    fn leaf(&self, pin: &Self::Pin, page: u64) -> Option<Leaf>;
    /// Make `base` the calling thread's FS base, saved for its next
    /// switch-in. Under G1 only. `false`: refused, nothing changed.
    fn install_tls(guard: &mut Self::Guard, base: u64) -> bool;
    /// Stage E2 (OQ2): the CPU policy for the caller's group, read from its
    /// process under G1. `None` when the process has none; since Stage E4a a
    /// thread exit, thread-self or set-TLS then still opens the budget-less
    /// group (`NO_BUDGET_GROUP`) and only a spawn is refused.
    fn cpu_policy(guard: &mut Self::Guard, who: Caller) -> Option<GroupCpuPolicy>;
    /// Leave the syscall window and exit the process. No guard, no pin.
    fn exit(&mut self, code: i64) -> !;

    // Stage E5a: the child stack. Two hooks run under a guard; the five
    // Phase 1.5 hooks run with no guard and the pin held, and allocate,
    // zero, map, unmap and free (the lock contract: never under G1 or G2).

    /// Under G1 only: the record of `slot_tid` leaves the process for the
    /// spawn that reserved the slot. Only a retired record is taken; a
    /// `Live` record at a free slot is reported and left in place.
    fn take_retired_stack(guard: &mut Self::Guard, pid: u16, slot_tid: u16) -> TakeRetired;
    /// Under G2 only, while the reservation still owns the slot: hand a
    /// retired record back to the process. `false`: the slot was taken.
    fn put_retired_stack(guard: &mut Self::Guard, pid: u16, slot_tid: u16, record: ThreadStackRecord, fresh: bool) -> bool;
    /// Stage E6a (NOTE-B), under G1 only, for a spawn on `slot_tid` that
    /// will allocate a run of `need_frames`: retired records of the other
    /// slots leave the process into `out` until the run fits the quota.
    /// Returns the mask of the stack indexes taken (0: none). The default
    /// takes nothing.
    fn take_evict_stacks(_guard: &mut Self::Guard, _pid: u16, _slot_tid: u16, _need_frames: u64,
                         _out: &mut EvictBatch) -> u8 {
        0
    }
    /// Phase 1.5: a run of `1 + pages` frames (the first is the guard's).
    /// `None`: out of memory.
    fn alloc_stack_frames(&mut self, pages: u64) -> Option<u64>;
    /// Phase 1.5: zero the `pages` usable frames after the guard frame.
    fn zero_stack_frames(&mut self, run_base: u64, pages: u64);
    /// Stage E6b, Phase 1.5: a spawn is about to reuse a retired stack of
    /// the same size (Branch A). Counted only; the default counts nothing.
    fn note_stack_reused(&mut self) {}
    /// Phase 1.5: map the usable frames at the slot's usable range, after
    /// checking that the slot's guard and usable range are absent, and check
    /// the guard is still absent after. `Err(k)`: refused with `k` pages
    /// left mapped (0 when the slot was occupied or the first map failed;
    /// `pages` when the guard check failed).
    fn map_stack_pages(&mut self, pin: &Self::Pin, slot_tid: u16, run_base: u64, pages: u64) -> Result<(), u64>;
    /// Phase 1.5: undo a refused map of `mapped` pages. Unmapped pages are
    /// shot down before any frame is freed; `Some`: the shootdown did not
    /// complete and the record keeps the frames still owed.
    fn unmap_and_free_stack(&mut self, pin: &Self::Pin, pid: u16, slot_tid: u16, run_base: u64, pages: u64,
                            mapped: u64) -> Option<ThreadStackRecord>;
    /// Phase 1.5: give a retired record's frames back (unmap, shootdown,
    /// then free; never the reap's reclaim-record table). `Err`: refused,
    /// with the record that now describes the run.
    fn reclaim_retired_stack(&mut self, pin: &Self::Pin, pid: u16, record: ThreadStackRecord)
        -> Result<(), ThreadStackRecord>;
    /// After G2, no guard, the pin held (Stage E5a r2): a stack whose
    /// hand-back was refused is reclaimed, or its frames are counted as kept
    /// out of use; it is never dropped. `false`: not freed.
    fn release_orphan_stack(&mut self, pin: Option<&Self::Pin>, pid: u16, record: ThreadStackRecord) -> bool;

    // Stage E5b: the live commit and the thread exit.

    /// Under G2 only: may `who`'s process take the child `start` now (F3)?
    /// The process is the same generation, present, running, not reaping
    /// and its address space not sealed; `control_ok`; the child's first
    /// frame is valid; its CPU mask from the live process policy and
    /// `start.ordinary_mask` is not empty; a thread slot is free. `Some((tid, tid_generation, mask))`: the free slot,
    /// the generation the child will have there and its mask. Nothing is
    /// claimed: `spawn_child` takes the slot in the same G2.
    fn g2_prepare_spawn(guard: &mut Self::Guard, who: Caller, start: Start, control_ok: bool)
        -> Option<(u16, u32, u32)>;
    /// Under G2 only, after the commit and the bind: claim `tid`, build the
    /// child's first frame and slot, install `record` as its live stack,
    /// count it live and queue it. `false` (an invariant, counted): nothing
    /// was claimed or installed and the record is still the caller's.
    fn spawn_child(guard: &mut Self::Guard, pid: u16, tid: u16, record: ThreadStackRecord, start: Start, mask: u32)
        -> bool;
    /// Under G1 or G2 only: write a control record at physical `phys` (the
    /// tid and stack top first when given, then the code, then the state,
    /// with release ordering).
    fn write_control_record(guard: &mut Self::Guard, phys: u64, state: u32, code: i64, words: Option<(u64, u64)>);
    /// No guard, no pin: wake every joiner waiting on the control word at
    /// physical `phys`.
    fn wake_control_key(&mut self, phys: u64);
    /// Leave the syscall window and end the calling thread; its process
    /// stays unless it was the last live thread. No guard, no pin.
    fn leave_thread(&mut self, code: i64) -> !;
    /// Under G2 only (F5): a committed child could not be bound. Counted.
    fn invariant_bind_failed(guard: &mut Self::Guard, pid: u16);
    /// Under G1 only: the exiting thread `tid` keeps its exit operation and
    /// group member until it is off its CPU (`finish_thread`).
    fn stash_thread_exit(guard: &mut Self::Guard, tid: u16, op: Option<Op>, id: Id);
}

/// What `Kernel::take_retired_stack` found at a slot (Stage E5a).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TakeRetired {
    /// No record.
    Empty,
    /// A retired record, now out of the process and owned by this spawn.
    Record(ThreadStackRecord),
    /// A `Live` record at a slot the group holds free (A-SHOULD-2): left
    /// untouched; the spawn is refused.
    LiveInvariant,
}

/// Stage E6a: the retired records one spawn took from the process's other
/// slots (at most every slot but its own).
pub const EVICT_MAX: usize = policy::MAX_SPAWNED_STACKS - 1;
pub type EvictBatch = [Option<ThreadStackRecord>; EVICT_MAX];

/// Branch A (Stage E5b, D6; shared with the G1 eviction in Stage E6a): a
/// retired run known to be whole, owned by no thread, of the same size.
fn reusable(record: ThreadStackRecord, pages: u64) -> bool {
    record.state == StackSlotState::RetiredMapped && record.owner_tid == 0 && record.stack_pages == pages
}

/// What Phase 1.5 leaves for G2 (Stage E5a).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Stack {
    /// No plan: nothing was taken or touched.
    Nothing,
    /// `TakeRetired::LiveInvariant`: nothing touched, refused Unavailable.
    LiveInvariant,
    /// F1: no frames.
    Oom,
    /// Branch B refused: the record goes back unchanged, refused Unavailable.
    ReclaimFailed(ThreadStackRecord),
    /// Stage E6a: the reclaim of an evicted record was refused. Nothing was
    /// allocated; this slot's record (if any) and every evicted record left
    /// go back, refused Unavailable.
    EvictFailed(Option<ThreadStackRecord>),
    /// F2: the frames are freed, or held by a pending-flush record.
    MapFailed(Option<ThreadStackRecord>),
    /// Branch C: allocated, zeroed and mapped.
    FreshMapped(ThreadStackRecord),
    /// Branch A: a retired stack of the same size, zeroed again.
    Reused(ThreadStackRecord),
}

impl Stack {
    /// The record G2 hands back to the process, if any.
    fn retired(self) -> Option<ThreadStackRecord> {
        match self {
            Stack::ReclaimFailed(r) | Stack::EvictFailed(Some(r)) | Stack::MapFailed(Some(r)) | Stack::FreshMapped(r)
            | Stack::Reused(r) => Some(r),
            Stack::Nothing | Stack::LiveInvariant | Stack::Oom | Stack::EvictFailed(None) | Stack::MapFailed(None) => None,
        }
    }
    /// Stage E5b-r2: frames this spawn allocated, the only run the retained
    /// quota charges at hand-back.
    fn fresh(self) -> bool {
        matches!(self, Stack::FreshMapped(_))
    }
    /// A refusal that is not the rollback's own.
    fn fault(self) -> Option<Fault> {
        match self {
            Stack::LiveInvariant | Stack::ReclaimFailed(_) | Stack::EvictFailed(_) => Some(Fault::Unavailable),
            _ => None,
        }
    }
}

/// Phase 1.5 (Stage E5a): no guard, the pin held. Branch A reuses a retired
/// stack of the same size; Branch B gives any other retired record back
/// first, and a refusal there allocates nothing; Branch C allocates, zeroes
/// and maps a fresh stack, and a refused map is undone here. Stage E6a: the
/// records G1 evicted are given back before this slot's, in the same loop;
/// a refused one stops it, and whatever is left goes back in G2.
fn prepare_stack<K: Kernel>(k: &mut K, pin: &K::Pin, pid: u16, slot_tid: u16, pages: u64, retired: TakeRetired,
                            evict: &mut EvictBatch) -> Stack {
    let mut slot_rec = match retired {
        TakeRetired::LiveInvariant => return Stack::LiveInvariant,
        // Stage E5b (D6): only a run known to be whole is reused; a record
        // left by a failed unmap carries a nonzero owner and is reclaimed.
        TakeRetired::Record(record) if reusable(record, pages) => {
            k.note_stack_reused();
            k.zero_stack_frames(record.run_base, pages);
            return Stack::Reused(record);
        }
        TakeRetired::Record(record) => Some(record),
        TakeRetired::Empty => None,
    };
    let mut failed = false;
    for item in evict.iter_mut().chain(core::iter::once(&mut slot_rec)) {
        let Some(record) = *item else { continue };
        match k.reclaim_retired_stack(pin, pid, record) {
            Ok(()) => *item = None,
            Err(still) => {
                *item = Some(still);
                failed = true;
                break;
            }
        }
    }
    if failed {
        return match slot_rec {
            Some(still) if evict.iter().all(Option::is_none) => Stack::ReclaimFailed(still),
            rest => Stack::EvictFailed(rest),
        };
    }
    let Some(run_base) = k.alloc_stack_frames(pages) else { return Stack::Oom };
    k.zero_stack_frames(run_base, pages);
    match k.map_stack_pages(pin, slot_tid, run_base, pages) {
        Ok(()) => Stack::FreshMapped(ThreadStackRecord {
            state: StackSlotState::RetiredMapped,
            owner_tid: 0,
            slot_tid,
            stack_pages: pages,
            run_base,
            run_pages: 1 + pages,
        }),
        Err(mapped) => Stack::MapFailed(k.unmap_and_free_stack(pin, pid, slot_tid, run_base, pages, mapped)),
    }
}

/// Outcome of one call, after every guard and the pin are released.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Done {
    Return(u64),
    Refused(Fault),
    Exit(i64),
    /// Stage E5b: the calling thread leaves; other members stay live.
    ThreadExit(i64),
}

/// A spawn as G1 planned it (Stage E5a/E5b): its slot, the reserved child,
/// the control word (user, physical) of a joinable child, and the retired
/// stack record taken from the slot. Stage E6a: whether it took records of
/// other slots and marked its group evicting.
#[derive(Clone, Copy)]
struct Plan {
    slot_tid: u16,
    start: Start,
    control: Option<(u64, u64)>,
    retired: TakeRetired,
    evicting: bool,
}

/// Stage E5b: the walk still maps the control word at `va` to `phys`, user
/// writable and not executable.
fn control_maps(found: Option<Leaf>, va: u64, phys: u64) -> bool {
    found.is_some_and(|l| l.user && l.writable && !l.executable
        && l.frame.checked_add(va & (PAGE_BYTES as u64 - 1)) == Some(phys))
}

/// The group a process opens, from its CPU policy: a full-share budget
/// (period 1, quota 1) on the policy's mask. No policy: no CPU.
pub fn make_group(policy: Option<GroupCpuPolicy>) -> Result<Group<ProcessService>, Error> {
    let p = policy.ok_or(Error::NoCpu)?;
    let limit = Limit::new(1, 1, u64::from(p.limit_mask), p.eligible).ok_or(Error::NoCpu)?;
    Group::new(ProcessService::new(), limit, p.affinity, p.rt_isolated, p.now)
}

struct Copier<'a, K: Kernel>(&'a mut K);

impl<K: Kernel> UserCopy for Copier<'_, K> {
    fn copy(&mut self, address: u64, out: &mut [u8]) -> bool {
        self.0.copy(address, out)
    }
}

struct Pinned<'a, K: Kernel> {
    kernel: &'a K,
    pin: Option<&'a K::Pin>,
}

impl<K: Kernel> Walk for Pinned<'_, K> {
    fn leaf(&self, page: u64) -> Option<Leaf> {
        let pin = self.pin?;
        self.kernel.leaf(pin, page)
    }
}

/// Open the caller's group (Stage E5b-r3). Never inlined: a new group is
/// built in this frame, apart from the scratch pages in the frame of
/// `stage` (the S1 stack bound).
#[inline(never)]
fn open_group(table: &mut Threads, who: Caller, policy: Option<GroupCpuPolicy>) -> Result<Id, Fault> {
    table.open(who, || make_group(policy))
}

/// What the first half of a 43-46 call hands to the second (Stage E6a-2
/// r4): the caller, the pin (still held), trap's step, the spawn plan with
/// the retired record G1 took, the records G1 evicted, and a joinable exit's
/// control word. `run` takes it apart at once and gives every record and the
/// pin back exactly where it did before.
struct Staged<K: Kernel> {
    who: Caller,
    pin: Option<K::Pin>,
    step: Result<Route, Fault>,
    plan: Option<Plan>,
    evict: EvictBatch,
    wake: Option<u64>,
}

/// The first half of one 43-46 call: G0, the one user copy, the pin, G1
/// (Stage E6a-2 r4). Never inlined: the scratch pages live only in this
/// frame, and it has returned before Phase 1.5, G2, the orphan release, the
/// wake and the exit run in the frame of `run`, so no stack reclaim,
/// shootdown or panic below them runs under the scratch (the panic-path
/// stack bound). Registers never name the caller, a frame, an owner or a
/// pin; r9 is not read.
#[inline(never)]
fn stage<K: Kernel>(k: &mut K, frame: &SyscallFrame) -> Result<Staged<K>, Done> {
    // G0: the caller, from the scheduler.
    let who = {
        let mut g0 = k.lock();
        K::identity(&mut g0)
    };
    let Some(who) = who else { return Err(Done::Refused(Fault::Stale)) };

    // No guard and no pin: at most one user copy, after the pre-gate. A copy
    // that faults and never returns holds nothing that must be given back.
    let mut scratch: Scratch = [[0; PAGE_BYTES]; 2];
    let copied = fetch(frame, &mut Copier(&mut *k), &mut scratch);

    // No guard: pin only for a call that walks. Without the pin the copy is
    // not used: trap sees a refused fetch and no page is walked.
    let walks = gate(frame).is_some() || frame.rax == SET_TLS || exit_registers(frame);
    let pin = if walks { k.pin(who.pid) } else { None };
    let fetched = if pin.is_some() { copied } else { Fetch::Refused };

    // G1: the same caller, its group, the walk under the pin, trap.
    let mut g1 = k.lock();
    let mut exit_op = None;
    let walk = Pinned { kernel: &*k, pin: pin.as_ref() };
    let step = if K::identity(&mut g1) == Some(who) {
        // The policy is read before the table is borrowed from the guard.
        let policy = K::cpu_policy(&mut g1, who);
        let policy = call_group_policy(policy, matches!(frame.rax, THREAD_EXIT | THREAD_SELF | SET_TLS));
        let table = K::threads(&mut g1);
        let result = match open_group(table, who, policy) {
            // A spawn never runs without a process CPU policy, group or not.
            Ok(_) if policy.is_none() && frame.rax == THREAD_SPAWN => Err(Fault::Unavailable),
            // Stage E6a: another spawn of the process is reclaiming the
            // stacks it evicted; a transient refusal.
            Ok(_) if frame.rax == THREAD_SPAWN && table.is_evicting(who.pid, who.pid_generation) => Err(Fault::Unavailable),
            Ok(_) => {
                exit_op = table.retain_exit(who, frame);
                let result = table.trap(who, frame, fetched, &scratch, &walk);
                // A refused exit, or one that sealed the group, keeps nothing.
                if result.is_err() || table.is_sealed(who.pid) {
                    if let Some(op) = exit_op.take() {
                        table.release_exit_op(who.pid, op);
                    }
                }
                result
            }
            Err(fault) => Err(fault),
        };
        match result {
            Ok(_) => {
                let route = table.settle(who.pid, frame, result);
                // An accepted set-TLS installs the base it recorded, or fails.
                if frame.rax == SET_TLS && matches!(route, Route::Return(_)) {
                    if policy::tls_base_valid(frame.rdi) && K::install_tls(&mut g1, frame.rdi) {
                        Ok(route)
                    } else {
                        Err(Fault::Invalid)
                    }
                } else {
                    Ok(route)
                }
            }
            Err(fault) => Err(fault),
        }
    } else {
        Err(Fault::Stale)
    };
    // Stage E5a: a spawn's slot and size, and the retired stack record of
    // that slot, taken under G1. Stage E5b: with the child's CPUs and its
    // control word (the address the copied descriptor names, the physical
    // word the group pinned). Stage E6a: a spawn that will allocate takes
    // records of other slots until its run fits the quota, and marks its
    // group evicting.
    let mut evict: EvictBatch = [None; EVICT_MAX];
    let plan = match step {
        Ok(Route::Commit(reservation)) => match K::threads(&mut g1).reserved(who.pid, reservation) {
            Ok((start, control)) => {
                let slot_tid = policy::unpack_tid(start.id.raw());
                let mut plan = Plan {
                    slot_tid,
                    start,
                    control: control.map(|phys| (spawn_control_va(fetched, &scratch), phys)),
                    retired: K::take_retired_stack(&mut g1, who.pid, slot_tid),
                    evicting: false,
                };
                let fresh = match plan.retired {
                    TakeRetired::Record(record) => !reusable(record, start.pages),
                    TakeRetired::Empty => true,
                    TakeRetired::LiveInvariant => false,
                };
                if fresh {
                    let mask = K::take_evict_stacks(&mut g1, who.pid, slot_tid, 1 + start.pages, &mut evict);
                    if mask != 0 {
                        K::threads(&mut g1).set_evicting(who.pid, who.pid_generation, mask);
                        plan.evicting = true;
                    }
                }
                Some(plan)
            }
            Err(_) => None,
        },
        _ => None,
    };
    // Stage E5b: a thread exit that leaves other members live, strictly
    // after `trap` accepted it. Its operation and member go to its kernel
    // thread; a joinable child's control word is written if the walk still
    // maps it, and woken after G1 and the pin.
    let mut wake = None;
    if let Ok(Route::ThreadExit(code)) = step {
        let id = K::threads(&mut g1).caller(who);
        let control = K::threads(&mut g1).exit_control(who);
        match id {
            Ok(id) => K::stash_thread_exit(&mut g1, who.tid, exit_op.take(), id),
            Err(_) => {
                if let Some(op) = exit_op.take() {
                    K::threads(&mut g1).release_exit_op(who.pid, op);
                }
            }
        }
        if let Some((va, phys)) = control {
            if control_maps(walk.leaf(va & !(PAGE_BYTES as u64 - 1)), va, phys) {
                K::write_control_record(&mut g1, phys, policy::CONTROL_STATE_EXITED, code, None);
                wake = Some(phys);
            }
        }
    }
    drop(g1);
    Ok(Staged { who, pin, step, plan, evict, wake })
}

/// One 43-46 call: `stage`, then the route, with no scratch in this frame.
/// The lock order is unchanged: G0, the copy, the pin and G1 in `stage`;
/// Phase 1.5, G2 and the orphan release here, the pin still held.
pub fn run<K: Kernel>(k: &mut K, frame: &SyscallFrame) -> Done {
    let Staged { who, pin, step, plan, mut evict, wake } = match stage(k, frame) {
        Ok(staged) => staged,
        Err(done) => return done,
    };

    let route = match step {
        Ok(route) => route,
        Err(fault) => {
            drop(pin);
            return Done::Refused(fault);
        }
    };
    match route {
        Route::Return(value) => {
            drop(pin);
            Done::Return(value)
        }
        Route::Commit(reservation) => {
            // Phase 1.5: no guard, the pin held.
            let stack = match (plan, pin.as_ref()) {
                (Some(plan), Some(p)) => prepare_stack(k, p, who.pid, plan.slot_tid, plan.start.pages, plan.retired, &mut evict),
                (Some(Plan { retired: TakeRetired::Record(record), .. }), None) => Stack::ReclaimFailed(record),
                _ => Stack::Nothing,
            };
            // G2, one guard and one release with no return inside. With a
            // mapped stack: the control word is walked again and the process
            // checked (F3), the reservation commits `Mapped` (F4 if refused),
            // the child is bound (F5) and made runnable. Anything else hands
            // the stack back to the process while the reservation still owns
            // its slot and commits `NoFrame`, or `MapFailed` after a refused
            // map. A refused hand-back keeps the record for after G2 and
            // refuses the spawn Stale. Stage E6a: G2 clears the evicting mark
            // and hands back every evicted record Phase 1.5 did not reclaim
            // (uncharged); a refused one stays in `evict` for after G2.
            let mut g2 = k.lock();
            let (done, orphan) = {
                let ready = match (plan, stack) {
                    (Some(plan), Stack::FreshMapped(_) | Stack::Reused(_)) => {
                        let control_ok = match (plan.control, pin.as_ref()) {
                            (None, _) => true,
                            (Some((va, phys)), Some(p)) => control_maps(k.leaf(p, va & !(PAGE_BYTES as u64 - 1)), va, phys),
                            (Some(_), None) => false,
                        };
                        K::g2_prepare_spawn(&mut g2, who, plan.start, control_ok)
                    }
                    _ => None,
                };
                let allocation = match (ready, stack) {
                    (Some(_), _) => Allocation::Mapped,
                    (None, Stack::MapFailed(_)) => Allocation::MapFailed,
                    (None, _) => Allocation::NoFrame,
                };
                let committed = K::threads(&mut g2).commit(who.pid, reservation, allocation);
                let bound = match (ready, committed, plan) {
                    (Some((tid, tid_generation, _)), Ok(start), Some(plan)) => {
                        let child = Caller { pid: who.pid, pid_generation: who.pid_generation, tid, tid_generation };
                        let ok = K::threads(&mut g2).bind_control(child, start.id, plan.control).is_ok();
                        if !ok {
                            K::invariant_bind_failed(&mut g2, who.pid);
                            K::threads(&mut g2).abandon(who.pid, start.id);
                        }
                        Some(ok)
                    }
                    _ => None,
                };
                let spawned = match (bound, ready, committed, stack.retired(), plan) {
                    (Some(true), Some((tid, _, mask)), Ok(start), Some(record), Some(plan)) => {
                        if K::spawn_child(&mut g2, who.pid, tid, record, start, mask) {
                            if let Some((_, phys)) = plan.control {
                                let words = Some((start.id.raw(), start.sp));
                                K::write_control_record(&mut g2, phys, policy::CONTROL_STATE_RUNNING, 0, words);
                            }
                            Some(start.id.raw())
                        } else {
                            K::threads(&mut g2).abandon(who.pid, start.id);
                            None
                        }
                    }
                    _ => None,
                };
                let orphan = match (spawned, plan, stack.retired()) {
                    (None, Some(plan), Some(record)) => {
                        if K::put_retired_stack(&mut g2, who.pid, plan.slot_tid, record, stack.fresh()) { None } else { Some(record) }
                    }
                    _ => None,
                };
                if plan.is_some_and(|p| p.evicting) {
                    K::threads(&mut g2).set_evicting(who.pid, who.pid_generation, 0);
                }
                for slot in evict.iter_mut() {
                    if let Some(record) = *slot {
                        if K::put_retired_stack(&mut g2, who.pid, record.slot_tid, record, false) {
                            *slot = None;
                        }
                    }
                }
                let held = orphan.or_else(|| evict.iter().find_map(|r| *r));
                let done = match (spawned, held, stack.fault(), bound, committed) {
                    (Some(id), _, _, _, _) => Done::Return(id),
                    (None, Some(_), _, _, _) => Done::Refused(Fault::Stale),
                    (None, None, Some(fault), _, _) => Done::Refused(fault),
                    (None, None, None, Some(_), _) => Done::Refused(Fault::Invalid),
                    (None, None, None, _, Err(fault)) => Done::Refused(fault),
                    (None, None, None, _, Ok(_)) => Done::Refused(Fault::Stale),
                };
                (done, orphan)
            };
            drop(g2);
            // No guard, the pin still held: an orphan (this slot's record or
            // an evicted one whose hand-back was refused) is reclaimed or
            // counted.
            for record in evict.into_iter().chain(core::iter::once(orphan)).flatten() {
                k.release_orphan_stack(pin.as_ref(), who.pid, record);
            }
            drop(pin);
            done
        }
        Route::ProcessExit(code) => {
            drop(pin);
            Done::Exit(code)
        }
        Route::ThreadExit(code) => {
            // Stage E5b: no guard; the pin goes first, then the joiners are
            // woken, then the thread leaves.
            drop(pin);
            if let Some(phys) = wake {
                k.wake_control_key(phys);
            }
            Done::ThreadExit(code)
        }
        Route::Refuse => {
            drop(pin);
            Done::Refused(Fault::Stale)
        }
    }
}

/// `run`, then the value for rax. A sealed thread exit leaves the process.
pub fn call<K: Kernel>(k: &mut K, frame: &SyscallFrame) -> u64 {
    match run(k, frame) {
        Done::Return(value) => value,
        Done::Refused(fault) => fault.legacy(),
        Done::Exit(code) => k.exit(code),
        Done::ThreadExit(code) => k.leave_thread(code),
    }
}

#[cfg(target_os = "uefi")]
pub(crate) mod live {
    use super::{call, Caller, EvictBatch, Kernel, Leaf, Threads, SLOTS};
    use crate::proc::{self, AspacePin, SchedGuard};
    use crate::syscall::SyscallFrame;
    use crate::thread_adapter::Table;
    use super::TakeRetired;
    use crate::mm::stack::ThreadStack;
    use crate::thread_group::{Id, Op, Start};
    use crate::thread_proc::{GroupCpuPolicy, ThreadStackRecord};
    use core::cell::UnsafeCell;

    const _: () = assert!(SLOTS == proc::MAX_PROCS);

    struct Cells(UnsafeCell<Threads>);
    // SAFETY: reached only through `Live::threads`, which needs the
    // scheduler guard and returns a borrow that cannot outlive it.
    unsafe impl Sync for Cells {}
    static THREADS: Cells = Cells(UnsafeCell::new(Table::new()));

    pub(crate) struct Live;

    impl Kernel for Live {
        type Guard = SchedGuard;
        type Pin = AspacePin;
        fn lock(&mut self) -> SchedGuard {
            proc::lock_sched_pub()
        }
        fn threads(_: &mut SchedGuard) -> &mut Threads {
            // SAFETY: the guard is `sched.runq`; see `Cells`.
            unsafe { &mut *THREADS.0.get() }
        }
        fn identity(guard: &mut SchedGuard) -> Option<Caller> {
            let (pid, pid_generation, tid, tid_generation) = proc::current_identity_locked(guard)?;
            Some(Caller { pid, pid_generation, tid, tid_generation })
        }
        fn pin(&mut self, pid: u16) -> Option<AspacePin> {
            proc::pin_aspace(pid)
        }
        fn copy(&mut self, address: u64, out: &mut [u8]) -> bool {
            let len = out.len();
            crate::mm::usercopy::copy_from_user(out, address, len).is_ok()
        }
        fn leaf(&self, pin: &AspacePin, page: u64) -> Option<Leaf> {
            super::walk_user_page(pin.pml4(), page, crate::mm::vmm::read_entry)
        }
        fn install_tls(guard: &mut SchedGuard, base: u64) -> bool {
            proc::set_current_fs_base_locked(guard, base)
        }
        fn cpu_policy(guard: &mut SchedGuard, who: Caller) -> Option<GroupCpuPolicy> {
            proc::group_cpu_policy_locked(guard, who.pid, who.tid)
        }
        fn exit(&mut self, code: i64) -> ! {
            crate::arch::leave_syscall_window();
            proc::exit_current(code)
        }
        fn take_retired_stack(guard: &mut SchedGuard, pid: u16, slot_tid: u16) -> TakeRetired {
            proc::take_retired_stack_locked(guard, pid, slot_tid)
        }
        fn put_retired_stack(guard: &mut SchedGuard, pid: u16, slot_tid: u16, record: ThreadStackRecord, fresh: bool) -> bool {
            proc::put_retired_stack_locked(guard, pid, slot_tid, record, fresh)
        }
        fn take_evict_stacks(guard: &mut SchedGuard, pid: u16, slot_tid: u16, need_frames: u64, out: &mut EvictBatch) -> u8 {
            proc::take_evict_stacks_locked(guard, pid, slot_tid, need_frames, out)
        }
        fn alloc_stack_frames(&mut self, pages: u64) -> Option<u64> {
            ThreadStack::allocate(pages)
        }
        fn zero_stack_frames(&mut self, run_base: u64, pages: u64) {
            ThreadStack::zero_frames(run_base, pages)
        }
        fn note_stack_reused(&mut self) {
            proc::note_thread_stack_reused()
        }
        fn map_stack_pages(&mut self, pin: &AspacePin, slot_tid: u16, run_base: u64, pages: u64) -> Result<(), u64> {
            ThreadStack::map_pages(pin.pml4(), slot_tid, run_base, pages)
        }
        fn unmap_and_free_stack(&mut self, pin: &AspacePin, pid: u16, slot_tid: u16, run_base: u64, pages: u64,
                                mapped: u64) -> Option<ThreadStackRecord> {
            ThreadStack::unmap_and_free(pid, pin.pml4(), slot_tid, run_base, pages, mapped)
        }
        fn reclaim_retired_stack(&mut self, pin: &AspacePin, pid: u16, record: ThreadStackRecord)
            -> Result<(), ThreadStackRecord> {
            ThreadStack::reclaim_retired(pid, pin.pml4(), record)
        }
        fn release_orphan_stack(&mut self, pin: Option<&AspacePin>, pid: u16, record: ThreadStackRecord) -> bool {
            ThreadStack::release_orphan(pid, pin.map(|p| p.pml4()), record)
        }
        fn g2_prepare_spawn(guard: &mut SchedGuard, who: Caller, start: Start, control_ok: bool)
            -> Option<(u16, u32, u32)> {
            proc::g2_process_ready_locked(guard, who.pid, who.pid_generation, who.tid, start, control_ok)
        }
        fn spawn_child(guard: &mut SchedGuard, pid: u16, tid: u16, record: ThreadStackRecord, start: Start, mask: u32)
            -> bool {
            proc::spawn_user_thread_locked(guard, pid, tid, record, start, mask)
        }
        fn write_control_record(_: &mut SchedGuard, phys: u64, state: u32, code: i64, words: Option<(u64, u64)>) {
            use crate::thread_model::{CONTROL_OFF_CODE, CONTROL_OFF_STACK_TOP, CONTROL_OFF_STATE, CONTROL_OFF_TID};
            use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
            // SAFETY: `phys` is the control word the walk under this guard
            // just found mapped, user and writable in the pinned address
            // space; physical memory is identity-mapped and the word is
            // 32-byte aligned inside one page. A concurrent unmap cannot
            // complete its shootdown and free the frame before this store:
            // the syscall runs with interrupts off while this CPU is in the
            // process's shootdown active mask, so its acknowledgement waits
            // (design r4 section 2b step 3; not the scheduler lock, which the
            // shootdown initiator does not take).
            let at = |offset: usize| (phys + offset as u64) as *const u8;
            unsafe {
                if let Some((tid, stack_top)) = words {
                    (*at(CONTROL_OFF_TID).cast::<AtomicU64>()).store(tid, Ordering::Relaxed);
                    (*at(CONTROL_OFF_STACK_TOP).cast::<AtomicU64>()).store(stack_top, Ordering::Relaxed);
                }
                (*at(CONTROL_OFF_CODE).cast::<AtomicU64>()).store(code as u64, Ordering::Relaxed);
                (*at(CONTROL_OFF_STATE).cast::<AtomicU32>()).store(state, Ordering::Release);
            }
        }
        fn wake_control_key(&mut self, phys: u64) {
            crate::waitq::wake_key(crate::waitq_model::WaitKey::new(phys), u64::MAX);
        }
        fn leave_thread(&mut self, code: i64) -> ! {
            crate::arch::leave_syscall_window();
            proc::exit_thread_current(code)
        }
        fn invariant_bind_failed(_: &mut SchedGuard, pid: u16) {
            proc::note_thread_bind_invariant(pid)
        }
        fn stash_thread_exit(guard: &mut SchedGuard, tid: u16, op: Option<Op>, id: Id) {
            proc::stash_thread_exit_locked(guard, tid, op, id)
        }
    }

    /// The syscall 43-46 arm of `dispatch_syscall`. Never inlined, so the
    /// Stage E1 stack check finds it as the root of the 43-46 call graph.
    #[inline(never)]
    pub fn thread_syscall(frame: &SyscallFrame) -> u64 {
        call(&mut Live, frame)
    }

    // Stage E4c1: the group table as `proc` sees it, under the scheduler
    // guard `proc` already holds: the thread exit (live from Stage E5b) and
    // the teardown rewrites of Stage E4c2.

    /// Seal the group of exactly this process generation (`proc` passes
    /// the pid and `p.generation`). `false`: the table holds no such group.
    pub(crate) fn kill_process_locked(guard: &mut SchedGuard, pid: u16, generation: u32) -> bool {
        Live::threads(guard).kill_process(pid, generation)
    }

    /// An exited member is off its CPU: release its operation, drop its
    /// published control word (Gone or Invalid is expected for a detached or
    /// sealed member) and unbind its kernel thread.
    pub(crate) fn finish_exited_member_locked(guard: &mut SchedGuard, pid: u16, op: Option<Op>, id: Id) -> bool {
        Live::threads(guard).finish_exited_member(pid, op, id)
    }

    /// The process is reaped: seal its group and free the table slot once
    /// drained. `true` when no slot holds this (pid, generation) any more.
    pub(crate) fn release_process_locked(guard: &mut SchedGuard, pid: u16, generation: u32) -> bool {
        Live::threads(guard).release(pid, generation)
    }

    /// Stage E5b (E4c2 review N1): a sibling killed off its CPU leaves its
    /// group: its member is resolved from the kernel thread and unbound like
    /// an exited one. `true` when it was not bound or is now released.
    pub(crate) fn release_killed_member_locked(guard: &mut SchedGuard, pid: u16, pid_generation: u32, tid: u16,
                                               tid_generation: u32, op: Option<Op>) -> bool {
        let table = Live::threads(guard);
        match table.caller(Caller { pid, pid_generation, tid, tid_generation }) {
            Ok(id) => table.finish_exited_member(pid, op, id),
            Err(_) => op.is_none_or(|op| table.release_exit_op(pid, op)),
        }
    }
}
