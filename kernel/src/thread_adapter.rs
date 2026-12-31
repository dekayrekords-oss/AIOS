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
    Access, Allocation, Effect, Endpoint, Error, Group, Id, Page, Reservation, Start, SET_TLS,
    THREAD_SPAWN,
};
use crate::thread_model as policy;

const REQUEST: u64 = 56;
const PAGE: u64 = policy::PAGE_SIZE;
const PAGE_BYTES: usize = policy::PAGE_SIZE as usize;
const MEMBERS: usize = policy::MAX_USER_THREADS_PER_PROCESS as usize;
/// The group mirrors at most 16 pages; the shadow records the same entries.
const SHADOW: usize = 16;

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
    Refuse,
}

/// Pure routing. A fault returns the legacy value. A thread exit leaves the
/// process only when it sealed the group; otherwise it is refused.
pub fn route(result: Result<Effect, Fault>, sealed: bool, code: i64) -> Route {
    match result {
        Err(fault) => Route::Return(fault.legacy()),
        Ok(Effect::Return(value)) => Route::Return(value),
        Ok(Effect::Allocate(reservation)) => Route::Commit(reservation),
        Ok(Effect::Terminate) if sealed => Route::ProcessExit(code),
        Ok(Effect::Terminate) => Route::Refuse,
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
}

struct Entry<E: Endpoint> {
    pid: u16,
    generation: u32,
    group: Group<E>,
    /// Kernel thread bound to each group slot, indexed like the group.
    members: [Option<Member>; MEMBERS],
    /// Pages mirrored into the group, which keeps its own copy private.
    shadow: [Option<Page>; SHADOW],
}

fn word(bytes: &[u8], at: usize) -> u64 {
    let mut value = [0u8; 8];
    value.copy_from_slice(&bytes[at..at + 8]);
    u64::from_le_bytes(value)
}

impl<E: Endpoint> Entry<E> {
    /// Mirror the page at `base` as the current walk shows it. The walk is
    /// authoritative, whatever was mirrored before: a page that is missing,
    /// not user, executable where `execute` is false, changed since it was
    /// mirrored (the group has no unmap) or refused by the group is Denied.
    /// A full mirror is Exhausted.
    fn mirror(&mut self, base: u64, walk: &impl Walk, execute: bool) -> Result<Page, Fault> {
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
        if let Some(old) = self.shadow.iter().flatten().find(|p| p.base == base) {
            return if *old == page { Ok(page) } else { Err(Fault::Denied) };
        }
        match self.group.map(page) {
            Ok(()) => {}
            Err(Error::Full) => return Err(Fault::Exhausted),
            Err(_) => return Err(Fault::Denied),
        }
        if let Some(free) = self.shadow.iter_mut().find(|p| p.is_none()) {
            *free = Some(page);
        }
        Ok(page)
    }

    /// Mirror the one or two pages covering the descriptor; any that cannot
    /// be mirrored refuses the call. When the scratch copy carries the v1
    /// header, also mirror the entry, control and TLS pages it names, with
    /// the same refusal. Only kernel scratch is read here.
    fn descriptor(&mut self, address: u64, scratch: &Scratch, walk: &impl Walk)
        -> Result<[Option<Page>; 2], Fault> {
        let first = address & !(PAGE - 1);
        let last = (address + REQUEST - 1) & !(PAGE - 1);
        let mut pages = [Some(self.mirror(first, walk, false)?), None];
        if last != first {
            pages[1] = Some(self.mirror(last, walk, false)?);
        }
        let at = (address - first) as usize;
        let bytes = &scratch.as_flattened()[at..at + REQUEST as usize];
        if bytes[..8] == [1, 0, REQUEST as u8, 0, 0, 0, 0, 0] {
            for offset in [8, 40, 48] {
                let va = word(bytes, offset);
                if (policy::USER_MIN..policy::USER_TOP).contains(&va) {
                    self.mirror(va & !(PAGE - 1), walk, true)?;
                }
            }
        }
        Ok(pages)
    }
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
    pub fn open(&mut self, who: Caller, make: impl FnOnce() -> Result<Group<E>, Error>)
        -> Result<Id, Fault> {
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
                return self.caller(who);
            }
            self.slots[i] = None;
        }
        let i = self.slots.iter().position(Option::is_none).ok_or(Fault::Exhausted)?;
        let group = make().map_err(Fault::from)?;
        let owner = group.owner();
        let mut members = [None; MEMBERS];
        members[0] = Some(Member { tid: who.tid, generation: who.tid_generation, id: owner });
        self.slots[i] = Some(Entry {
            pid: who.pid, generation: who.pid_generation, group, members, shadow: [None; SHADOW],
        });
        Ok(owner)
    }

    /// Bind a live group member to the kernel thread that runs it.
    pub fn bind(&mut self, who: Caller, child: Id) -> Result<(), Fault> {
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
        e.members[index] = Some(Member { tid: who.tid, generation: who.tid_generation, id: child });
        Ok(())
    }

    /// Phase 2, under the scheduler guard: resolve the caller, mirror the
    /// pages the scratch copy names, build the borrowed views and run `trap`.
    /// A refused fetch passes no pages and lets `trap` refuse. A required
    /// page the current walk does not allow refuses before `trap`.
    pub fn trap(&mut self, who: Caller, frame: &SyscallFrame, fetched: Fetch,
                scratch: &Scratch, walk: &impl Walk) -> Result<Effect, Fault> {
        let id = self.caller(who)?;
        let e = self.entry_mut(who.pid).ok_or(Fault::Stale)?;
        let mut pages = [None; 2];
        if e.group.registers(id).is_ok() {
            if let Fetch::Copied(address) = fetched {
                if gate(frame) == Some(address) {
                    pages = e.descriptor(address, scratch, walk)?;
                }
            } else if frame.rax == SET_TLS && frame.rsi == 0 && frame.rdx == 0
                && frame.r10 == 0 && frame.r8 == 0 && frame.rdi != 0
                && policy::tls_base_valid(frame.rdi) {
                e.mirror(frame.rdi & !(PAGE - 1), walk, true)?;
            }
        }
        let owner = e.group.owner();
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
        e.group.trap(id, frame, views)
    }

    /// Commit a reservation in the group that issued it. The lookup is by pid
    /// only: the reservation is generation-bound, so a process killed in the
    /// gap still rolls back in its own group.
    pub fn commit(&mut self, pid: u16, reservation: Reservation, result: Allocation)
        -> Result<Start, Fault> {
        let e = self.entry_mut(pid).ok_or(Fault::Stale)?;
        e.group.commit(reservation, result).map_err(Fault::from)
    }

    /// Route a checked result. An exit that did not seal the group kills it
    /// and is refused.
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
