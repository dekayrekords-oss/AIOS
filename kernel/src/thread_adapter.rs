//! Pure adapter between the scheduler's current thread and its `thread_group`
//! member, for syscalls 43-46. It touches no user memory, page table or lock
//! itself and needs no allocator. The kernel glue supplies the single user
//! copy (`UserCopy`, phase 1, no scheduler guard) and a read-only walk of the
//! pinned address space (`Walk`, phase 2, under the scheduler guard). The
//! table is mutated only under that guard. Nothing calls this yet: dispatch
//! of 43-46 is a later stage.
#![cfg(thread_words)]

use crate::syscall::SyscallFrame;
use crate::thread_group::entry::{Borrowed, Fault};
use crate::thread_group::{
    Access, Allocation, Effect, Endpoint, Error, Group, Id, Op, Page, Reservation, Start, SET_TLS,
    THREAD_EXIT, THREAD_SPAWN,
};
use crate::thread_model as policy;

const REQUEST: u64 = 56;
const PAGE: u64 = policy::PAGE_SIZE;
const PAGE_BYTES: usize = policy::PAGE_SIZE as usize;
const MEMBERS: usize = policy::MAX_USER_THREADS_PER_PROCESS as usize;
/// Pages one call can name: two for the descriptor, then entry, control, TLS.
const NAMED: usize = 5;
/// Pages already mirrored by the current call (Stage E2, A-MUST-2).
type Seen = [Option<Page>; NAMED];

/// The calling kernel thread as the scheduler names it. Never a register.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Caller {
    pub pid: u16,
    pub pid_generation: u32,
    pub tid: u16,
    pub tid_generation: u32,
}

/// One present page, as the read-only walk of the pinned address space sees it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Leaf {
    pub frame: u64,
    pub user: bool,
    pub writable: bool,
    pub executable: bool,
}

/// Read-only walk of the caller's pinned page tables. `None`: not present.
pub trait Walk {
    fn leaf(&self, page: u64) -> Option<Leaf>;
}

/// The one copy from user memory. `false` is a refused copy, never a fault.
pub trait UserCopy {
    fn copy(&mut self, address: u64, out: &mut [u8]) -> bool;
}

/// Kernel scratch for the copied descriptor, at its in-page offsets.
pub type Scratch = [[u8; PAGE_BYTES]; 2];

/// Outcome of phase 1. `Copied` names the address the scratch copy came from.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Fetch {
    Refused,
    Copied(u64),
}

/// The register pre-gate. The same predicates as `trap` and its packet check,
/// never weaker: number 43, length 56, rdx, r10 and r8 zero, an 8-aligned
/// pointer at or above USER_MIN whose 56 bytes end at or below USER_TOP
/// without wrapping. r9 is not read.
pub fn gate(frame: &SyscallFrame) -> Option<u64> {
    if frame.rax != THREAD_SPAWN || frame.rsi != REQUEST {
        return None;
    }
    if frame.rdx != 0 || frame.r10 != 0 || frame.r8 != 0 {
        return None;
    }
    let address = frame.rdi;
    let end = address.checked_add(REQUEST)?;
    if address < policy::USER_MIN || end > policy::USER_TOP || address & 7 != 0 {
        return None;
    }
    Some(address)
}

/// Phase 1: copy the descriptor once, only after the pre-gate passed.
pub fn fetch(frame: &SyscallFrame, user: &mut impl UserCopy, scratch: &mut Scratch) -> Fetch {
    let Some(address) = gate(frame) else { return Fetch::Refused };
    // Zero in place: no 8 KiB right-hand-side temporary on the syscall stack.
    scratch.as_flattened_mut().fill(0);
    let offset = (address % PAGE) as usize;
    let window = &mut scratch.as_flattened_mut()[offset..offset + REQUEST as usize];
    if user.copy(address, window) { Fetch::Copied(address) } else { Fetch::Refused }
}

/// Where the kernel glue takes a checked effect next.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Route {
    Return(u64),
    Commit(Reservation),
    ProcessExit(i64),
    /// Stage E2: a thread exit that left other members live. The glue
    /// decides what happens to the thread; Stage E5b: it is stashed and left.
    ThreadExit(i64),
    Refuse,
}

/// Pure routing. A fault returns the legacy value. A thread exit leaves the
/// process only when it sealed the group; otherwise it is a thread exit.
pub fn route(result: Result<Effect, Fault>, sealed: bool, code: i64) -> Route {
    match result {
        Err(fault) => Route::Return(fault.legacy()),
        Ok(Effect::Return(value)) => Route::Return(value),
        Ok(Effect::Allocate(reservation)) => Route::Commit(reservation),
        Ok(Effect::Terminate) if sealed => Route::ProcessExit(code),
        Ok(Effect::Terminate) => Route::ThreadExit(code),
    }
}

/// The process endpoint is not unified yet. Revocation is only counted.
#[derive(Debug, Default)]
pub struct ProcessService {
    revoked: u32,
}

impl ProcessService {
    pub const fn new() -> Self {
        Self { revoked: 0 }
    }
    pub fn revoked(&self) -> u32 {
        self.revoked
    }
}

impl Endpoint for ProcessService {
    fn revoke(&mut self) {
        self.revoked = self.revoked.saturating_add(1);
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Member {
    tid: u16,
    generation: u32,
    id: Id,
    /// Stage E5b: a joinable child's control word, as (user address,
    /// physical address) checked when it was spawned. `None` for the owner
    /// and for a detached child.
    control: Option<(u64, u64)>,
}

struct Entry<E: Endpoint> {
    pid: u16,
    /// Stage E6a: the stack indexes a spawn of this generation took out of
    /// the process to reclaim before it allocates; 0 when none. While it is
    /// not 0 the process's other spawns are refused.
    evicting_mask: u8,
    generation: u32,
    group: Group<E>,
    /// Kernel thread bound to each group slot, indexed like the group.
    members: [Option<Member>; MEMBERS],
}

fn word(bytes: &[u8], at: usize) -> u64 {
    let mut value = [0u8; 8];
    value.copy_from_slice(&bytes[at..at + 8]);
    u64::from_le_bytes(value)
}

impl<E: Endpoint> Entry<E> {
    /// Mirror the page at `base` as the current walk shows it. The walk is
    /// authoritative: the group's mirror holds only this call's pages (it is
    /// cleared before and after every call). A page that is missing, not
    /// user, executable where `execute` is false or refused by the group
    /// (another page of this call on the same frame) is Denied. A page this
    /// call already mirrored is reused, never mapped twice. A full mirror is
    /// Exhausted.
    fn mirror(&mut self, base: u64, walk: &impl Walk, execute: bool, seen: &mut Seen)
        -> Result<Page, Fault> {
        let Some(leaf) = walk.leaf(base) else { return Err(Fault::Denied) };
        if !leaf.user {
            return Err(Fault::Denied);
        }
        if leaf.executable && !execute {
            return Err(Fault::Denied);
        }
        let access = if leaf.executable {
            Access::Execute
        } else if leaf.writable {
            Access::Write
        } else {
            Access::Read
        };
        let page = Page { base, frame: leaf.frame, access };
        if let Some(old) = seen.iter().flatten().find(|p| p.base == base) {
            return if *old == page { Ok(page) } else { Err(Fault::Denied) };
        }
        match self.group.map(page) {
            Ok(()) => {}
            Err(Error::Full) => return Err(Fault::Exhausted),
            Err(_) => return Err(Fault::Denied),
        }
        if let Some(free) = seen.iter_mut().find(|p| p.is_none()) {
            *free = Some(page);
        }
        Ok(page)
    }

    /// Mirror the one or two pages covering the descriptor; any that cannot
    /// be mirrored refuses the call. When the scratch copy carries the v1
    /// header, also mirror the entry, control and TLS pages it names, with
    /// the same refusal. Only kernel scratch is read here.
    fn descriptor(&mut self, address: u64, scratch: &Scratch, walk: &impl Walk, seen: &mut Seen)
        -> Result<[Option<Page>; 2], Fault> {
        let first = address & !(PAGE - 1);
        let last = (address + REQUEST - 1) & !(PAGE - 1);
        let mut pages = [Some(self.mirror(first, walk, false, seen)?), None];
        if last != first {
            pages[1] = Some(self.mirror(last, walk, false, seen)?);
        }
        let at = (address - first) as usize;
        let bytes = &scratch.as_flattened()[at..at + REQUEST as usize];
        if bytes[..8] == [1, 0, REQUEST as u8, 0, 0, 0, 0, 0] {
            for offset in [8, 40, 48] {
                let va = word(bytes, offset);
                if (policy::USER_MIN..policy::USER_TOP).contains(&va) {
                    self.mirror(va & !(PAGE - 1), walk, true, seen)?;
                }
            }
        }
        Ok(pages)
    }

    /// Mirror what this call names and run the group's `trap` over it. Never
    /// inlined: the per-call `Seen` and the views stay in this frame, off the
    /// frame of the glue's `call`, whose deepest path (group creation) sets
    /// the S1 stack bound.
    #[inline(never)]
    fn checked(&mut self, id: Id, frame: &SyscallFrame, fetched: Fetch,
               scratch: &Scratch, walk: &impl Walk) -> Result<Effect, Fault> {
        let mut seen: Seen = [None; NAMED];
        let mut pages = [None; 2];
        if self.group.registers(id).is_ok() {
            if let Fetch::Copied(address) = fetched {
                if gate(frame) == Some(address) {
                    pages = self.descriptor(address, scratch, walk, &mut seen)?;
                }
            } else if frame.rax == SET_TLS && frame.rsi == 0 && frame.rdx == 0
                && frame.r10 == 0 && frame.r8 == 0 && frame.rdi != 0
                && policy::tls_base_valid(frame.rdi) {
                self.mirror(frame.rdi & !(PAGE - 1), walk, true, &mut seen)?;
            }
        }
        let owner = self.group.owner();
        let one: [Borrowed<'_>; 1];
        let two: [Borrowed<'_>; 2];
        let views: &[Borrowed<'_>] = match pages {
            [Some(a), Some(b)] => {
                two = [Borrowed::new(owner, a, &scratch[0]), Borrowed::new(owner, b, &scratch[1])];
                &two
            }
            [Some(a), None] => {
                one = [Borrowed::new(owner, a, &scratch[0])];
                &one
            }
            _ => &[],
        };
        self.group.trap(id, frame, views)
    }
}

/// Stage E5b: the control address a copied v1 spawn descriptor names (its
/// word at offset 40), 0 when nothing was copied or the header is not v1.
/// Read from kernel scratch only, like `descriptor`.
pub fn spawn_control_va(fetched: Fetch, scratch: &Scratch) -> u64 {
    let Fetch::Copied(address) = fetched else { return 0 };
    let at = (address & (PAGE - 1)) as usize;
    let bytes = &scratch.as_flattened()[at..at + REQUEST as usize];
    if bytes[..8] == [1, 0, REQUEST as u8, 0, 0, 0, 0, 0] { word(bytes, 40) } else { 0 }
}

/// A thread exit with valid registers: number 44 and rsi, rdx, r10, r8 zero.
pub fn exit_registers(frame: &SyscallFrame) -> bool {
    frame.rax == THREAD_EXIT && frame.rsi == 0 && frame.rdx == 0 && frame.r10 == 0 && frame.r8 == 0
}

/// Fixed table of process groups keyed by (pid, pid generation).
pub struct Table<E: Endpoint, const N: usize> {
    slots: [Option<Entry<E>>; N],
}

impl<E: Endpoint, const N: usize> Table<E, N> {
    pub const fn new() -> Self {
        Self { slots: [const { None }; N] }
    }

    fn entry(&self, pid: u16) -> Option<&Entry<E>> {
        self.slots.iter().flatten().find(|e| e.pid == pid)
    }

    fn entry_mut(&mut self, pid: u16) -> Option<&mut Entry<E>> {
        self.slots.iter_mut().flatten().find(|e| e.pid == pid)
    }

    /// The group of exactly this process generation, if the table holds it.
    pub fn group(&self, pid: u16, generation: u32) -> Option<&Group<E>> {
        self.entry(pid).filter(|e| e.generation == generation).map(|e| &e.group)
    }

    /// Map the scheduler's identity to its group member. Never creates. An
    /// unknown pid, another pid generation or an unbound thread is Stale.
    pub fn caller(&self, who: Caller) -> Result<Id, Fault> {
        let e = self.entry(who.pid)
            .filter(|e| e.generation == who.pid_generation)
            .ok_or(Fault::Stale)?;
        e.members.iter().flatten()
            .find(|m| m.tid == who.tid && m.generation == who.tid_generation)
            .map(|m| m.id)
            .ok_or(Fault::Stale)
    }

    /// Find or lazily create the caller's group; a new group binds the caller
    /// to `owner()`. A slot of another generation is killed and replaced only
    /// once drained, else Unavailable. A full table is Exhausted. `make` runs
    /// only when a slot is created.
    ///
    /// Stage E6a-2 (stack): two out-of-line steps. The stale group is killed
    /// in `retire_stale_group`, whose frame is small, and the new group is
    /// built only in `place_group`, which kills nothing. So the kill (and any
    /// panic under it) never runs below the frame that holds a new `Group`.
    pub fn open(&mut self, who: Caller, make: impl FnOnce() -> Result<Group<E>, Error>)
        -> Result<Id, Fault> {
        if let Some(id) = self.retire_stale_group(who)? {
            return Ok(id);
        }
        self.place_group(who, make)
    }

    /// The caller's member if its generation already holds a slot; else
    /// `None` once a slot of another generation is killed, drained and
    /// emptied. Not drained: Unavailable.
    #[inline(never)]
    fn retire_stale_group(&mut self, who: Caller) -> Result<Option<Id>, Fault> {
        let found = self.slots.iter()
            .position(|s| s.as_ref().is_some_and(|e| e.pid == who.pid));
        if let Some(i) = found {
            let replace = match &mut self.slots[i] {
                Some(e) if e.generation == who.pid_generation => false,
                Some(e) => {
                    e.group.kill();
                    if !e.group.drained() {
                        return Err(Fault::Unavailable);
                    }
                    true
                }
                None => true,
            };
            if !replace {
                return self.caller(who).map(Some);
            }
            self.slots[i] = None;
        }
        Ok(None)
    }

    /// Build the new group into the first empty slot, the caller bound to
    /// its owner. A full table is Exhausted and `make` does not run.
    #[inline(never)]
    fn place_group(&mut self, who: Caller, make: impl FnOnce() -> Result<Group<E>, Error>)
        -> Result<Id, Fault> {
        let slot = self.slots.iter_mut().find(|s| s.is_none()).ok_or(Fault::Exhausted)?;
        let group = make().map_err(Fault::from)?;
        let owner = group.owner();
        let mut members = [None; MEMBERS];
        members[0] = Some(Member { tid: who.tid, generation: who.tid_generation, id: owner, control: None });
        *slot = Some(Entry { pid: who.pid, evicting_mask: 0, generation: who.pid_generation, group, members });
        Ok(owner)
    }

    /// Bind a live group member to the kernel thread that runs it.
    pub fn bind(&mut self, who: Caller, child: Id) -> Result<(), Fault> {
        self.bind_control(who, child, None)
    }

    /// Stage E5b: `bind`, recording the child's checked control word (user
    /// address, physical address) for its thread exit.
    pub fn bind_control(&mut self, who: Caller, child: Id, control: Option<(u64, u64)>) -> Result<(), Fault> {
        let e = self.entry_mut(who.pid)
            .filter(|e| e.generation == who.pid_generation)
            .ok_or(Fault::Stale)?;
        e.group.registers(child).map_err(Fault::from)?;
        let index = (policy::unpack_tid(child.raw()) as usize).wrapping_sub(1);
        let bound = e.members.iter().flatten()
            .any(|m| m.tid == who.tid && m.generation == who.tid_generation);
        let held = match e.members.get(index) {
            Some(Some(m)) => e.group.registers(m.id).is_ok(),
            Some(None) => false,
            None => return Err(Fault::Invalid),
        };
        if bound || held {
            return Err(Fault::Invalid);
        }
        e.members[index] = Some(Member { tid: who.tid, generation: who.tid_generation, id: child, control });
        Ok(())
    }

    /// Phase 2, under the scheduler guard: resolve the caller, mirror the
    /// pages the scratch copy names, build the borrowed views and run `trap`.
    /// A refused fetch passes no pages and lets `trap` refuse. A required
    /// page the current walk does not allow refuses before `trap`. Stage E2
    /// (OQ1): the group's mirror is cleared before and after, whatever the
    /// outcome, so no frame mirrored by an earlier call is ever trusted.
    pub fn trap(&mut self, who: Caller, frame: &SyscallFrame, fetched: Fetch,
                scratch: &Scratch, walk: &impl Walk) -> Result<Effect, Fault> {
        let id = self.caller(who)?;
        let e = self.entry_mut(who.pid).ok_or(Fault::Stale)?;
        e.group.clear_mirror();
        let result = e.checked(id, frame, fetched, scratch, walk);
        e.group.clear_mirror();
        result
    }

    /// The plan and control-word address of a pending reservation.
    pub fn reserved(&self, pid: u16, reservation: Reservation) -> Result<(Start, Option<u64>), Fault> {
        let e = self.entry(pid).ok_or(Fault::Stale)?;
        e.group.reserved(reservation).map_err(Fault::from)
    }

    /// True when the group of `pid` holds a live member other than `caller`.
    pub fn has_other_live(&self, pid: u16, caller: Id) -> bool {
        self.entry(pid).is_some_and(|e| e.group.has_other_live(caller))
    }

    /// True when the group of `pid` is sealed.
    pub fn is_sealed(&self, pid: u16) -> bool {
        self.entry(pid).is_some_and(|e| e.group.sealed())
    }

    /// Before `trap` of a thread exit with valid registers that leaves other
    /// members live: hold the caller's slot with an operation, so the exited
    /// member stays in the group until the kernel has finished with it.
    /// `None` for any other call, or when no other member is live.
    pub fn retain_exit(&mut self, who: Caller, frame: &SyscallFrame) -> Option<Op> {
        if !exit_registers(frame) {
            return None;
        }
        let id = self.caller(who).ok()?;
        if !self.has_other_live(who.pid, id) {
            return None;
        }
        self.entry_mut(who.pid)?.group.retain(id).ok()
    }

    /// Give back an operation `retain_exit` took. `false`: nothing held it.
    pub fn release_exit_op(&mut self, pid: u16, op: Op) -> bool {
        self.entry_mut(pid).is_some_and(|e| e.group.release(op).is_ok())
    }

    /// An exited member is off its CPU: release its operation, drop its
    /// published control word and unbind its kernel thread. The control word
    /// of a detached or sealed member is already gone (Gone or Invalid), which
    /// is expected. `false` only for another refusal.
    pub fn finish_exited_member(&mut self, pid: u16, op: Option<Op>, id: Id) -> bool {
        let Some(e) = self.entry_mut(pid) else { return false };
        if let Some(op) = op {
            let _ = e.group.release(op);
        }
        let acked = matches!(e.group.ack_published(id), Ok(()) | Err(Error::Gone | Error::Invalid));
        for m in e.members.iter_mut() {
            if m.is_some_and(|bound| bound.id == id) {
                *m = None;
            }
        }
        acked
    }

    /// Stage E5b: the control word `bind_control` recorded for the caller,
    /// if it is a bound joinable child.
    pub fn exit_control(&self, who: Caller) -> Option<(u64, u64)> {
        let e = self.entry(who.pid).filter(|e| e.generation == who.pid_generation)?;
        e.members.iter().flatten()
            .find(|m| m.tid == who.tid && m.generation == who.tid_generation)
            .and_then(|m| m.control)
    }

    /// Stage E5b (F5): a committed child that could not be bound, or not
    /// made runnable, leaves the group without sealing it: it exits with
    /// code 0, its control word, if any, is dropped, and a kernel thread
    /// bound to it is unbound. Gone or Invalid from the acknowledgement is
    /// expected (a detached child is swept by its exit). `false` only for
    /// another refusal.
    pub fn abandon(&mut self, pid: u16, id: Id) -> bool {
        let Some(e) = self.entry_mut(pid) else { return false };
        let _ = e.group.exit(id, 0);
        let acked = matches!(e.group.ack_published(id), Ok(()) | Err(Error::Gone | Error::Invalid));
        for m in e.members.iter_mut() {
            if m.is_some_and(|bound| bound.id == id) {
                *m = None;
            }
        }
        acked
    }

    /// Stage E6a: record the stack indexes a spawn of exactly this process
    /// generation is reclaiming (`mask`), or clear them (0). No such group:
    /// nothing changes.
    pub fn set_evicting(&mut self, pid: u16, generation: u32, mask: u8) {
        if let Some(e) = self.entry_mut(pid).filter(|e| e.generation == generation) {
            e.evicting_mask = mask;
        }
    }

    /// Stage E6a: a spawn of exactly this process generation is reclaiming
    /// stacks it took from the process's other slots.
    pub fn is_evicting(&self, pid: u16, generation: u32) -> bool {
        self.entry(pid).is_some_and(|e| e.generation == generation && e.evicting_mask != 0)
    }

    /// Seal the group of exactly this process generation. `false` when the
    /// table holds no such group.
    pub fn kill_process(&mut self, pid: u16, generation: u32) -> bool {
        let Some(e) = self.entry_mut(pid).filter(|e| e.generation == generation) else { return false };
        e.group.kill();
        true
    }

    /// Commit a reservation in the group that issued it. The lookup is by pid
    /// only: the reservation is generation-bound, so a process killed in the
    /// gap still rolls back in its own group.
    pub fn commit(&mut self, pid: u16, reservation: Reservation, result: Allocation)
        -> Result<Start, Fault> {
        let e = self.entry_mut(pid).ok_or(Fault::Stale)?;
        e.group.commit(reservation, result).map_err(Fault::from)
    }

    /// Route a checked result. Stage E2: an exit that did not seal the group
    /// is a `ThreadExit`, settled by the glue; `route` no longer refuses, and
    /// a `Refuse` would still kill the group here.
    pub fn settle(&mut self, pid: u16, frame: &SyscallFrame, result: Result<Effect, Fault>) -> Route {
        let sealed = self.entry(pid).is_some_and(|e| e.group.sealed());
        let next = route(result, sealed, frame.rdi as i64);
        if next == Route::Refuse {
            if let Some(e) = self.entry_mut(pid) {
                e.group.kill();
            }
        }
        next
    }

    /// The process is gone: seal its group and free the slot once drained.
    /// `true` when no slot holds this (pid, generation) any more.
    pub fn release(&mut self, pid: u16, generation: u32) -> bool {
        let Some(slot) = self.slots.iter_mut()
            .find(|s| s.as_ref().is_some_and(|e| e.pid == pid && e.generation == generation))
        else {
            return true;
        };
        if let Some(e) = slot.as_mut() {
            e.group.kill();
            if !e.group.drained() {
                return false;
            }
        }
        *slot = None;
        true
    }
}
