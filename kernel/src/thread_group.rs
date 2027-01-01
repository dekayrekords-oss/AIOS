//! Serialized, allocator-free process/thread transitions for use under one
//! scheduler guard. No user addresses are dereferenced here. Map records
//! come from a trusted owner. The adapter must keep real page and operation
//! references until the corresponding release is acknowledged.
use crate::sched_model::cpu_budget::{Budget, Limit, Usage};
use crate::thread_model as policy;
use crate::waitq_model::{BucketQueue, CompletionEvent, WaitEntry, WaitKey, WaitSlotState};
use core::sync::atomic::{AtomicU32, Ordering};

const COUNT: usize = policy::MAX_USER_THREADS_PER_PROCESS as usize;
const _: () = assert!(COUNT <= crate::sched_model::MAX_THREADS && COUNT <= 31);
static EPOCH: AtomicU32 = AtomicU32::new(1);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Gone, Busy, Sealed, Invalid, NotExecutable, NotWritable, Foreign, Full,
    Resources, Exhausted, NoCpu, InFlight, Detached, WouldCycle, Clock,
}
pub type Result<T> = core::result::Result<T, Error>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Id(u64);
/// Exhaustion retires allocation. A zero epoch must never become usable again.
pub const fn next_generation(n: u32) -> Option<u32> {
    if n == 0 { None } else { n.checked_add(1) }
}
impl Id {
    pub fn raw(self) -> u64 { self.0 }
    fn issue(index: usize) -> Result<Self> {
        let n = EPOCH.fetch_update(Ordering::Relaxed, Ordering::Relaxed, next_generation)
            .map_err(|_| Error::Exhausted)?;
        Ok(Self(policy::pack_id((index + 1) as u16, n)))
    }
    fn index(self) -> usize { policy::unpack_tid(self.0) as usize - 1 }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Access { Execute, Write, Read }
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Page { pub base: u64, pub frame: u64, pub access: Access }

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Spawn {
    pub entry: u64, pub arg: u64, pub bytes: u64, pub flags: u64, pub control: u64, pub tls: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Start {
    pub id: Id, pub entry: u64, pub arg: u64, pub sp: u64, pub tls: u64,
    pub pages: u64, pub ordinary_mask: u32, pub is_rt: bool,
}

// Opaque generation-bound proofs. A copy after completion must be harmless.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Reservation(Id, Id);
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Op(Id, u64);
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Park(Id, Id, u64);
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Run(Id, u64, usize);
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Join { Waiting(Park), Ready(i64) }
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Allocation { Mapped, NoFrame, NoPin, MapFailed }

/// A process owns one service endpoint, shared by its threads. Closing
/// the group revokes it once, even when pins keep teardown pending.
pub trait Endpoint {
    fn revoke(&mut self);
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Phase { Preparing(Id), Live, Exited(i64), Retired }

#[derive(Clone, Copy, Debug)]
struct Task {
    start: Start,
    phase: Phase,
    control: Option<WaitKey>,
    waiter: Option<Id>,
    waiting: Option<(Id, WaitSlotState)>,
    op: Option<Op>,
}
impl Task {
    fn id(self) -> Id { self.start.id }
}

#[derive(Clone, Copy, Default, Debug, Eq, PartialEq)]
pub struct Counts {
    pub publications: u64, pub wakes: u64, pub cancels: u64,
    pub timeouts: u64, pub releases: u64, pub consumed: u64,
}

pub struct Group<E: Endpoint> {
    service: E,
    sealed: bool,
    owner: Id,
    slots: [Option<Task>; COUNT],
    memory: [Option<Page>; 16],
    queue: BucketQueue,
    epoch: u64,
    session: Option<Run>,
    budget: Budget,
    counts: Counts,
}

impl<E: Endpoint> Group<E> {
    pub fn new(service: E, limit: Limit, affinity: u32, rt_reserved: u32, now: u64) -> Result<Self> {
        let allowed = affinity & !rt_reserved & limit.mask();
        if allowed == 0 { return Err(Error::NoCpu); }
        let owner = Id::issue(0)?;
        let mut slots = [None; COUNT];
        // The pre-existing parent owns a process stack outside this adapter.
        slots[0] = Some(Task {
            start: Start { id: owner, entry: 0, arg: 0, sp: 0, tls: 0, pages: 0,
                           ordinary_mask: allowed, is_rt: false },
            phase: Phase::Live, control: None, waiter: None, waiting: None, op: None,
        });
        Ok(Self { service, sealed: false, owner, slots, memory: [None; 16],
            queue: BucketQueue::new(), epoch: 0, session: None,
            budget: Budget::new(limit, false, now), counts: Counts::default() })
    }

    pub fn owner(&self) -> Id { self.owner }
    pub fn service(&self) -> &E { &self.service }
    pub fn sealed(&self) -> bool { self.sealed }
    pub fn drained(&self) -> bool {
        self.sealed && self.session.is_none() && self.slots.iter().all(Option::is_none)
            && self.queue.is_empty() && self.memory.iter().all(Option::is_none)
    }
    pub fn counts(&self) -> Counts { self.counts }
    pub fn usage(&self) -> Usage { self.budget.usage() }
    pub fn remaining(&self, now: u64) -> u64 { self.budget.remaining(now) }
    pub fn pending(&self) -> usize { self.queue.len() }
    pub fn occupied(&self) -> usize { self.slots.iter().flatten().count() }
    fn next(&mut self) -> Result<u64> {
        self.epoch = self.epoch.checked_add(1).ok_or(Error::Exhausted)?;
        Ok(self.epoch)
    }
    fn slot(&self, id: Id) -> Result<Task> {
        self.slots[id.index()].filter(|t| t.id()==id).ok_or(Error::Gone)
    }
    fn live(&self, id: Id) -> Result<Task> {
        if self.sealed { return Err(Error::Sealed); }
        let t = self.slot(id)?;
        if t.phase != Phase::Live { return Err(Error::Gone); }
        Ok(t)
    }
    fn caller(&self, id: Id) -> Result<Task> {
        let t = self.live(id)?;
        if t.waiting.is_some() { return Err(Error::Busy); }
        Ok(t)
    }
    fn put(&mut self, t: Task) { self.slots[t.id().index()] = Some(t); }

    pub fn identify(&self, raw: u64) -> Result<Id> {
        let tid = policy::unpack_tid(raw);
        if tid == 0 || tid as usize > COUNT || policy::unpack_generation(raw) == 0
            || policy::pack_id(tid, policy::unpack_generation(raw)) != raw { return Err(Error::Invalid); }
        self.live(Id(raw)).map(|t| t.id())
    }
    pub fn registers(&self, id: Id) -> Result<Start> { Ok(self.live(id)?.start) }

    pub fn map(&mut self, page: Page) -> Result<()> {
        if self.sealed { return Err(Error::Sealed); }
        let valid = |v: u64| v % policy::PAGE_SIZE == 0 && v != 0;
        if !valid(page.base) || !valid(page.frame) || page.base < policy::USER_MIN
            || page.base > policy::USER_TOP - (policy::PAGE_SIZE-1)
            || policy::overlaps_stack_window(page.base, 1)
            || self.memory.iter().flatten().any(|p| p.base == page.base || p.frame == page.frame)
        { return Err(Error::Invalid); }
        *self.memory.iter_mut().find(|p| p.is_none()).ok_or(Error::Full)? = Some(page);
        Ok(())
    }
    fn mapping(&self, va: u64) -> Option<Page> {
        self.memory.iter().flatten().find(|p| p.base == va & !(policy::PAGE_SIZE-1)).copied()
    }
    fn tls(&self, base: u64) -> Result<()> {
        if !policy::tls_base_valid(base) { return Err(Error::Invalid); }
        if base != 0 && self.mapping(base).is_none() { return Err(Error::Foreign); }
        Ok(())
    }
    pub fn set_tls(&mut self, caller: Id, value: u64) -> Result<()> {
        let mut t = self.caller(caller)?;
        self.tls(value)?;
        t.start.tls = value;
        self.put(t);
        Ok(())
    }

    /// Reserve identity, stack extent and control pin as one transition.
    /// The physical allocation is deliberately outside this serialized step.
    pub fn prepare(&mut self, caller: Id, req: Spawn) -> Result<Reservation> {
        let parent = self.caller(caller)?;
        if !policy::flags_valid(req.flags) { return Err(Error::Invalid); }
        if self.mapping(req.entry).is_none_or(|p| p.access != Access::Execute)
            || req.entry >= policy::USER_TOP { return Err(Error::NotExecutable); }
        self.tls(req.tls)?;
        let control = if req.flags & policy::FLAG_DETACHED != 0 {
            if req.control != 0 { return Err(Error::Invalid); }
            None
        } else {
            if !policy::control_va_shape_valid(req.control) { return Err(Error::Invalid); }
            let p = self.mapping(req.control).filter(|p| p.access == Access::Write).ok_or(Error::NotWritable)?;
            let key = WaitKey::new(p.frame + (req.control - p.base));
            if self.slots.iter().flatten().any(|t| t.control==Some(key)) { return Err(Error::Busy); }
            Some(key)
        };
        // Each child has a separate slot, including its unmapped guard.
        // A zero request is always 16 pages, never the last child's size.
        let pages = policy::resolve_stack_pages(req.bytes, None).map_err(|_| Error::Invalid)?;
        let index = (1..COUNT).find(|&i| self.slots[i].is_none()).ok_or(Error::Full)?;
        let id = Id::issue(index)?;
        let sp = policy::slot_top(policy::unpack_tid(id.raw()));
        let t = Task {
            start: Start { id, entry: req.entry, arg: req.arg, sp, tls: req.tls, pages,
                ordinary_mask: parent.start.ordinary_mask & self.budget.mask(),
                is_rt: policy::child_is_rt(parent.start.is_rt) },
            phase: Phase::Preparing(caller), control, waiter: None, waiting: None, op: None,
        };
        if t.start.ordinary_mask == 0 { return Err(Error::NoCpu); }
        self.put(t);
        Ok(Reservation(caller, id))
    }
    pub fn commit(&mut self, reservation: Reservation, result: Allocation) -> Result<Start> {
        let Reservation(caller,id) = reservation;
        let mut t = self.slot(id)?;
        if t.phase != Phase::Preparing(caller) { return Err(Error::Gone); }
        let parent = self.live(caller);
        if result != Allocation::Mapped || parent.is_err() {
            self.slots[id.index()] = None;
            self.sweep();
            parent?;
            return Err(Error::Resources);
        }
        t.phase = Phase::Live;
        self.put(t);
        Ok(t.start)
    }
    pub fn retain(&mut self, thread: Id) -> Result<Op> {
        let mut t = self.caller(thread)?;
        if t.op.is_some() { return Err(Error::InFlight); }
        let op=Op(thread, self.next()?);
        t.op = Some(op); self.put(t);
        Ok(op)
    }
    pub fn release(&mut self, op: Op) -> Result<()> {
        let mut t = self.slot(op.0)?;
        if t.op != Some(op) { return Err(Error::Gone); }
        t.op = None;
        self.put(t);
        self.counts.releases += 1;
        self.sweep();
        Ok(())
    }

    /// Stage E2 (OQ1): forget every mirrored page. The adapter mirrors the
    /// pages one call names and clears them again before the call ends.
    pub fn clear_mirror(&mut self) { self.memory.fill(None); }
    /// The plan of a pending reservation and the physical address of its
    /// control word, only while that reservation is still preparing.
    pub fn reserved(&self, r: Reservation) -> Result<(Start, Option<u64>)> {
        let Reservation(caller, id) = r;
        let t = self.slot(id)?;
        if t.phase != Phase::Preparing(caller) { return Err(Error::Gone); }
        Ok((t.start, t.control.map(|k| k.phys_page + u64::from(k.offset))))
    }
    /// True when a member other than `caller` is live.
    pub fn has_other_live(&self, caller: Id) -> bool {
        self.slots.iter().flatten().any(|t| t.id() != caller && t.phase == Phase::Live)
    }
    /// The exit status of `id` has been published outside the group: drop its
    /// control word so the slot and the word can be reused.
    pub fn ack_published(&mut self, id: Id) -> Result<()> {
        let mut t = self.slot(id)?;
        if !matches!(t.phase, Phase::Exited(_)) { return Err(Error::Invalid); }
        t.control = None;
        self.put(t);
        self.sweep();
        Ok(())
    }

    pub fn dispatch(&mut self, thread: Id, cpu: usize, local: u64, now: u64) -> Result<Run> {
        let t = self.caller(thread)?;
        if cpu >= 32 || t.start.ordinary_mask & (1u32 << cpu) == 0 { return Err(Error::NoCpu); }
        if self.session.is_some() || !self.budget.eligible(cpu, now) { return Err(Error::Busy); }
        let token = Run(thread, self.next()?, cpu);
        if !self.budget.start(thread.raw(), cpu, local, now) { return Err(Error::Clock); }
        self.session = Some(token);
        Ok(token)
    }
    pub fn switch_out(&mut self, token: Run, local: u64, now: u64) -> Result<()> {
        if self.session != Some(token) { return Err(Error::Gone); }
        if !self.budget.finish(token.0.raw(), token.2, local, now) { return Err(Error::Clock); }
        self.session = None;
        self.sweep();
        Ok(())
    }

    fn busy(&self, t: Task) -> bool {
        t.op.is_some() || self.session.is_some_and(|r| r.0 == t.id())
    }
    fn free(&mut self, t: Task) {
        debug_assert!(!self.busy(t));
        self.slots[t.id().index()] = None;
    }
    fn sweep(&mut self) {
        for i in 0..COUNT {
            if let Some(t) = self.slots[i] {
                match t.phase {
                    Phase::Preparing(_) | Phase::Live => {}
                    Phase::Exited(_) if t.control.is_some() && !self.sealed => {}
                    _ if self.busy(t) => {}
                    _ => self.free(t),
                }
            }
        }
        if self.sealed && self.occupied()==0 { self.memory.fill(None); }
    }

    // Only the waiting thread may consume an already reserved join. A
    // wake is a hint. Retrying the join reads the published status once.
    pub fn join(&mut self, caller: Id, target: Id) -> Result<Join> {
        let mut me = self.caller(caller)?;
        if caller == target { return Err(Error::WouldCycle); }
        let mut child = self.slot(target)?;
        let key = child.control.ok_or(Error::Detached)?;
        if child.waiter.is_some_and(|w| w != caller) { return Err(Error::Busy); }
        match child.phase {
            Phase::Exited(code) => {
                if self.busy(child) { return Err(Error::InFlight); }
                self.free(child);
                self.counts.consumed += 1;
                return Ok(Join::Ready(code));
            }
            Phase::Live => {}
            _ => return Err(Error::Gone),
        }
        let mut step = target;
        for _ in 0..COUNT {
            let Some((next,_)) = self.live(step)?.waiting else { break };
            if next == caller { return Err(Error::WouldCycle); }
            step = next;
        }
        let gen = self.next()?;
        let entry = WaitEntry { key, tid: policy::unpack_tid(caller.raw()), gen, cr3: self.owner.raw() };
        if !self.queue.push(entry) { return Err(Error::Full); }
        child.waiter = Some(caller);
        me.waiting = Some((target, WaitSlotState::parked(gen)));
        self.put(child); self.put(me);
        Ok(Join::Waiting(Park(caller, target, gen)))
    }

    pub fn interrupt(&mut self, park: Park, event: CompletionEvent) -> Result<()> {
        if !matches!(event, CompletionEvent::Cancel | CompletionEvent::Timeout) {
            return Err(Error::Invalid);
        }
        self.stop_wait(park,event)
    }
    fn stop_wait(&mut self, park: Park, event: CompletionEvent) -> Result<()> {
        let Park(who, target, gen) = park;
        let mut t = self.live(who)?;
        let (id, mut state) = t.waiting.ok_or(Error::Gone)?;
        let mut child = self.slot(target)?;
        if id != target || child.waiter != Some(who) || !state.try_complete(gen, event)
            || !self.queue.remove_tid_gen(policy::unpack_tid(who.raw()), gen) {
            return Err(Error::Gone);
        }
        if event == CompletionEvent::Timeout { self.counts.timeouts += 1; }
        else { self.counts.cancels += 1; }
        t.waiting = None;
        child.waiter = None;
        self.put(t); self.put(child);
        Ok(())
    }

    pub fn status(&self, caller: Id, target: Id) -> Result<Option<i64>> {
        self.live(caller)?;
        let t=self.slot(target)?;
        if t.control.is_none() { return Err(Error::Detached); }
        match t.phase {
            Phase::Live => Ok(None),
            Phase::Exited(v) => Ok(Some(v)),
            _ => Err(Error::Gone),
        }
    }
    fn publish(&mut self, t: Task) {
        let Some(key) = t.control else { return };
        self.counts.publications += 1;
        let Some(waiter) = t.waiter else { return };
        let owner = self.owner.raw();
        let slots = &mut self.slots;
        // The same protected critical section covers state then notification.
        let woke = self.queue.pop_matching(key, 1, |e| {
            let Some(me) = &mut slots[waiter.index()] else { return false };
            if me.id()!=waiter || e.tid!=policy::unpack_tid(waiter.raw()) || e.cr3!=owner { return false; }
            let Some((id, mut state)) = me.waiting else { return false };
            if id != t.id() || !state.try_complete(e.gen, CompletionEvent::Wake) { return false; }
            me.waiting=None;
            true
        });
        assert!(woke == 1, "a published waiter wakes exactly once");
        self.counts.wakes += woke;
    }

    /// Terminal transition for an individual member. Exit while parked is
    /// cancellation by the supervisor, never a second signal to the waiter.
    pub fn exit(&mut self, id: Id, code: i64) -> Result<()> {
        let mut t = self.live(id)?;
        if let Some((target,state)) = t.waiting {
            self.stop_wait(Park(id,target,state.gen), CompletionEvent::Kill)?;
            t = self.live(id)?;
        }
        // A waiter may have left after publication and before consuming.
        for old in self.slots.iter_mut().flatten() {
            if old.waiter == Some(id) { old.waiter = None; }
        }
        t.start.tls = 0;
        t.phase = Phase::Exited(code);
        self.put(t);
        self.publish(t);
        if !self.slots.iter().flatten().any(|s| s.phase==Phase::Live) {
            self.kill();
        } else {
            self.sweep();
        }
        Ok(())
    }
    /// The process endpoint disappears immediately. Acknowledged operations,
    /// outstanding startup and a CPU switch-out may keep actual pages pinned.
    pub fn kill(&mut self) {
        if self.sealed { return; }
        for i in 0..COUNT {
            if let Some(t) = self.slots[i] {
                if let Some((id, state)) = t.waiting {
                    // A static message: the panic line prints plain strings only.
                    if self.stop_wait(Park(t.id(), id, state.gen), CompletionEvent::Kill).is_err() {
                        panic!("registered waiter has exactly one queue entry");
                    }
                }
            }
        }
        self.sealed = true;
        self.service.revoke();
        for t in self.slots.iter_mut().flatten() {
            t.start.tls=0;
            if !matches!(t.phase, Phase::Preparing(_)) { t.phase = Phase::Retired; }
            t.waiter=None;
        }
        self.sweep();
    }
}
impl<E: Endpoint> Drop for Group<E> {
    fn drop(&mut self) {
        // No actual mapping may be released from Drop. The owner of real
        // references must retain the group until drained() has succeeded.
        if !self.sealed { self.service.revoke(); }
    }
}

pub const THREAD_SPAWN: u64 = 43;
pub const THREAD_EXIT: u64 = 44;
pub const THREAD_SELF: u64 = 45;
pub const SET_TLS: u64 = 46;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Effect { Allocate(Reservation), Terminate, Return(u64) }

impl<E: Endpoint> Group<E> {
    /// The current identity is supplied by the scheduler. Arguments never
    /// identify the acting thread. This is a host adapter, not an MSR write.
    pub fn request(&mut self, caller: Id, number: u64, argv: [u64; 6]) -> Result<Effect> {
        self.caller(caller)?;
        let [a,b,c,d,e,f]=argv;
        match number {
            THREAD_SPAWN => self.prepare(caller, Spawn {
                entry:a, arg:b, bytes:c, flags:d, control:e, tls:f
            }).map(Effect::Allocate),
            THREAD_EXIT => { self.exit(caller, a as i64)?; Ok(Effect::Terminate) }
            THREAD_SELF => Ok(Effect::Return(caller.raw())),
            SET_TLS => { self.set_tls(caller,a)?; Ok(Effect::Return(0)) }
            _ => Err(Error::Invalid),
        }
    }
    /// A snapshot under the same guard. Never trust a user-writable copy as
    /// truth. A live adapter must store the state word with release ordering.
    pub fn record(&self, reader: Id, target: Id) -> Result<[u8;policy::CONTROL_BYTES]> {
        let result = self.status(reader,target)?;
        let state = if result.is_some() { policy::CONTROL_STATE_EXITED } else { policy::CONTROL_STATE_RUNNING };
        let mut b = [0;policy::CONTROL_BYTES];
        b[policy::CONTROL_OFF_STATE..][..4].copy_from_slice(&state.to_le_bytes());
        b[policy::CONTROL_OFF_CODE..][..8].copy_from_slice(&result.unwrap_or(0).to_le_bytes());
        b[policy::CONTROL_OFF_TID..][..8].copy_from_slice(&target.raw().to_le_bytes());
        b[policy::CONTROL_OFF_STACK_TOP..][..8].copy_from_slice(&self.slot(target)?.start.sp.to_le_bytes());
        Ok(b)
    }
}

#[cfg(thread_words)]
#[path = "thread_entry.rs"]
pub mod entry;
