//! Host checks for Stage E5b: syscall 43 creates a runnable sibling thread.
//!
//! Live syscall 43 now commits `Allocation::Mapped` when Phase 1.5 mapped a
//! stack and G2 found the control word still mapped and the process able to
//! take the child (`g2_prepare_spawn`: running, not reaping, a thread slot
//! free, a CPU mask from the live process policy). The child is bound to its
//! kernel thread, its joinable control record is written `RUNNING`, and it
//! is made runnable with the parent's process, address space and the
//! spawn's TLS as its FS base, on its own stack (the record becomes `Live`).
//! Every refusal after Phase 1.5 (F3 process or control, F4 commit, F5 bind)
//! hands the stack back to the process in the same G2. A thread exit that
//! leaves other members live hands its operation and member to its kernel
//! thread under G1, writes a joinable child's control record `EXITED`, and
//! wakes the joiners after G1 and the pin; `finish_thread` releases the
//! member; the reap reclaims every stack.
//!
//! [REAL glue / MODEL hooks] tests run the real `thread_kernel::run` and
//! `call` over a model kernel that owns frames, page-table entries, a thread
//! table, a run queue and control words, so after every call: (I1) every
//! frame out is held by exactly one record; (I2) every mapped page belongs
//! to a mapped or live record; (I4) at most one record per slot, a live one
//! owned by a present thread; (I5) no guard held and no pin live. The
//! [GUARD] tests pin the real `Live` hooks and the `proc` sources these
//! models stand for. Host-only: nothing here runs a thread on a CPU.
use groups::syscall::SyscallFrame;
use groups::thread_adapter::{Caller, Leaf, Table};
use groups::thread_group::entry::Fault;
use groups::thread_group::{Id, Op, Start};
use groups::thread_kernel::{call, run, Done, Kernel, TakeRetired, Threads};
use groups::thread_model::{slot_top, usable_range, CONTROL_STATE_EXITED, CONTROL_STATE_RUNNING, PAGE_SIZE};
use groups::thread_proc::{group_cpu_policy, initial_thread_frame, GroupCpuPolicy, InitialFrame, StackSlotState,
                          ThreadStackRecord};
use groups::thread_v1::{self as sdk, Call, Packet};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

const GLUE: &str = include_str!("../../kernel/src/thread_kernel.rs");
const PROC: &str = include_str!("../../kernel/src/proc.rs");
const STACK: &str = include_str!("../../kernel/src/mm/stack.rs");
const ADAPTER: &str = include_str!("../../kernel/src/thread_adapter.rs");
const WAITQ: &str = include_str!("../../kernel/src/waitq.rs");

const TEXT: u64 = 0x20_000;
const CONTROL: u64 = 0x40_000;
/// A second control word on the same page (32-byte aligned).
const CONTROL2: u64 = CONTROL + 0x40;
const TLS: u64 = 0x70_000;
const IN: u64 = 0x10_0000;
const ARG: u64 = 0x5eed_0000_0001;
/// Every page of the model maps at its address plus this.
const PHYS_OFFSET: u64 = 0x200_0000;
const MAIN: Caller = Caller { pid: 5, pid_generation: 3, tid: 9, tid_generation: 7 };
/// 4097 bytes round to 2 pages; 65536 bytes are 16 pages.
const SMALL: u64 = 4097;
const LARGE: u64 = 65536;
/// The kernel threads of the model; slot 0 is never handed out.
const KTHREADS: usize = 16;
/// `mm::stack::NOT_REUSABLE` (D6).
const NOT_REUSABLE: u16 = u16::MAX;
/// `proc::RETAINED_STACK_FRAMES_MAX`: retired frames a process keeps.
const RETAINED_STACK_FRAMES_MAX: u64 = 1024;

// ---- Source helpers ---------------------------------------------------------

/// `source` without its comment lines (`//`, `///`, `//!`).
fn code_only(source: &str) -> String {
    source
        .lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .map(|l| format!("{l}\n"))
        .collect()
}

/// Offset of `needle`, which must occur exactly once in `text`.
fn once(text: &str, needle: &str) -> usize {
    assert_eq!(text.matches(needle).count(), 1, "`{needle}` must appear exactly once");
    text.find(needle).unwrap_or(0)
}

/// The text from `start` up to, not including, the next `end`.
fn between<'a>(source: &'a str, start: &str, end: &str) -> &'a str {
    let at = once(source, start);
    let rest = &source[at..];
    let stop = rest.find(end).unwrap_or_else(|| panic!("missing `{end}` after `{start}`"));
    &rest[..stop]
}

fn in_order(text: &str, needles: &[&str]) {
    let at: Vec<usize> = needles.iter().map(|n| once(text, n)).collect();
    assert!(at.windows(2).all(|w| w[0] < w[1]), "out of order: {needles:?}");
}

// ---- Model kernel -----------------------------------------------------------

/// One kernel thread slot of the model (the fields `proc` sets for a
/// spawned thread).
#[derive(Clone, Copy, Default)]
struct KThread {
    present: bool,
    generation: u32,
    pid: u16,
    runnable: bool,
    fs_base: u64,
    affinity: u32,
    first: Option<InitialFrame>,
    stash: Option<(Option<Op>, Id)>,
}

/// What G2's `k.leaf` re-walk, `g2_prepare_spawn`, the commit or Phase 1.5
/// meet, changed in the gap between G1 and G2 (applied at the first
/// `zero_stack_frames` of a spawn, which every mapped stack passes).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Gap {
    Nothing,
    /// F3 (a): no free kernel thread slot.
    SlotsFull,
    /// F3 (b): the live policy leaves the child no CPU.
    PolicyNarrowed(Option<GroupCpuPolicy>),
    /// F3 (c): the process is no longer running.
    NotRunning,
    /// F3 (d): the control page now maps another frame.
    ControlMoved,
    /// F4: the group is sealed (the process is being killed).
    GroupKilled,
}

#[derive(Default)]
struct State {
    held: Cell<bool>,
    locks: Cell<u32>,
    pins_live: Cell<u32>,
    pins_taken: Cell<u32>,
    pinnable: Cell<bool>,
    identity: Cell<Option<Caller>>,
    policy: Cell<Option<GroupCpuPolicy>>,
    running: Cell<bool>,
    slots_full: Cell<bool>,
    memory: RefCell<Vec<u8>>,
    space: RefCell<Vec<(u64, Leaf)>>,
    table: RefCell<Option<Box<Threads>>>,
    records: RefCell<[Option<ThreadStackRecord>; 7]>,
    frames: RefCell<BTreeSet<u64>>,
    mapped: RefCell<BTreeMap<u64, u64>>,
    next_run: Cell<u64>,
    allocs: Cell<u32>,
    zeroes: Cell<u32>,
    maps: Cell<u64>,
    unmaps: Cell<u64>,
    shootdowns: Cell<u32>,
    frees: Cell<u32>,
    takes: Cell<u32>,
    puts: Cell<u32>,
    reclaims: Cell<u32>,
    walks: Cell<u32>,
    // Stage E5b: the thread table, the run queue, the live count of the
    // process, control words (phys -> state, code, tid, stack top), wakes.
    kthreads: RefCell<Vec<KThread>>,
    runq: RefCell<Vec<u16>>,
    live_threads: Cell<u32>,
    control: RefCell<BTreeMap<u64, (u32, i64, u64, u64)>>,
    control_writes: Cell<u32>,
    wakes: RefCell<Vec<u64>>,
    g2_checks: RefCell<Vec<bool>>,
    stashes: Cell<u32>,
    bind_invariants: Cell<u32>,
    stack_invariants: Cell<u32>,
    // Injections.
    gap: Cell<Option<Gap>>,
    oom: Cell<bool>,
    map_refuse: Cell<Option<u64>>,
    unmap_stuck: Cell<bool>,
    f5_collide: Cell<bool>,
    spawn_fail: Cell<bool>,
    // Stage E5b-r2: the retained-stack quota, a refused reclaim, and the
    // runs handed to `release_orphan_stack` after G2.
    reclaim_refuse: Cell<bool>,
    quota_refusals: Cell<u32>,
    orphans: Cell<u32>,
}

struct Model(Rc<State>);

struct Held {
    state: Rc<State>,
    table: Option<Box<Threads>>,
}

impl Drop for Held {
    fn drop(&mut self) {
        assert!(self.state.held.get());
        self.state.held.set(false);
        *self.state.table.borrow_mut() = self.table.take();
    }
}

struct Pin(Rc<State>);

impl Drop for Pin {
    fn drop(&mut self) {
        assert!(!self.0.held.get(), "a pin is dropped under the scheduler lock");
        self.0.pins_live.set(self.0.pins_live.get() - 1);
    }
}

fn index(slot_tid: u16) -> usize {
    assert!((2..=8).contains(&slot_tid), "slot {slot_tid}");
    (slot_tid - 2) as usize
}

impl State {
    /// Phase 1.5: no guard, the pin held (the lock contract).
    fn phase15(&self) {
        assert!(!self.held.get(), "Phase 1.5 hook under the scheduler lock");
        assert_eq!(self.pins_live.get(), 1, "Phase 1.5 hook without the pin");
    }
    fn free(&self, base: u64, pages: u64) {
        if pages == 0 {
            return;
        }
        self.frees.set(self.frees.get() + 1);
        let mut frames = self.frames.borrow_mut();
        for i in 0..pages {
            assert!(frames.remove(&(base + i * PAGE_SIZE)), "frame 0x{:x} freed twice or never allocated", base + i * PAGE_SIZE);
        }
    }
    fn unmap(&self, slot_tid: u16, pages: u64, count: u64) {
        let (lo, _) = usable_range(slot_tid, pages);
        let mut mapped = self.mapped.borrow_mut();
        for i in 0..count {
            assert!(mapped.remove(&(lo + i * PAGE_SIZE)).is_some(), "unmap of an absent page");
        }
        self.unmaps.set(self.unmaps.get() + count);
    }
    /// The change made in the gap, once.
    fn apply_gap(&self) {
        match self.gap.take().unwrap_or(Gap::Nothing) {
            Gap::Nothing => {}
            Gap::SlotsFull => self.slots_full.set(true),
            Gap::PolicyNarrowed(p) => self.policy.set(p),
            Gap::NotRunning => self.running.set(false),
            Gap::ControlMoved => {
                for (base, leaf) in self.space.borrow_mut().iter_mut() {
                    if *base == CONTROL {
                        leaf.frame += 0x100_0000;
                    }
                }
            }
            Gap::GroupKilled => {
                let mut table = self.table.borrow_mut();
                assert!(table.as_mut().unwrap().kill_process(MAIN.pid, MAIN.pid_generation));
            }
        }
    }
}

impl Kernel for Model {
    type Guard = Held;
    type Pin = Pin;
    fn lock(&mut self) -> Held {
        let s = &self.0;
        assert!(!s.held.get(), "the scheduler lock is taken twice");
        s.held.set(true);
        s.locks.set(s.locks.get() + 1);
        let table = s.table.borrow_mut().take();
        Held { state: s.clone(), table }
    }
    fn threads(guard: &mut Held) -> &mut Threads {
        guard.table.as_deref_mut().unwrap()
    }
    fn identity(guard: &mut Held) -> Option<Caller> {
        guard.state.identity.get()
    }
    fn pin(&mut self, _pid: u16) -> Option<Pin> {
        let s = &self.0;
        assert!(!s.held.get(), "pin_aspace takes the scheduler lock itself");
        if !s.pinnable.get() {
            return None;
        }
        s.pins_live.set(s.pins_live.get() + 1);
        s.pins_taken.set(s.pins_taken.get() + 1);
        Some(Pin(s.clone()))
    }
    fn copy(&mut self, address: u64, out: &mut [u8]) -> bool {
        let s = &self.0;
        assert!(!s.held.get(), "copy_from_user under the scheduler lock");
        assert_eq!(s.pins_live.get(), 0, "copy with the address-space pin held");
        let Some(start) = address.checked_sub(IN) else { return false };
        let memory = s.memory.borrow();
        let Some(src) = memory.get(start as usize..).and_then(|m| m.get(..out.len())) else { return false };
        out.copy_from_slice(src);
        true
    }
    fn leaf(&self, _pin: &Pin, page: u64) -> Option<Leaf> {
        // Binding 3: a scheduler guard (G1 or G2), not G1 only.
        assert!(self.0.held.get(), "page walk outside the scheduler lock");
        self.0.walks.set(self.0.walks.get() + 1);
        self.0.space.borrow().iter().find(|(base, _)| *base == page).map(|(_, leaf)| *leaf)
    }
    fn install_tls(guard: &mut Held, base: u64) -> bool {
        let s = &guard.state;
        assert!(s.held.get(), "FS base installed outside G1");
        let tid = s.identity.get().expect("caller").tid;
        s.kthreads.borrow_mut()[tid as usize].fs_base = base;
        true
    }
    fn cpu_policy(guard: &mut Held, _who: Caller) -> Option<GroupCpuPolicy> {
        assert!(guard.state.held.get(), "CPU policy read outside G1");
        guard.state.policy.get()
    }
    fn exit(&mut self, code: i64) -> ! {
        panic!("the tests here use `run` for an exit ({code})")
    }
    fn take_retired_stack(guard: &mut Held, pid: u16, slot_tid: u16) -> TakeRetired {
        let s = &guard.state;
        assert!(s.held.get(), "retired stack taken outside G1");
        assert_eq!(pid, MAIN.pid);
        s.takes.set(s.takes.get() + 1);
        let mut records = s.records.borrow_mut();
        match records[index(slot_tid)] {
            None => TakeRetired::Empty,
            Some(r) if r.state == StackSlotState::Live => TakeRetired::LiveInvariant,
            Some(r) => {
                records[index(slot_tid)] = None;
                TakeRetired::Record(r)
            }
        }
    }
    fn put_retired_stack(guard: &mut Held, pid: u16, slot_tid: u16, record: ThreadStackRecord, fresh: bool) -> bool {
        let s = &guard.state;
        assert!(s.held.get(), "retired stack handed back outside G2");
        assert_eq!(pid, MAIN.pid);
        assert_ne!(record.state, StackSlotState::Live);
        assert_eq!(record.slot_tid, slot_tid);
        assert!(record.owner_tid == 0 || record.owner_tid == NOT_REUSABLE);
        let mut records = s.records.borrow_mut();
        assert!(records[index(slot_tid)].is_none(), "two records for one slot (I4)");
        // `put_retired_stack_locked`: only a fresh run is charged.
        if fresh {
            let retained: u64 = records.iter().flatten()
                .filter(|r| r.state != StackSlotState::Live)
                .map(|r| r.run_pages)
                .sum();
            if retained + record.run_pages > RETAINED_STACK_FRAMES_MAX {
                s.quota_refusals.set(s.quota_refusals.get() + 1);
                return false;
            }
        }
        s.puts.set(s.puts.get() + 1);
        records[index(slot_tid)] = Some(record);
        true
    }
    fn alloc_stack_frames(&mut self, pages: u64) -> Option<u64> {
        let s = &self.0;
        s.phase15();
        if s.oom.get() {
            return None;
        }
        s.allocs.set(s.allocs.get() + 1);
        let base = 0x1000_0000 + s.next_run.get() * 0x100_0000;
        s.next_run.set(s.next_run.get() + 1);
        let mut frames = s.frames.borrow_mut();
        for i in 0..1 + pages {
            assert!(frames.insert(base + i * PAGE_SIZE));
        }
        Some(base)
    }
    fn zero_stack_frames(&mut self, run_base: u64, pages: u64) {
        let s = &self.0;
        s.phase15();
        s.zeroes.set(s.zeroes.get() + 1);
        {
            let frames = s.frames.borrow();
            assert!((1..=pages).all(|i| frames.contains(&(run_base + i * PAGE_SIZE))), "zeroing frames the stack does not hold");
        }
        s.apply_gap();
    }
    fn map_stack_pages(&mut self, _pin: &Pin, slot_tid: u16, run_base: u64, pages: u64) -> Result<(), u64> {
        let s = &self.0;
        s.phase15();
        let refuse = s.map_refuse.take();
        let count = refuse.unwrap_or(pages);
        let (lo, _) = usable_range(slot_tid, pages);
        let mut mapped = s.mapped.borrow_mut();
        for i in 0..count {
            assert!(mapped.insert(lo + i * PAGE_SIZE, run_base + (1 + i) * PAGE_SIZE).is_none(), "map over a mapped page");
        }
        s.maps.set(s.maps.get() + count);
        match refuse {
            Some(k) => Err(k),
            None => Ok(()),
        }
    }
    fn unmap_and_free_stack(&mut self, _pin: &Pin, pid: u16, slot_tid: u16, run_base: u64, pages: u64,
                            mapped: u64) -> Option<ThreadStackRecord> {
        let s = &self.0;
        s.phase15();
        assert_eq!(pid, MAIN.pid);
        if s.unmap_stuck.take() {
            // D6: no page came off; the whole run stays, marked not reusable.
            assert_eq!(mapped, pages, "the stuck case here maps every page");
            return Some(ThreadStackRecord {
                state: StackSlotState::RetiredMapped,
                owner_tid: NOT_REUSABLE,
                slot_tid,
                stack_pages: pages,
                run_base,
                run_pages: 1 + pages,
            });
        }
        s.unmap(slot_tid, pages, mapped);
        if mapped > 0 {
            s.shootdowns.set(s.shootdowns.get() + 1);
        }
        s.free(run_base, 1 + pages);
        None
    }
    fn reclaim_retired_stack(&mut self, _pin: &Pin, pid: u16, record: ThreadStackRecord)
        -> Result<(), ThreadStackRecord> {
        let s = &self.0;
        s.phase15();
        assert_eq!(pid, MAIN.pid);
        if s.reclaim_refuse.take() {
            // Branch B refused (a shootdown that did not complete): the
            // record comes back unchanged.
            return Err(record);
        }
        s.reclaims.set(s.reclaims.get() + 1);
        reclaim(s, record);
        Ok(())
    }
    fn release_orphan_stack(&mut self, pin: Option<&Pin>, pid: u16, record: ThreadStackRecord) -> bool {
        // After G2, the pin held: the refused hand-back is reclaimed.
        let s = &self.0;
        s.phase15();
        assert!(pin.is_some());
        assert_eq!(pid, MAIN.pid);
        s.orphans.set(s.orphans.get() + 1);
        reclaim(s, record);
        true
    }
    fn g2_prepare_spawn(guard: &mut Held, who: Caller, start: Start, control_ok: bool) -> Option<(u16, u32, u32)> {
        let s = &guard.state;
        assert!(s.held.get(), "G2 checks outside the scheduler lock");
        assert_eq!(who, MAIN);
        s.g2_checks.borrow_mut().push(control_ok);
        if !control_ok || !s.running.get() {
            return None;
        }
        initial_thread_frame(start.entry, start.sp, start.arg)?;
        // The live process policy, as it is now (not the group's).
        let live = s.policy.get()?;
        let mask = live.affinity & !live.rt_isolated & live.limit_mask & start.ordinary_mask;
        if mask == 0 {
            return None;
        }
        if s.f5_collide.get() {
            // An invariant: a kernel thread that is already bound.
            return Some((MAIN.tid, MAIN.tid_generation, mask));
        }
        if s.slots_full.get() {
            return None;
        }
        let threads = s.kthreads.borrow();
        let tid = (1..KTHREADS).find(|&t| !threads[t].present && threads[t].generation != u32::MAX)?;
        Some((tid as u16, threads[tid].generation + 1, mask))
    }
    fn spawn_child(guard: &mut Held, pid: u16, tid: u16, record: ThreadStackRecord, start: Start, mask: u32) -> bool {
        let s = &guard.state;
        assert!(s.held.get(), "child made runnable outside G2");
        assert_eq!(pid, MAIN.pid);
        if s.spawn_fail.take() {
            s.stack_invariants.set(s.stack_invariants.get() + 1);
            return false;
        }
        let mut threads = s.kthreads.borrow_mut();
        // `alloc_tid` claims the first free slot: the one G2 found.
        let first_free = (1..KTHREADS).find(|&t| !threads[t].present && threads[t].generation != u32::MAX);
        assert_eq!(first_free, Some(tid as usize));
        let t = &mut threads[tid as usize];
        t.present = true;
        t.generation += 1;
        t.pid = pid;
        t.runnable = true;
        t.fs_base = start.tls;
        t.affinity = mask;
        t.first = initial_thread_frame(start.entry, start.sp, start.arg);
        t.stash = None;
        let mut records = s.records.borrow_mut();
        assert!(records[index(record.slot_tid)].is_none(), "the slot's record is the spawn's");
        records[index(record.slot_tid)] = Some(ThreadStackRecord { state: StackSlotState::Live, owner_tid: tid, ..record });
        s.live_threads.set(s.live_threads.get() + 1);
        s.runq.borrow_mut().push(tid);
        true
    }
    fn write_control_record(guard: &mut Held, phys: u64, state: u32, code: i64, words: Option<(u64, u64)>) {
        let s = &guard.state;
        assert!(s.held.get(), "control record written outside a guard");
        s.control_writes.set(s.control_writes.get() + 1);
        let mut control = s.control.borrow_mut();
        let old = control.get(&phys).copied().unwrap_or((u32::MAX, 0, 0, 0));
        let (tid, top) = words.unwrap_or((old.2, old.3));
        control.insert(phys, (state, code, tid, top));
    }
    fn wake_control_key(&mut self, phys: u64) {
        let s = &self.0;
        assert!(!s.held.get(), "wake_key under the scheduler lock");
        assert_eq!(s.pins_live.get(), 0, "wake with the pin held");
        s.wakes.borrow_mut().push(phys);
    }
    fn leave_thread(&mut self, code: i64) -> ! {
        panic!("the tests here use `run` for a thread exit ({code})")
    }
    fn invariant_bind_failed(guard: &mut Held, pid: u16) {
        assert!(guard.state.held.get(), "bind invariant counted outside G2");
        assert_eq!(pid, MAIN.pid);
        guard.state.bind_invariants.set(guard.state.bind_invariants.get() + 1);
    }
    fn stash_thread_exit(guard: &mut Held, tid: u16, op: Option<Op>, id: Id) {
        let s = &guard.state;
        assert!(s.held.get(), "thread exit stashed outside G1");
        s.stashes.set(s.stashes.get() + 1);
        s.kthreads.borrow_mut()[tid as usize].stash = Some((op, id));
    }
}

/// What the reclaim of a retired record does (the spawn's Branch B and the
/// reap alike here): a mapped or live record is unmapped and shot down, then
/// its run is freed; a pending one is shot down and freed.
fn reclaim(s: &State, r: ThreadStackRecord) {
    match r.state {
        StackSlotState::RetiredMapped | StackSlotState::Live => {
            s.unmap(r.slot_tid, r.stack_pages, r.stack_pages);
            s.shootdowns.set(s.shootdowns.get() + 1);
            s.free(r.run_base, r.run_pages);
        }
        StackSlotState::RetiredUnmappedPendingFlush => {
            s.shootdowns.set(s.shootdowns.get() + 1);
            s.free(r.run_base, r.run_pages);
        }
    }
}

fn leaf(frame: u64, writable: bool, executable: bool) -> Leaf {
    Leaf { frame, user: true, writable, executable }
}

/// The process policy of every model: parent CPUs 0-3, CPU 2 isolated for
/// RT, budget mask 0-2: a child runs on CPUs 0 and 1 (mask 3).
fn policy() -> Option<GroupCpuPolicy> {
    group_cpu_policy(15, 4, 15, Some(7), 0)
}

fn model() -> Model {
    let s = State::default();
    s.pinnable.set(true);
    s.running.set(true);
    s.identity.set(Some(MAIN));
    s.policy.set(policy());
    *s.memory.borrow_mut() = vec![0xd3u8; 8192];
    *s.space.borrow_mut() = vec![
        (TEXT, leaf(TEXT + PHYS_OFFSET, false, true)),
        (CONTROL, leaf(CONTROL + PHYS_OFFSET, true, false)),
        (TLS, leaf(TLS + PHYS_OFFSET, true, false)),
        (IN, leaf(IN + PHYS_OFFSET, false, false)),
        (IN + 4096, leaf(IN + 4096 + PHYS_OFFSET, false, false)),
    ];
    *s.table.borrow_mut() = Some(Box::new(Table::new()));
    let mut threads = vec![KThread::default(); KTHREADS];
    threads[MAIN.tid as usize] = KThread {
        present: true,
        generation: MAIN.tid_generation,
        pid: MAIN.pid,
        runnable: true,
        ..KThread::default()
    };
    *s.kthreads.borrow_mut() = threads;
    s.live_threads.set(1);
    Model(Rc::new(s))
}

fn frame(call: Call) -> SyscallFrame {
    let [rdi, rsi, rdx, r10, r8] = call.args;
    SyscallFrame { rax: call.number, rcx: TEXT, r11: 0x202,
        rdi, rsi, rdx, r10, r8, r9: 0, rbx: 13, rbp: 14, r12: 15, r13: 16, r14: 17, r15: 18 }
}

fn joinable(bytes: u64, control: u64) -> Packet {
    Packet::new(TEXT + 7, ARG, bytes, 0, control, TLS + 128)
}

fn detached(bytes: u64) -> Packet {
    Packet::new(TEXT + 7, ARG, bytes, 1, 0, TLS + 128)
}

/// The physical control word a joinable spawn with `control` pins.
fn phys(control: u64) -> u64 {
    control + PHYS_OFFSET
}

/// One spawn by MAIN through the real glue.
fn spawn(m: &mut Model, p: &Packet) -> Done {
    m.0.identity.set(Some(MAIN));
    m.0.memory.borrow_mut()[..56].copy_from_slice(p.bytes());
    run(m, &frame(p.at(IN)))
}

/// The same through `call`: the value the caller sees in rax.
fn spawn_value(m: &mut Model, p: &Packet) -> u64 {
    m.0.identity.set(Some(MAIN));
    m.0.memory.borrow_mut()[..56].copy_from_slice(p.bytes());
    call(m, &frame(p.at(IN)))
}

/// A joinable spawn call with its descriptor at `ptr`.
fn spawn_at(ptr: u64) -> Call {
    joinable(SMALL, CONTROL).at(ptr)
}

/// One call by `who` through the real glue; MAIN is the caller again after.
fn call_as(m: &mut Model, who: Caller, c: Call) -> Done {
    m.0.identity.set(Some(who));
    let done = run(m, &frame(c));
    m.0.identity.set(Some(MAIN));
    done
}

/// The child thread the last successful spawn made.
fn child(m: &Model, tid: u16) -> Caller {
    let t = m.0.kthreads.borrow()[tid as usize];
    assert!(t.present);
    Caller { pid: MAIN.pid, pid_generation: MAIN.pid_generation, tid, tid_generation: t.generation }
}

/// The spawn succeeded: the child's id.
fn returned(done: Done) -> u64 {
    match done {
        Done::Return(id) => id,
        other => panic!("spawn refused: {other:?}"),
    }
}

/// `who` exits through the real glue. On `ThreadExit` the model does what
/// `leave_thread` -> `exit_thread_current` does: the thread is counted out
/// and leaves the run queue (its slot stays until `finish`).
fn exit_as(m: &mut Model, who: Caller, code: i64) -> Done {
    let done = call_as(m, who, sdk::exit(code));
    if done == Done::ThreadExit(code) {
        let s = &m.0;
        s.kthreads.borrow_mut()[who.tid as usize].runnable = false;
        s.runq.borrow_mut().retain(|&t| t != who.tid);
        s.live_threads.set(s.live_threads.get() - 1);
    }
    done
}

/// What `finish_thread` does once an exited thread is off its CPU: the
/// stashed member goes back to the group (`finish_exited_member_locked`),
/// the thread's live stack record becomes `RetiredMapped` with no owner,
/// and a spawned thread's slot is cleared (its generation stays).
fn finish(m: &Model, who: Caller) -> bool {
    let s = &m.0;
    assert!(!s.held.get());
    let stash = s.kthreads.borrow_mut()[who.tid as usize].stash.take();
    let released = match stash {
        Some((op, id)) => s.table.borrow_mut().as_mut().unwrap().finish_exited_member(who.pid, op, id),
        None => true,
    };
    for r in s.records.borrow_mut().iter_mut().flatten() {
        if r.state == StackSlotState::Live && r.owner_tid == who.tid {
            r.state = StackSlotState::RetiredMapped;
            r.owner_tid = 0;
        }
    }
    if who.tid != MAIN.tid {
        let mut threads = s.kthreads.borrow_mut();
        let t = &mut threads[who.tid as usize];
        t.present = false;
        t.runnable = false;
        t.fs_base = 0;
    }
    released
}

/// I1, I2, I4, I5 after a call. Returns the frames the process holds.
fn check(m: &Model) -> u64 {
    let s = &m.0;
    assert!(!s.held.get(), "a guard is still held (I5)");
    assert_eq!(s.pins_live.get(), 0, "a pin is still live (I5)");
    let records = s.records.borrow();
    let threads = s.kthreads.borrow();
    let mut held = BTreeSet::new();
    let mut mapped = BTreeMap::new();
    for (i, r) in records.iter().enumerate() {
        let Some(r) = r else { continue };
        assert_eq!(index(r.slot_tid), i, "record at the wrong index");
        match r.state {
            StackSlotState::Live => assert!(threads[r.owner_tid as usize].present, "a live record owned by a present thread (I4)"),
            StackSlotState::RetiredMapped => assert!(r.owner_tid == 0 || r.owner_tid == NOT_REUSABLE),
            StackSlotState::RetiredUnmappedPendingFlush => assert_eq!(r.owner_tid, 0),
        }
        for f in 0..r.run_pages {
            assert!(held.insert(r.run_base + f * PAGE_SIZE), "a frame held twice (I4)");
        }
        if r.state != StackSlotState::RetiredUnmappedPendingFlush {
            assert_eq!(r.run_pages, 1 + r.stack_pages);
            let (lo, _) = usable_range(r.slot_tid, r.stack_pages);
            for p in 0..r.stack_pages {
                mapped.insert(lo + p * PAGE_SIZE, r.run_base + (1 + p) * PAGE_SIZE);
            }
        }
    }
    assert_eq!(*s.frames.borrow(), held, "frames out == frames held by records (I1)");
    assert_eq!(*s.mapped.borrow(), mapped, "mapped pages == pages of mapped or live records (I2)");
    held.len() as u64
}

/// The reap: every record is reclaimed. Returns the frames still out and
/// the pages still mapped (both 0).
fn reap(m: &Model) -> (u64, u64) {
    let s = &m.0;
    let records: Vec<ThreadStackRecord> = s.records.borrow_mut().iter_mut().filter_map(Option::take).collect();
    for r in records {
        reclaim(s, r);
    }
    assert_eq!(check(m), 0);
    (s.frames.borrow().len() as u64, s.mapped.borrow().len() as u64)
}

/// The record at `slot_tid`.
fn record(m: &Model, slot_tid: u16) -> Option<ThreadStackRecord> {
    m.0.records.borrow()[index(slot_tid)]
}

/// (allocs, zeroes, maps, unmaps, shootdowns, frees).
fn touched(m: &Model) -> (u32, u32, u64, u64, u32, u32) {
    let s = &m.0;
    (s.allocs.get(), s.zeroes.get(), s.maps.get(), s.unmaps.get(), s.shootdowns.get(), s.frees.get())
}

/// (occupied slots, sealed) of MAIN's group.
fn group_state(m: &Model) -> (usize, bool) {
    let table = m.0.table.borrow();
    let g = table.as_ref().unwrap().group(MAIN.pid, MAIN.pid_generation).expect("group");
    (g.occupied(), g.sealed())
}

/// The group member `who` is bound to.
fn member(m: &Model, who: Caller) -> Result<Id, Fault> {
    m.0.table.borrow().as_ref().unwrap().caller(who)
}

/// The runnable children, in queue order.
fn runq(m: &Model) -> Vec<u16> {
    m.0.runq.borrow().clone()
}

// ---- Tests ------------------------------------------------------------------

/// [REAL glue / MODEL hooks -> GUARD: test_e5b_live_spawn_exit_hooks_exact_body_guard]
/// A spawn allocates, zeroes and maps outside every guard, walks the control
/// word again and checks the process in G2, commits `Mapped`, binds the
/// child, writes its control record `RUNNING` (id, stack top) and makes it
/// runnable: a fresh kernel thread slot and generation, the spawn's TLS as
/// its FS base, CPUs from the live policy, the `InitialFrame` ABI (rip =
/// entry, rsp = slot top, rdi = argument), counted live and queued. Three
/// guards, no third G2.
#[test]
fn test_e5b_spawn_allocates_outside_locks_commits_mapped_and_enqueues() {
    let mut m = model();
    let id = returned(spawn(&mut m, &joinable(SMALL, CONTROL)));
    assert_ne!(id, u64::MAX);
    assert_eq!(m.0.locks.get(), 3, "G0, G1, G2");
    assert_eq!(touched(&m), (1, 1, 2, 0, 0, 0));
    assert_eq!(*m.0.g2_checks.borrow(), vec![true], "the control word walked again in G2");
    let a = child(&m, 1);
    assert_eq!(a.tid_generation, 1, "a fresh slot, generation + 1");
    let t = m.0.kthreads.borrow()[1];
    assert!(t.runnable && t.pid == MAIN.pid);
    assert_eq!(t.fs_base, TLS + 128);
    assert_eq!(t.affinity, 3);
    let first = t.first.expect("first frame");
    assert_eq!((first.rip, first.user_rsp, first.rdi, first.rax), (TEXT + 7, slot_top(2), ARG, 0));
    let live = record(&m, 2).expect("live record");
    assert_eq!((live.state, live.owner_tid, live.stack_pages, live.run_pages), (StackSlotState::Live, 1, 2, 3));
    assert_eq!(m.0.control.borrow().get(&phys(CONTROL)), Some(&(CONTROL_STATE_RUNNING, 0, id, slot_top(2))));
    assert_eq!(member(&m, a).map(Id::raw), Ok(id));
    assert_eq!(runq(&m), vec![1]);
    assert_eq!(m.0.live_threads.get(), 2);
    assert_eq!(group_state(&m), (2, false));
    assert_eq!(check(&m), 3);
    // The child names itself.
    assert_eq!(call_as(&mut m, a, sdk::current()), Done::Return(id));
    // A second child through `call`: rax is its id.
    let id2 = spawn_value(&mut m, &joinable(LARGE, CONTROL2));
    assert!(id2 != u64::MAX && id2 != id);
    let b = child(&m, 2);
    assert_eq!(b.tid_generation, 1);
    assert_eq!(record(&m, 3).map(|r| (r.state, r.owner_tid, r.stack_pages)), Some((StackSlotState::Live, 2, 16)));
    assert_eq!(m.0.control.borrow().get(&phys(CONTROL2)), Some(&(CONTROL_STATE_RUNNING, 0, id2, slot_top(3))));
    assert_eq!(touched(&m), (2, 2, 18, 0, 0, 0));
    assert_eq!(runq(&m), vec![1, 2]);
    let live_threads = m.0.live_threads.get();
    assert_eq!(live_threads, 3);
    assert_eq!(check(&m), 20);
    let control_running = m.0.control_writes.get();
    assert_eq!(control_running, 2);
    // Both exit and finish; the reap leaves nothing.
    assert_eq!(exit_as(&mut m, a, 11), Done::ThreadExit(11));
    assert_eq!(exit_as(&mut m, b, 12), Done::ThreadExit(12));
    assert!(finish(&m, a) && finish(&m, b));
    assert_eq!(group_state(&m), (1, false));
    assert_eq!(m.0.live_threads.get(), 1);
    let (frames_out, maps_out) = reap(&m);
    assert_eq!((frames_out, maps_out), (0, 0));
    println!("STAGEE5B_SPAWN spawns=2 locks=3 child_tids=1,2 generation=1 mask=3 tls=1 frame_abi=1 runq=2 live_threads={live_threads} control_running={control_running} frames_out={frames_out}");
}

/// [REAL glue / MODEL hooks -> GUARD: test_e5b_live_spawn_exit_hooks_exact_body_guard]
/// F3, all four triggers, each on a fresh stack and then on the same stack
/// reused (Branch A): no free thread slot, the live policy leaving no CPU,
/// the process no longer running, the control page mapping another frame.
/// Each commits `NoFrame` (Exhausted) and hands the stack back as
/// `RetiredMapped` in the same G2: no shootdown of it, no third guard, no
/// thread claimed, no control record written. Then a spawn reuses the last
/// record for a real child.
#[test]
fn test_e5b_f3_all_four_triggers_and_retired_reuse_accounting() {
    let mut m = model();
    let narrowed = group_cpu_policy(15, 4, 15, Some(8), 0);
    assert!(narrowed.is_some(), "a policy that still exists, with no CPU in common with the group");
    let triggers = [(Gap::SlotsFull, 2u64), (Gap::PolicyNarrowed(narrowed), 3), (Gap::NotRunning, 4), (Gap::ControlMoved, 5)];
    let (mut f3, mut fresh, mut reused) = (0, 0, 0);
    for (gap, pages) in triggers {
        let mut first = None;
        for round in 0..2 {
            m.0.gap.set(Some(gap));
            assert_eq!(spawn(&mut m, &joinable(pages * PAGE_SIZE, CONTROL)), Done::Refused(Fault::Exhausted), "{gap:?} {round}");
            f3 += 1;
            let back = record(&m, 2).expect("handed back");
            assert_eq!((back.state, back.owner_tid, back.stack_pages), (StackSlotState::RetiredMapped, 0, pages));
            match first {
                None => {
                    first = Some(back);
                    fresh += 1;
                }
                Some(r) => {
                    assert_eq!(back, r, "the same stack, reused and back once");
                    reused += 1;
                }
            }
            assert_eq!(group_state(&m), (1, false), "the reservation rolled back");
            assert_eq!(check(&m), 1 + pages);
            // Undo the gap's change.
            m.0.slots_full.set(false);
            m.0.policy.set(policy());
            m.0.running.set(true);
            for (base, leaf) in m.0.space.borrow_mut().iter_mut() {
                if *base == CONTROL {
                    leaf.frame = CONTROL + PHYS_OFFSET;
                }
            }
        }
    }
    assert_eq!((f3, fresh, reused), (8, 4, 4));
    // Four fresh stacks; each after the first reclaims the last (Branch B).
    let shootdowns = m.0.shootdowns.get();
    assert_eq!(touched(&m), (4, 8, 14, 9, 3, 3));
    assert_eq!(m.0.locks.get(), 24, "three guards a spawn, no G3");
    assert_eq!(*m.0.g2_checks.borrow(), vec![true, true, true, true, true, true, false, false]);
    assert_eq!((m.0.control_writes.get(), m.0.live_threads.get(), runq(&m).len()), (0, 1, 0));
    assert!(m.0.kthreads.borrow().iter().enumerate().all(|(i, t)| t.present == (i == MAIN.tid as usize)));
    // The record handed back last is reused by a child.
    let last = record(&m, 2).unwrap();
    let id = returned(spawn(&mut m, &joinable(5 * PAGE_SIZE, CONTROL)));
    let live = record(&m, 2).unwrap();
    assert_eq!((live.state, live.run_base, live.owner_tid), (StackSlotState::Live, last.run_base, 1));
    assert_eq!(touched(&m), (4, 9, 14, 9, 3, 3));
    let a = child(&m, 1);
    assert_eq!(member(&m, a).map(Id::raw), Ok(id));
    assert_eq!(exit_as(&mut m, a, 0), Done::ThreadExit(0));
    assert!(finish(&m, a));
    let (frames_out, _) = reap(&m);
    println!("STAGEE5B_F3 f3={f3} slots_full=2 mask_empty=2 not_running=2 control_moved=2 fresh={fresh} reused={reused} handed_back={f3} shootdowns={shootdowns} g3=0 reuse_spawn=1 frames_out={frames_out}");
}

/// [REAL glue / MODEL hooks -> GUARD: test_e5b_live_spawn_exit_hooks_exact_body_guard]
/// F4: the group is sealed in the gap (the process is being killed) while
/// G2 still finds the process runnable. The commit is refused (Stale), the
/// stack goes back to the process as `RetiredMapped` in the same G2, fresh
/// or reused, and the reap reclaims it after the group is released.
#[test]
fn test_e5b_f4_parent_killed_or_sealed_in_gap_fresh_and_reused() {
    let (mut f4, mut released) = (0, 0);
    for reuse in [false, true] {
        let mut m = model();
        if reuse {
            // A retired stack of the same size first (F3, not running).
            m.0.gap.set(Some(Gap::NotRunning));
            assert_eq!(spawn(&mut m, &joinable(SMALL, CONTROL)), Done::Refused(Fault::Exhausted));
            m.0.running.set(true);
        }
        let before = record(&m, 2);
        m.0.gap.set(Some(Gap::GroupKilled));
        assert_eq!(spawn(&mut m, &joinable(SMALL, CONTROL)), Done::Refused(Fault::Stale));
        f4 += 1;
        let back = record(&m, 2).expect("handed back");
        assert_eq!((back.state, back.owner_tid, back.stack_pages), (StackSlotState::RetiredMapped, 0, 2));
        if let Some(r) = before {
            assert_eq!(back, r, "reused, back unchanged");
        }
        assert_eq!(touched(&m), (1, 1 + reuse as u32, 2, 0, 0, 0));
        assert_eq!(group_state(&m), (0, true), "sealed, the reservation gone");
        assert_eq!((m.0.control_writes.get(), m.0.bind_invariants.get(), runq(&m).len()), (0, 0, 0));
        assert_eq!(*m.0.g2_checks.borrow().last().unwrap(), true, "G2 found the process able");
        assert_eq!(check(&m), 3);
        assert!(m.0.table.borrow_mut().as_mut().unwrap().release(MAIN.pid, MAIN.pid_generation));
        released += 1;
        assert_eq!(reap(&m), (0, 0));
    }
    assert_eq!((f4, released), (2, 2));
    println!("STAGEE5B_F4 f4={f4} fresh=1 reused=1 fault=stale handed_back={f4} released={released} g3=0 frames_out=0");
}

/// [REAL glue / MODEL hooks -> GUARD: test_e5b_live_spawn_exit_hooks_exact_body_guard]
/// F5 (defensive): the committed child cannot be bound (its kernel thread
/// is already bound: an injected invariant). The invariant is counted, the
/// child leaves the group through `exit(id, 0)` + `ack_published(id)`
/// without sealing it (binding 1: a detached child's `Gone` from the
/// acknowledgement is expected), the stack goes back, and the spawn is
/// refused Invalid. The same when `spawn_child` itself refuses.
#[test]
fn test_e5b_f5_defensive_bind_failure_rolls_back_without_sealing() {
    let mut m = model();
    let mut handed_back = 0;
    for p in [joinable(SMALL, CONTROL), detached(SMALL)] {
        m.0.f5_collide.set(true);
        assert_eq!(spawn(&mut m, &p), Done::Refused(Fault::Invalid));
        m.0.f5_collide.set(false);
        assert_eq!(record(&m, 2).map(|r| (r.state, r.owner_tid)), Some((StackSlotState::RetiredMapped, 0)));
        handed_back += 1;
        assert_eq!(group_state(&m), (1, false), "the child left, the parent stays live and unsealed");
        assert_eq!(check(&m), 3);
    }
    let bind_invariants = m.0.bind_invariants.get();
    assert_eq!(bind_invariants, 2);
    // The child was made, then refused by `spawn_child`.
    m.0.spawn_fail.set(true);
    assert_eq!(spawn(&mut m, &joinable(SMALL, CONTROL)), Done::Refused(Fault::Invalid));
    handed_back += 1;
    let stack_invariants = m.0.stack_invariants.get();
    assert_eq!(stack_invariants, 1);
    let (occupied, sealed) = group_state(&m);
    assert_eq!((occupied, sealed), (1, false));
    assert_eq!(record(&m, 2).map(|r| r.state), Some(StackSlotState::RetiredMapped));
    assert_eq!(touched(&m), (1, 3, 2, 0, 0, 0), "one stack, reused, never freed or shot down");
    assert_eq!((m.0.control_writes.get(), runq(&m).len(), m.0.live_threads.get()), (0, 0, 1));
    assert!(m.0.kthreads.borrow().iter().enumerate().all(|(i, t)| t.present == (i == MAIN.tid as usize)));
    // The slot and the control word are free again: a real spawn works.
    let id = returned(spawn(&mut m, &joinable(SMALL, CONTROL)));
    let a = child(&m, 1);
    assert_eq!(member(&m, a).map(Id::raw), Ok(id));
    assert_eq!(exit_as(&mut m, a, 0), Done::ThreadExit(0));
    assert!(finish(&m, a));
    let (frames_out, _) = reap(&m);
    assert_eq!((handed_back, frames_out), (3, 0));
    println!("STAGEE5B_F5 joinable=1 detached=1 spawn_fail=1 fault=invalid bind_invariants={bind_invariants} stack_invariants={stack_invariants} sealed={} occupied={occupied} handed_back={handed_back} frames_out={frames_out}",
             sealed as u8);
}

/// [REAL glue / MODEL hooks -> GUARD: test_e5b_live_spawn_exit_hooks_exact_body_guard]
/// The child runs as a member of the parent's process: it names itself,
/// sets its own TLS (its FS base, not the parent's), and exits without
/// ending the process: the parent stays live, the group unsealed, and the
/// parent spawns again.
#[test]
fn test_e5b_child_self_set_tls_and_thread_exit_without_killing_parent() {
    let mut m = model();
    let id = returned(spawn(&mut m, &joinable(SMALL, CONTROL)));
    let a = child(&m, 1);
    assert_eq!(call_as(&mut m, a, sdk::current()), Done::Return(id));
    assert_eq!(call_as(&mut m, a, sdk::set_tls(TLS + 256)), Done::Return(0));
    let child_fs_base = m.0.kthreads.borrow()[1].fs_base;
    let parent_fs_base = m.0.kthreads.borrow()[MAIN.tid as usize].fs_base;
    assert_eq!((child_fs_base, parent_fs_base), (TLS + 256, 0));
    assert_eq!(exit_as(&mut m, a, 3), Done::ThreadExit(3));
    assert_eq!(group_state(&m), (2, false), "the exited child keeps its slot until finished");
    let owner = returned(call_as(&mut m, MAIN, sdk::current()));
    assert_ne!(owner, id);
    assert_eq!(m.0.live_threads.get(), 1);
    assert!(finish(&m, a));
    assert_eq!(group_state(&m), (1, false));
    let id2 = returned(spawn(&mut m, &joinable(SMALL, CONTROL)));
    assert_ne!(id2, id);
    let b = child(&m, 1);
    assert_eq!(b.tid_generation, 2);
    assert_eq!(exit_as(&mut m, b, 0), Done::ThreadExit(0));
    assert!(finish(&m, b));
    assert_eq!(reap(&m), (0, 0));
    println!("STAGEE5B_CHILD self=1 set_tls=1 child_fs_base=1 parent_fs_base={parent_fs_base} thread_exit=1 parent_live=1 sealed=0 respawn=1");
}

/// [REAL glue / MODEL hooks -> GUARD: test_e5b_live_spawn_exit_hooks_exact_body_guard]
/// A joinable child's exit, after `trap` accepted it: under G1 its
/// operation and member go to its kernel thread and its control record
/// becomes `EXITED` with the code (the words from the spawn kept); the
/// joiners are woken with no guard and no pin. Binding 2: when the pin
/// fails (the process is being reaped) the thread still exits; only the
/// control write and the wake are skipped.
#[test]
fn test_e5b_joinable_exit_publishes_after_trap_and_wakes_outside_sched() {
    let mut m = model();
    let id = returned(spawn(&mut m, &joinable(SMALL, CONTROL)));
    let a = child(&m, 1);
    assert_eq!(exit_as(&mut m, a, 42), Done::ThreadExit(42));
    assert_eq!(m.0.control.borrow().get(&phys(CONTROL)), Some(&(CONTROL_STATE_EXITED, 42, id, slot_top(2))));
    let wakes = m.0.wakes.borrow().clone();
    assert_eq!(wakes, vec![phys(CONTROL)]);
    let stash = m.0.kthreads.borrow()[1].stash.expect("stashed");
    assert!(stash.0.is_some(), "the exit operation is retained");
    assert_eq!(stash.1.raw(), id);
    let published = {
        let table = m.0.table.borrow();
        table.as_ref().unwrap().group(MAIN.pid, MAIN.pid_generation).unwrap().counts().publications
    };
    assert_eq!(published, 1);
    assert!(finish(&m, a));
    assert_eq!(member(&m, a), Err(Fault::Stale), "unbound");
    // Binding 2: no pin.
    let id2 = returned(spawn(&mut m, &joinable(SMALL, CONTROL)));
    let b = child(&m, 1);
    let (walks, pins) = (m.0.walks.get(), m.0.pins_taken.get());
    m.0.pinnable.set(false);
    assert_eq!(exit_as(&mut m, b, 43), Done::ThreadExit(43));
    m.0.pinnable.set(true);
    let pin_fail_walks = m.0.walks.get() - walks;
    let pin_fail_wakes = m.0.wakes.borrow().len() - 1;
    assert_eq!((pin_fail_walks, pin_fail_wakes, m.0.pins_taken.get() - pins), (0, 0, 0));
    assert_eq!(m.0.control.borrow().get(&phys(CONTROL)), Some(&(CONTROL_STATE_RUNNING, 0, id2, slot_top(2))), "not written");
    assert!(m.0.kthreads.borrow()[1].stash.is_some(), "still stashed");
    let control_writes = m.0.control_writes.get();
    assert_eq!(control_writes, 3, "RUNNING, EXITED, RUNNING");
    assert!(finish(&m, b));
    assert_eq!(reap(&m), (0, 0));
    println!("STAGEE5B_JOIN_EXIT control_writes={control_writes} exited=1 code=42 wakes={} wake_no_guard=1 retained=1 published={published} pin_fail_exit=1 pin_fail_walks={pin_fail_walks} pin_fail_wakes={pin_fail_wakes}",
             wakes.len());
}

/// [REAL glue / MODEL hooks -> GUARD: test_e5b_live_spawn_exit_hooks_exact_body_guard]
/// 16 joinable cycles on one control word (a second spawn on it while the
/// child lives is Busy, touching nothing), then 16 detached cycles: every
/// child takes kernel slot 1 with the next generation and stack slot 2,
/// has its own id, retains its exit operation, and reuses the one stack
/// (Branch A). Nothing leaks.
#[test]
fn test_e5b_joinable_churn_16_cycles_and_detached_churn_16_cycles() {
    let mut m = model();
    let mut ids = BTreeSet::new();
    let (mut slot_reused, mut retained, mut early_reuse_busy) = (0, 0, 0);
    for round in 0..32u32 {
        let p = if round < 16 { joinable(SMALL, CONTROL) } else { detached(SMALL) };
        let id = returned(spawn(&mut m, &p));
        assert!(ids.insert(id), "a new id every cycle");
        let a = child(&m, 1);
        assert_eq!(a.tid_generation, round + 1);
        assert_eq!(record(&m, 2).map(|r| (r.state, r.owner_tid)), Some((StackSlotState::Live, 1)));
        slot_reused += 1;
        if round == 0 {
            let before = (touched(&m), m.0.takes.get());
            assert_eq!(spawn(&mut m, &joinable(SMALL, CONTROL)), Done::Refused(Fault::Unavailable));
            assert_eq!((touched(&m), m.0.takes.get()), before);
            early_reuse_busy += 1;
        }
        assert_eq!(exit_as(&mut m, a, round as i64), Done::ThreadExit(round as i64));
        if m.0.kthreads.borrow()[1].stash.is_some_and(|(op, _)| op.is_some()) {
            retained += 1;
        }
        assert!(finish(&m, a));
        assert_eq!(group_state(&m), (1, false));
        assert_eq!(check(&m), 3);
    }
    let self_ids = ids.len();
    assert_eq!((slot_reused, self_ids, retained, early_reuse_busy), (32, 32, 32, 1));
    let generation = m.0.kthreads.borrow()[1].generation;
    assert_eq!(generation, 32);
    let allocs = m.0.allocs.get();
    assert_eq!(allocs, 1, "one stack for every cycle");
    let control_writes = m.0.control_writes.get();
    let wakes = m.0.wakes.borrow().len();
    assert_eq!((control_writes, wakes), (32, 16), "joinable only");
    let (frames_out, _) = reap(&m);
    println!("STAGEE5B_CHURN joinable_cycles=16 detached_cycles=16 early_reuse_busy={early_reuse_busy} slot_reused={slot_reused} self_ids={self_ids} retained={retained} generation={generation} allocs={allocs} control_writes={control_writes} wakes={wakes} frames_out={frames_out}");
}

/// [REAL glue / MODEL hooks -> GUARD: test_e5b_live_spawn_exit_hooks_exact_body_guard]
/// A-MUST-3: the parent's thread exit while a child lives is a thread exit;
/// the child's exit, the last live member, seals the group and leaves the
/// process (`Done::Exit`, no stash, no control write). The group drains and
/// its table slot is released; the reap reclaims the child's stack.
#[test]
fn test_e5b_last_thread_exit_seals_drains_and_exits_process() {
    let mut m = model();
    returned(spawn(&mut m, &joinable(SMALL, CONTROL)));
    let a = child(&m, 1);
    assert_eq!(exit_as(&mut m, MAIN, 7), Done::ThreadExit(7));
    assert!(finish(&m, MAIN));
    let (stashes, writes) = (m.0.stashes.get(), m.0.control_writes.get());
    assert_eq!((stashes, writes), (1, 1));
    assert_eq!(call_as(&mut m, a, sdk::exit(9)), Done::Exit(9));
    assert_eq!((m.0.stashes.get(), m.0.control_writes.get(), m.0.wakes.borrow().len()), (1, 1, 0));
    let drained = {
        let table = m.0.table.borrow();
        let g = table.as_ref().unwrap().group(MAIN.pid, MAIN.pid_generation).unwrap();
        assert!(g.sealed());
        g.drained()
    };
    assert!(drained);
    let released = m.0.table.borrow_mut().as_mut().unwrap().release(MAIN.pid, MAIN.pid_generation);
    assert!(released);
    assert!(m.0.table.borrow().as_ref().unwrap().group(MAIN.pid, MAIN.pid_generation).is_none());
    let (frames_out, _) = reap(&m);
    println!("STAGEE5B_LAST main_thread_exit=1 last_exit=process sealed=1 drained={} released={} frames_out={frames_out}",
             drained as u8, released as u8);
}

/// [REAL glue / MODEL hooks -> GUARD: test_e5b_live_spawn_exit_hooks_exact_body_guard]
/// Every refusal before Phase 1.5 touches no frame, mapping, record,
/// thread or control word: the 14 Stage E5a cases, and a thread exit with
/// any reserved register set (rsi, rdx, r10, r8), which is neither pinned
/// nor walked.
#[test]
fn test_e5b_pre_phase15_refusals_and_invalid_regs_touch_zero_memory() {
    let (mut refusals, mut zero_touch) = (0, 0);
    let mut cases: Vec<(&str, Box<dyn Fn(&Model) -> Call>, Done)> = Vec::new();
    for len in [0u64, 48, 57] {
        cases.push(("length", Box::new(move |_: &Model| { let mut c = spawn_at(IN); c.args[1] = len; c }), Done::Refused(Fault::Invalid)));
    }
    for k in 2..5usize {
        cases.push(("register", Box::new(move |_: &Model| { let mut c = spawn_at(IN); c.args[k] = 1; c }), Done::Refused(Fault::Invalid)));
    }
    for ptr in [0u64, IN + 4] {
        cases.push(("pointer", Box::new(move |_: &Model| spawn_at(ptr)), Done::Refused(Fault::Invalid)));
    }
    for page in [TEXT, IN] {
        cases.push(("walk", Box::new(move |m: &Model| { m.0.space.borrow_mut().retain(|(b, _)| *b != page); spawn_at(IN) }),
                    Done::Refused(Fault::Denied)));
    }
    cases.push(("pin", Box::new(|m: &Model| { m.0.pinnable.set(false); spawn_at(IN) }), Done::Refused(Fault::Denied)));
    cases.push(("copy", Box::new(|m: &Model| { m.0.memory.borrow_mut().clear(); spawn_at(IN) }), Done::Refused(Fault::Denied)));
    cases.push(("caller", Box::new(|m: &Model| { m.0.identity.set(None); spawn_at(IN) }), Done::Refused(Fault::Stale)));
    cases.push(("policy", Box::new(|m: &Model| { m.0.policy.set(None); spawn_at(IN) }), Done::Refused(Fault::Unavailable)));
    for k in 1..5usize {
        cases.push(("exit register", Box::new(move |_: &Model| { let mut c = sdk::exit(1); c.args[k] = 1; c }), Done::Refused(Fault::Invalid)));
    }
    for (name, make, want) in &cases {
        let mut m = model();
        let c = make(&m);
        if !m.0.memory.borrow().is_empty() {
            m.0.memory.borrow_mut()[..56].copy_from_slice(joinable(SMALL, CONTROL).bytes());
        }
        let exit_call = c.number == sdk::EXIT;
        assert_eq!(run(&mut m, &frame(c)), *want, "{name}");
        refusals += 1;
        assert_eq!(touched(&m), (0, 0, 0, 0, 0, 0), "{name}");
        assert_eq!((m.0.takes.get(), m.0.puts.get(), m.0.reclaims.get()), (0, 0, 0), "{name}");
        assert_eq!((m.0.control_writes.get(), m.0.stashes.get(), m.0.wakes.borrow().len()), (0, 0, 0), "{name}");
        assert!(m.0.g2_checks.borrow().is_empty() && runq(&m).is_empty(), "{name}");
        if exit_call {
            assert_eq!((m.0.pins_taken.get(), m.0.walks.get()), (0, 0), "{name}: no pin for invalid exit registers");
        }
        assert_eq!(check(&m), 0);
        zero_touch += 1;
    }
    assert_eq!((refusals, zero_touch), (18, 18));
    println!("STAGEE5B_PRE15 pre15_refusals={refusals} zero_touch={zero_touch} exit_register_cases=4");
}

/// [REAL glue / MODEL hooks -> GUARD: test_e5b_live_spawn_exit_hooks_exact_body_guard]
/// B-S4, through `call` (the value `dispatch_syscall` returns for 43; the
/// extracted dispatch arm is not linked in this suite): a spawn now returns
/// the child's id, never `u64::MAX`; a refused one still returns
/// `u64::MAX`.
#[test]
fn test_e5b_call_real_spawn_returns_child_id_not_u64_max() {
    let mut m = model();
    let mut ids = Vec::new();
    for control in [CONTROL, CONTROL2] {
        let rax = spawn_value(&mut m, &joinable(SMALL, control));
        assert_ne!(rax, u64::MAX);
        ids.push(rax);
    }
    let dispatch_ok = ids.len();
    assert_eq!(dispatch_ok, 2);
    let a = child(&m, 1);
    let b = child(&m, 2);
    assert_eq!((member(&m, a).map(Id::raw), member(&m, b).map(Id::raw)), (Ok(ids[0]), Ok(ids[1])));
    m.0.oom.set(true);
    assert_eq!(spawn_value(&mut m, &detached(SMALL)), u64::MAX);
    m.0.oom.set(false);
    for (who, code) in [(a, 1), (b, 2)] {
        assert_eq!(exit_as(&mut m, who, code), Done::ThreadExit(code));
        assert!(finish(&m, who));
    }
    assert_eq!(reap(&m), (0, 0));
    println!("STAGEE5B_CALL dispatch_ok={dispatch_ok} refused_max=1 distinct=1");
}

/// [GUARD] r2 B-MUST-3 + r3 B-MUST-1 + A-SHOULD-1: the seven Stage E5b `Live`
/// hooks, exactly; both control re-walks go through `Kernel::leaf` (`walk`
/// under G1 for the exit, `k.leaf` under G2 before the commit); a thread
/// exit with valid registers is pinned; F5's `exit` + `ack_published` with
/// `Gone`/`Invalid` accepted; the `leaf` doc names G1 or G2 (binding 3).
#[test]
fn test_e5b_live_spawn_exit_hooks_exact_body_guard() {
    let glue = code_only(GLUE);
    let live = between(&glue, "#[cfg(target_os = \"uefi\")]\npub(crate) mod live {", "\n}\n");
    let hooks = [
        "        fn g2_prepare_spawn(guard: &mut SchedGuard, who: Caller, start: Start, control_ok: bool)\n            -> Option<(u16, u32, u32)> {\n            proc::g2_process_ready_locked(guard, who.pid, who.pid_generation, who.tid, start, control_ok)\n        }\n",
        "        fn spawn_child(guard: &mut SchedGuard, pid: u16, tid: u16, record: ThreadStackRecord, start: Start, mask: u32)\n            -> bool {\n            proc::spawn_user_thread_locked(guard, pid, tid, record, start, mask)\n        }\n",
        "                (*at(CONTROL_OFF_CODE).cast::<AtomicU64>()).store(code as u64, Ordering::Relaxed);\n                (*at(CONTROL_OFF_STATE).cast::<AtomicU32>()).store(state, Ordering::Release);\n",
        "        fn wake_control_key(&mut self, phys: u64) {\n            crate::waitq::wake_key(crate::waitq_model::WaitKey::new(phys), u64::MAX);\n        }\n",
        "        fn leave_thread(&mut self, code: i64) -> ! {\n            crate::arch::leave_syscall_window();\n            proc::exit_thread_current(code)\n        }\n",
        "        fn invariant_bind_failed(_: &mut SchedGuard, pid: u16) {\n            proc::note_thread_bind_invariant(pid)\n        }\n",
        "        fn stash_thread_exit(guard: &mut SchedGuard, tid: u16, op: Option<Op>, id: Id) {\n            proc::stash_thread_exit_locked(guard, tid, op, id)\n        }\n",
    ];
    for hook in hooks {
        once(live, hook);
    }
    let write = between(live, "        fn write_control_record(", "\n        }\n");
    in_order(write, &["if let Some((tid, stack_top)) = words {", "(*at(CONTROL_OFF_TID)", "(*at(CONTROL_OFF_STACK_TOP)",
                      "(*at(CONTROL_OFF_CODE)", "(*at(CONTROL_OFF_STATE)"]);
    assert_eq!(write.matches("Ordering::Release").count(), 1);
    // Both re-walks through `Kernel::leaf`, no walk of the glue's own.
    let run = between(&glue, "pub fn run<K: Kernel>", "\npub fn call<");
    let g1_walk = once(run, "if control_maps(walk.leaf(va & !(PAGE_BYTES as u64 - 1)), va, phys) {");
    let g2_walk = once(run, "(Some((va, phys)), Some(p)) => control_maps(k.leaf(p, va & !(PAGE_BYTES as u64 - 1)), va, phys),");
    let leaf_sites = 2;
    assert!(once(run, "drop(g1);") > g1_walk && once(run, "let mut g2 = k.lock();") < g2_walk);
    assert!(g2_walk < once(run, "K::g2_prepare_spawn(&mut g2, who, plan.start, control_ok)"));
    let maps = between(&glue, "fn control_maps(", "\n}\n");
    once(maps, "found.is_some_and(|l| l.user && l.writable && !l.executable\n        && l.frame.checked_add(va & (PAGE_BYTES as u64 - 1)) == Some(phys))");
    assert_eq!(GLUE.matches("walk_user_page(").count(), 2);
    assert_eq!(GLUE.matches("vmm::read_entry").count(), 1);
    assert!(!GLUE.contains("vmm::walk("));
    assert_eq!(glue.matches("fn leaf(").count(), 3);
    // A valid thread exit pins.
    let exit_pins = run.matches("let walks = gate(frame).is_some() || frame.rax == SET_TLS || exit_registers(frame);").count();
    assert_eq!(exit_pins, 1);
    // F5.
    let adapter = code_only(ADAPTER);
    let abandon = between(&adapter, "    pub fn abandon(&mut self, pid: u16, id: Id) -> bool {", "\n    }\n");
    in_order(abandon, &["let _ = e.group.exit(id, 0);", "matches!(e.group.ack_published(id), Ok(()) | Err(Error::Gone | Error::Invalid))",
                        "if m.is_some_and(|bound| bound.id == id) {\n                *m = None;"]);
    assert!(!abandon.contains("kill"), "F5 never seals");
    let f5_exit_ack = 1;
    in_order(run, &["let ok = K::threads(&mut g2).bind_control(child, start.id, plan.control).is_ok();",
                    "K::invariant_bind_failed(&mut g2, who.pid);", "if K::spawn_child(&mut g2, who.pid, tid, record, start, mask) {"]);
    assert_eq!(run.matches("K::threads(&mut g2).abandon(who.pid, start.id);").count(), 2, "F5 and a refused spawn_child");
    once(run, "(None, None, None, Some(_), _) => Done::Refused(Fault::Invalid),");
    // Binding 3.
    let leaf_doc_g1_only = GLUE.matches("Called only under G1").count();
    assert_eq!(leaf_doc_g1_only, 0);
    once(GLUE, "    /// Read-only walk of the pinned tables, under a scheduler guard: G1\n");
    println!("STAGEE5B_LIVE_HOOKS live_hooks={} leaf_sites={leaf_sites} exit_pins={exit_pins} f5_exit_ack={f5_exit_ack} leaf_doc_g1_only={leaf_doc_g1_only}",
             hooks.len());
}

/// [GUARD] `proc::spawn_user_thread_locked` builds the child from
/// `rules::initial_thread_frame`, `init_thread_slot_locked`, the saved
/// first frame entered through `resume_user` (`has_ctx = true`, never
/// `has_ctx = false` or `jump_user`), `t.fs_base = start.tls`, the mask,
/// `Runnable`; installs the `Live` record owned by the claimed slot, counts
/// the child live and queues it with `place_and_notify`. On an invariant it
/// releases the claimed slot and installs nothing. `g2_process_ready_locked`
/// checks the control word, the frame, the process state and generation,
/// the address space and the live CPU policy, and finds (does not claim)
/// the slot.
#[test]
fn test_e5b_spawn_user_thread_uses_resume_user_and_initial_frame_guard() {
    let code = code_only(PROC);
    let spawn = between(&code, "pub(crate) fn spawn_user_thread_locked(", "\n}\n");
    let steps = [
        "let first = rules::initial_thread_frame(start.entry, start.sp, start.arg);",
        "let index = stack_index(record.slot_tid).filter(|&i| table(sg)[pid as usize].thread_stacks[i].is_none());",
        "let cr3 = pml4_of(pid);",
        "let claimed = alloc_tid(sg);",
        "release_tid(sg, claimed);\n        }\n        return false;",
        "if claimed != tid {",
        "release_tid(sg, claimed);\n        return false;",
        "init_thread_slot_locked(t, claimed, pid, \"\", cr3, start.entry);",
        "t.name = name;",
        "t.frame = ThreadFrame::from_initial(first);",
        "t.has_ctx = true;",
        "t.fs_base = start.tls;",
        "t.affinity = mask;",
        "t.state = ThreadState::Runnable;",
        "p.thread_stacks[i] = Some(rules::ThreadStackRecord {\n        state: rules::StackSlotState::Live,\n        owner_tid: claimed,\n        ..record\n    });",
        "p.live_threads = p.live_threads.saturating_add(1);",
        "place_and_notify(sg, claimed);\n    true",
    ];
    in_order(spawn, &steps);
    let has_ctx_true = spawn.matches("has_ctx = true").count();
    let jump_user = spawn.matches("jump_user").count() + spawn.matches("has_ctx = false").count();
    assert_eq!((has_ctx_true, jump_user), (1, 0));
    assert!(!spawn.contains("lock_sched") && !spawn.contains("wake_key"));
    let ready = between(&code, "pub(crate) fn g2_process_ready_locked(", "\n}\n");
    let ready_steps = [
        "if !control_ok || pid == 0 || pid as usize >= MAX_PROCS {",
        "rules::initial_thread_frame(start.entry, start.sp, start.arg)?;",
        "if !p.present || p.reaping || p.aspace_sealed || p.state != S_RUNNING || p.generation != pid_generation {",
        "if pml4_of(pid).is_none() {",
        "let live = group_cpu_policy_locked(sg, pid, caller_tid)?;",
        "let mask = live.affinity & !live.rt_isolated & live.limit_mask & start.ordinary_mask;",
        "if mask == 0 {\n        return None;",
        "find(|(_, t)| !t.present && t.generation != u32::MAX)?;",
        "Some((tid as u16, slot.generation + 1, mask))",
    ];
    in_order(ready, &ready_steps);
    assert!(!ready.contains("alloc_tid") && !ready.contains("lock_sched"), "found, not claimed; under G2");
    let rules_alias = code.matches("thread_proc::").count();
    assert_eq!(rules_alias, 2);
    // The bodies are never inlined into the glue's frame.
    once(&code, "#[inline(never)]\npub(crate) fn spawn_user_thread_locked(");
    once(&code, "#[inline(never)]\npub(crate) fn g2_process_ready_locked(");
    println!("STAGEE5B_SPAWN_GUARD steps={} ready_steps={} has_ctx_true={has_ctx_true} jump_user={jump_user} rules_alias={rules_alias}",
             steps.len(), ready_steps.len());
}

/// [GUARD] The joiners are woken only after G1 and the pin are gone and
/// before the thread leaves; `wake_key` has one caller (`Live`), none in
/// `proc.rs`; `call` leaves through `leave_thread`, distinct from `exit`.
#[test]
fn test_e5b_thread_exit_live_wake_outside_sched_guard() {
    let glue = code_only(GLUE);
    let run = between(&glue, "pub fn run<K: Kernel>", "\npub fn call<");
    let g1_end = once(run, "drop(g1);");
    let arm = once(run, "Route::ThreadExit(code) => {");
    assert!(g1_end < arm);
    let body = between(run, "Route::ThreadExit(code) => {", "Route::Refuse => {");
    in_order(body, &["drop(pin);", "if let Some(phys) = wake {\n                k.wake_control_key(phys);\n            }", "Done::ThreadExit(code)"]);
    assert!(!body.contains("k.lock()") && !body.contains("K::"), "no guard in the arm");
    assert_eq!(run.matches("wake = Some(phys);").count(), 1);
    assert_eq!(glue.matches("k.wake_control_key(").count(), 1);
    once(&glue, "Done::ThreadExit(code) => k.leave_thread(code),");
    let wake_key_callers = glue.matches("crate::waitq::wake_key(").count();
    let proc_wake_key = code_only(PROC).matches("wake_key(").count();
    assert_eq!((wake_key_callers, proc_wake_key), (1, 0));
    assert_eq!(code_only(WAITQ).matches("wake_key(").count(), 1, "the definition");
    println!("STAGEE5B_WAKE_GUARD after_g1=1 after_pin=1 before_leave=1 wake_key_callers={wake_key_callers} proc_wake_key={proc_wake_key}");
}

/// [MODEL -> GUARD: test_e5b_spawn_user_thread_uses_resume_user_and_initial_frame_guard & test_e4c2_terminate_kill_join_reap_multi_thread_guard]
/// B-MUST-3, end to end: a child is spawned; a second spawn is refused in
/// G2 (F3) and its stack handed back; the first child exits and is
/// finished; a new child reuses the first stack; a spawn refused at commit
/// (F4, the group killed) hands its stack back; the last child exits; the
/// group is released and the reap reclaims every frame and mapping, with
/// no pin or guard left.
#[test]
fn test_e5b_model_full_spawn_run_exit_reap_lifecycle() {
    let mut m = model();
    let mut spawned = 0;
    returned(spawn(&mut m, &joinable(SMALL, CONTROL)));
    spawned += 1;
    let a = child(&m, 1);
    m.0.gap.set(Some(Gap::NotRunning));
    assert_eq!(spawn(&mut m, &detached(LARGE)), Done::Refused(Fault::Exhausted));
    m.0.running.set(true);
    assert_eq!(record(&m, 3).map(|r| r.state), Some(StackSlotState::RetiredMapped));
    assert_eq!(check(&m), 3 + 17);
    assert_eq!(exit_as(&mut m, a, 1), Done::ThreadExit(1));
    assert!(finish(&m, a));
    let reused_base = record(&m, 2).unwrap().run_base;
    returned(spawn(&mut m, &detached(SMALL)));
    spawned += 1;
    let b = child(&m, 1);
    assert_eq!(record(&m, 2).map(|r| (r.state, r.run_base)), Some((StackSlotState::Live, reused_base)));
    m.0.gap.set(Some(Gap::GroupKilled));
    assert_eq!(spawn(&mut m, &detached(LARGE)), Done::Refused(Fault::Stale));
    assert_eq!(record(&m, 3).map(|r| r.state), Some(StackSlotState::RetiredMapped));
    // A call from a child of the sealed group is refused: the kill, not the
    // thread, ends it.
    assert_eq!(call_as(&mut m, b, sdk::exit(2)), Done::Refused(Fault::Stale));
    assert!(m.0.table.borrow_mut().as_mut().unwrap().release(MAIN.pid, MAIN.pid_generation));
    assert_eq!(touched(&m), (2, 4, 18, 0, 0, 0));
    let (frames_out, maps_out) = reap(&m);
    let pins_out = m.0.pins_live.get();
    assert_eq!((spawned, frames_out, maps_out, pins_out), (2, 0, 0, 0));
    println!("STAGEE5B_LIFECYCLE spawned={spawned} f3=1 f4=1 exits=1 finished=1 released=1 frames_out={frames_out} maps_out={maps_out} pins_out={pins_out}");
}

/// [REAL glue / MODEL hooks -> GUARD: test_e5b_spawn_user_thread_uses_resume_user_and_initial_frame_guard]
/// E4a review check 3: a process that opened its group with no CPU policy
/// (thread-self: `NO_BUDGET_GROUP`, every CPU) and gets a policy later
/// spawns a child on the CPUs of the live policy (never every CPU, never
/// the isolated RT CPU); a policy changed between G1 and G2 is the one the
/// child gets; a policy gone by G2 refuses the spawn (F3).
#[test]
fn test_e5b_no_budget_group_then_policy_set_spawns_with_live_mask() {
    let mut m = model();
    m.0.policy.set(None);
    let owner = returned(call_as(&mut m, MAIN, sdk::current()));
    assert_eq!(group_state(&m), (1, false));
    assert_eq!(spawn(&mut m, &joinable(SMALL, CONTROL)), Done::Refused(Fault::Unavailable), "no policy, no spawn");
    assert_eq!(touched(&m), (0, 0, 0, 0, 0, 0));
    m.0.policy.set(policy());
    returned(spawn(&mut m, &joinable(SMALL, CONTROL)));
    let child_mask = m.0.kthreads.borrow()[1].affinity;
    assert_eq!(child_mask, 3);
    assert!(child_mask != u32::MAX && child_mask & 4 == 0, "not every CPU, not the isolated one");
    let a = child(&m, 1);
    assert_eq!(exit_as(&mut m, a, 0), Done::ThreadExit(0));
    assert!(finish(&m, a));
    // Changed in the gap: the child gets the live mask.
    m.0.gap.set(Some(Gap::PolicyNarrowed(group_cpu_policy(15, 4, 15, Some(8), 0))));
    returned(spawn(&mut m, &joinable(SMALL, CONTROL)));
    let narrowed_mask = m.0.kthreads.borrow()[1].affinity;
    assert_eq!(narrowed_mask, 8);
    let b = child(&m, 1);
    assert_eq!(exit_as(&mut m, b, 0), Done::ThreadExit(0));
    assert!(finish(&m, b));
    // Gone in the gap: F3.
    m.0.policy.set(policy());
    let gone = group_cpu_policy(15, 12, 15, Some(12), 0);
    assert!(gone.is_none(), "no ordinary CPU left");
    m.0.gap.set(Some(Gap::PolicyNarrowed(gone)));
    assert_eq!(spawn(&mut m, &joinable(SMALL, CONTROL)), Done::Refused(Fault::Exhausted));
    let zero_refused = 1;
    assert_eq!(record(&m, 2).map(|r| r.state), Some(StackSlotState::RetiredMapped));
    assert_eq!(member(&m, MAIN).map(Id::raw), Ok(owner));
    let (frames_out, _) = reap(&m);
    println!("STAGEE5B_POLICY_LATER no_budget_group=1 spawn_refused_without_policy=1 child_mask={child_mask} rt_excluded=1 narrowed_mask={narrowed_mask} zero_refused={zero_refused} frames_out={frames_out}");
}

/// [REAL glue / MODEL hooks -> GUARD: this test's source half]
/// E4c2 review S1: a kernel thread slot reused by a new child has the next
/// generation, and the old (slot, generation) names nothing: its calls are
/// Stale and touch the new child. In `proc.rs` the three waits take the
/// slot and the generation, and a thread is gone when its slot is empty,
/// of another generation, or dead.
#[test]
fn test_e5b_slot_reuse_generation_guard() {
    let mut m = model();
    returned(spawn(&mut m, &joinable(SMALL, CONTROL)));
    let old = child(&m, 1);
    assert_eq!(exit_as(&mut m, old, 0), Done::ThreadExit(0));
    assert!(finish(&m, old));
    let id = returned(spawn(&mut m, &joinable(SMALL, CONTROL)));
    let new = child(&m, 1);
    assert_eq!((old.tid, old.tid_generation, new.tid, new.tid_generation), (1, 1, 1, 2));
    assert_eq!(call_as(&mut m, old, sdk::current()), Done::Refused(Fault::Stale));
    assert_eq!(call_as(&mut m, old, sdk::exit(5)), Done::Refused(Fault::Stale));
    assert!(m.0.kthreads.borrow()[1].stash.is_none() && m.0.kthreads.borrow()[1].runnable, "the new child untouched");
    assert_eq!(call_as(&mut m, new, sdk::current()), Done::Return(id));
    assert_eq!(exit_as(&mut m, new, 0), Done::ThreadExit(0));
    assert!(finish(&m, new));
    assert_eq!(reap(&m), (0, 0));
    // proc.rs (S1).
    let code = code_only(PROC);
    let gone = between(&code, "fn thread_gone_locked(sg: &mut SchedGuard, tid: u16, generation: u32) -> bool {", "\n}\n");
    // Stage E6a: the decision is the pure `thread_gone_decision`.
    once(gone, "rules::thread_gone_decision(t.present, t.generation, generation, t.state.is_dead())");
    let waits = ["fn wait_kill_finalized(tid: u16, generation: u32) -> bool {", "fn wait_not_resident(tid: u16, generation: u32) -> bool {",
                 "fn drive_until_dead(tid: u16, generation: u32) -> bool {"];
    for head in waits {
        once(&code, head);
    }
    once(&code, "if wait_kill_finalized(s, g) {");
    once(&code, "if !wait_not_resident(s, g) {");
    once(&code, "if !drive_until_dead(s, generation) {");
    println!("STAGEE5B_GENERATION reused_tid=1 generations=1,2 stale_self=stale stale_exit=stale live_untouched=1 s1_waits={}", waits.len());
}

/// [REAL glue / MODEL hooks -> GUARD: this test's source half]
/// E5a decision 1 (D6): a stack whose unmap failed comes back marked not
/// reusable; the next spawn of the same size does not reuse it for the
/// child: it is reclaimed (unmapped, shot down, freed) and a fresh stack is
/// mapped. In the sources: `NOT_REUSABLE` on every such record, and Branch
/// A only for an unowned record.
#[test]
fn test_e5b_d6_unmap_stuck_record_never_reused_for_a_live_child() {
    let mut m = model();
    m.0.unmap_stuck.set(true);
    m.0.map_refuse.set(Some(16));
    assert_eq!(spawn(&mut m, &joinable(LARGE, CONTROL)), Done::Refused(Fault::Exhausted));
    let stuck = record(&m, 2).expect("kept");
    let tainted_owner = stuck.owner_tid;
    assert_eq!((stuck.state, tainted_owner, stuck.run_pages), (StackSlotState::RetiredMapped, NOT_REUSABLE, 17));
    assert_eq!(check(&m), 17);
    returned(spawn(&mut m, &joinable(LARGE, CONTROL)));
    let live = record(&m, 2).unwrap();
    assert_eq!((live.state, live.owner_tid), (StackSlotState::Live, 1));
    let reused = (live.run_base == stuck.run_base) as u8;
    assert_eq!(reused, 0);
    assert_eq!(touched(&m), (2, 2, 32, 16, 1, 1), "the stuck run reclaimed before a fresh one");
    let reclaimed = m.0.reclaims.get();
    assert_eq!(reclaimed, 1);
    let a = child(&m, 1);
    assert_eq!(exit_as(&mut m, a, 0), Done::ThreadExit(0));
    assert!(finish(&m, a));
    let (frames_out, _) = reap(&m);
    // Sources.
    let stack = code_only(STACK);
    once(&stack, "pub const NOT_REUSABLE: u16 = u16::MAX;");
    assert_eq!(stack.matches("not_reusable(record)").count(), 2, "walk mismatch and stuck in reclaim_retired");
    once(&stack, "owner_tid: NOT_REUSABLE,\n                ..record(crate::thread_proc::StackSlotState::RetiredMapped, USER_GUARD_PAGES + pages)");
    // Stage E6a: Branch A's test is `reusable`, shared with the G1 eviction.
    once(GLUE, "TakeRetired::Record(record) if reusable(record, pages) => {");
    once(GLUE, "    record.state == StackSlotState::RetiredMapped && record.owner_tid == 0 && record.stack_pages == pages\n");
    println!("STAGEE5B_D6 stuck=1 tainted_owner={tainted_owner} reused={reused} reclaimed={reclaimed} child_fresh=1 frames_out={frames_out}");
}

/// [REAL glue / MODEL hooks -> GUARD: this test's source half]
/// E4c2 review N1: the process is killed with two live children (one
/// joinable, one detached). The group is sealed, each killed thread's
/// member is released the way `release_killed_member_locked` does (resolve
/// it from the kernel thread, then `finish_exited_member`), the group
/// drains, its table slot is released, and the reap reclaims both live
/// stacks. In `proc.rs` both direct-kill paths release the member.
#[test]
fn test_e5b_parent_killed_with_live_children_drains_group() {
    let mut m = model();
    returned(spawn(&mut m, &joinable(SMALL, CONTROL)));
    returned(spawn(&mut m, &detached(LARGE)));
    let kids = [child(&m, 1), child(&m, 2)];
    assert_eq!(group_state(&m), (3, false));
    let mut members_released = 0;
    {
        let mut table = m.0.table.borrow_mut();
        let t = table.as_mut().unwrap();
        assert!(t.kill_process(MAIN.pid, MAIN.pid_generation));
        for who in [MAIN, kids[0], kids[1]] {
            let id = t.caller(who).expect("bound");
            assert!(t.finish_exited_member(who.pid, None, id));
            assert_eq!(t.caller(who), Err(Fault::Stale));
            members_released += 1;
        }
    }
    let (_, sealed) = group_state(&m);
    let drained = m.0.table.borrow().as_ref().unwrap().group(MAIN.pid, MAIN.pid_generation).unwrap().drained();
    let released = m.0.table.borrow_mut().as_mut().unwrap().release(MAIN.pid, MAIN.pid_generation);
    assert!(sealed && drained && released);
    assert_eq!(members_released, 3);
    assert_eq!(record(&m, 3).map(|r| r.state), Some(StackSlotState::Live));
    let (frames_out, _) = reap(&m);
    // Sources.
    let code = code_only(PROC);
    let ends = between(&code, "fn end_siblings_locked(sg: &mut SchedGuard, pid: u16, tid: u16, code: i64) -> SiblingEnd {", "\n}\n");
    in_order(ends, &["runq_take(sg, s);", "release_killed_member_locked(sg, pid, s);"]);
    let term = between(&code, "fn terminate_checked(pid: u16, code: i64, owner: Option<u64>, local_budget: bool) -> bool {", "\n}\n");
    in_order(term, &["runq_take(&mut sg, s);", "release_killed_member_locked(&mut sg, pid, s);",
                     "match rules::finish_kill_decision(true, p.live_threads, p.state, code) {"]);
    let glue = code_only(GLUE);
    let hook = between(&glue, "    pub(crate) fn release_killed_member_locked(", "\n    }\n");
    in_order(hook, &["match table.caller(Caller { pid, pid_generation, tid, tid_generation }) {",
                     "Ok(id) => table.finish_exited_member(pid, op, id),",
                     "Err(_) => op.is_none_or(|op| table.release_exit_op(pid, op)),"]);
    // E5b-r2 (review 1 NOTE-1): a stash left on a killed sibling goes back with it.
    let release = between(&code, "fn release_killed_member_locked(sg: &mut SchedGuard, pid: u16, tid: u16) {", "\n}\n");
    in_order(release, &["let (tid_generation, op) = (t.generation, t.exit_group_op.take());", "t.exit_group_id = None;",
                        "release_killed_member_locked(sg, pid, pid_generation, tid, tid_generation, op);"]);
    println!("STAGEE5B_KILL_TREE children=2 sealed={} members_released={members_released} drained={} released={} frames_out={frames_out}",
             sealed as u8, drained as u8, released as u8);
}

/// [GUARD] E5a decisions 2, 3 and 5: the retired stacks a process keeps are
/// charged to a quota at hand-back (over it the hand-back is refused,
/// counted, and the run reclaimed after G2); the invariant, bind, quota and
/// orphan counters are readable together and shown by `ps` once one moved.
#[test]
fn test_e5b_retained_quota_and_counters_readable_guard() {
    let code = code_only(PROC);
    once(&code, "const RETAINED_STACK_FRAMES_MAX: u64 = 1024;");
    let put = between(&code, "pub(crate) fn put_retired_stack_locked(", "\n}\n");
    in_order(put, &[
        "fresh: bool) -> bool {",
        "if fresh {",
        ".filter(|r| r.state != rules::StackSlotState::Live)",
        "if retained.saturating_add(record.run_pages) > RETAINED_STACK_FRAMES_MAX {",
        "RETAINED_STACK_REFUSALS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);\n            return false;",
        "p.thread_stacks[i] = Some(record);",
    ]);
    // E5b-r2 (review 1 SHOULD-1): the glue charges only a fresh run.
    let glue = code_only(GLUE);
    once(&glue, "if K::put_retired_stack(&mut g2, who.pid, plan.slot_tid, record, stack.fresh()) { None } else { Some(record) }");
    once(&glue, "    fn fresh(self) -> bool {\n        matches!(self, Stack::FreshMapped(_))\n    }\n");
    once(&glue, "            proc::put_retired_stack_locked(guard, pid, slot_tid, record, fresh)\n");
    let counts = between(&code, "pub fn thread_stack_counts() -> (u64, u64, u64, u64) {", "\n}\n");
    let readable = ["THREAD_STACK_INVARIANTS.load(Relaxed)", "THREAD_BIND_INVARIANTS.load(Relaxed)",
                    "RETAINED_STACK_REFUSALS.load(Relaxed)", "mm::stack::orphaned_stack_frames()"];
    in_order(counts, &readable);
    let ps = between(&code, "pub fn ps(", "\n}\n");
    in_order(ps, &["drop(sg);", "let (invariants, bind, quota, orphaned) = thread_stack_counts();",
                   "if invariants | bind | quota | orphaned != 0 {",
                   "\"thread stacks: invariants={invariants} bind_invariants={bind} quota_refused={quota} orphaned_frames={orphaned}\""]);
    once(&code_only(STACK), "pub fn orphaned_stack_frames() -> u64 {");
    println!("STAGEE5B_QUOTA max_frames=1024 refusal_counted=1 counters_readable={} ps_prints=1", readable.len());
}

/// [REAL glue / MODEL hooks -> GUARD: test_e5b_retained_quota_and_counters_readable_guard]
/// E5b review 1 SHOULD-1. Seven children with 255-page stacks exit, so the
/// process holds 1792 retired frames, over the 1024-frame quota. A run the
/// process already held still goes back: a Branch B reclaim that is refused
/// (`ReclaimFailed`) and a reused stack refused in G2 (F3) are handed back
/// with no quota check, so no held run becomes an orphan. Only a fresh run
/// over the quota is refused; it is reclaimed after G2, and nothing leaks.
#[test]
fn test_e5b_quota_charges_only_fresh_runs_and_never_orphans_a_held_stack() {
    let mut m = model();
    let big = 255 * PAGE_SIZE;
    let mut kids = Vec::new();
    for tid in 1..8u16 {
        returned(spawn(&mut m, &detached(big)));
        kids.push(child(&m, tid));
    }
    let children = kids.len();
    for who in kids {
        assert_eq!(exit_as(&mut m, who, 0), Done::ThreadExit(0));
        assert!(finish(&m, who));
    }
    let retained = check(&m);
    assert_eq!((children, retained), (7, 1792));
    let first = record(&m, 2).expect("retired");
    // A refused Branch B reclaim: the record goes back, uncharged.
    m.0.reclaim_refuse.set(true);
    assert_eq!(spawn(&mut m, &detached(SMALL)), Done::Refused(Fault::Unavailable));
    assert_eq!(record(&m, 2), Some(first), "back unchanged");
    let reclaim_failed_back = 1;
    // A reused stack refused in G2 (F3): back, uncharged.
    m.0.gap.set(Some(Gap::NotRunning));
    assert_eq!(spawn(&mut m, &detached(big)), Done::Refused(Fault::Exhausted));
    m.0.running.set(true);
    assert_eq!(record(&m, 2), Some(first), "the same run, back");
    let reused_back = 1;
    let held_orphans = m.0.orphans.get();
    assert_eq!((held_orphans, m.0.quota_refusals.get(), check(&m)), (0, 0, 1792));
    assert_eq!(touched(&m), (7, 8, 7 * 255, 0, 0, 0), "no reclaim, no free: every held run kept");
    // A fresh run over the quota: refused, then reclaimed after G2.
    m.0.gap.set(Some(Gap::NotRunning));
    assert_eq!(spawn(&mut m, &detached(SMALL)), Done::Refused(Fault::Stale));
    m.0.running.set(true);
    let (fresh_refused, fresh_reclaimed) = (m.0.quota_refusals.get(), m.0.orphans.get());
    assert_eq!((fresh_refused, fresh_reclaimed), (1, 1));
    assert_eq!(record(&m, 2), None);
    assert_eq!(check(&m), 1536, "the slot's old run and the fresh run are both freed");
    assert_eq!(touched(&m), (8, 9, 7 * 255 + 2, 255 + 2, 2, 2));
    let (frames_out, maps_out) = reap(&m);
    let leaked = frames_out + maps_out;
    assert_eq!(leaked, 0);
    println!("STAGEE5B_R2_QUOTA children={children} retained={retained} reclaim_failed_back={reclaim_failed_back} reused_back={reused_back} held_orphans={held_orphans} fresh_refused={fresh_refused} fresh_reclaimed={fresh_reclaimed} leaked={leaked} frames_out={frames_out}");
}
