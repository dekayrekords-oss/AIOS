//! Host checks for Stage E6a-1: the spawn's evict-before-alloc quota and the
//! teardown waits as pure decisions.
//!
//! NOTE-B: a spawn that will allocate a fresh stack takes, under G1, retired
//! records of the process's other slots until the fresh run fits the
//! retained-stack quota (clean records first), marks its group evicting so
//! the process's other spawns are refused meanwhile, reclaims them in Phase
//! 1.5 before it allocates, and in G2 clears the mark and hands back any it
//! could not reclaim; a refused hand-back is released after G2. So a spawn
//! refused after Phase 1.5 hands its fresh run back instead of orphaning it,
//! and `put_retired_stack_locked` keeps its fresh-run check for a sibling
//! that retires in the gap.
//!
//! [REAL glue / MODEL hooks] tests run the real `thread_kernel::run` over a
//! model kernel whose `take_evict_stacks` follows `take_evict_stacks_locked`
//! (both pinned by the [GUARD] test), and check after every call that every
//! frame out is held by exactly one record, every mapped page belongs to a
//! mapped or live record, and no guard or pin is left. The [REAL] test runs
//! the pure `thread_proc` wait decisions; its [GUARD] binds the `proc` waits
//! to them and checks the six teardown bodies are unchanged. Host-only.
//!
//! Stage E6a-2 (stack): `Table::open` kills a stale group out of line and
//! builds a new group out of line, so the kill (and any panic under it) never
//! runs below the frame that holds a new `Group`. The [REAL + GUARD] test runs
//! the real `open` through each branch and pins the split, the adapter's
//! purity and the one out-of-line firmware console call.
//!
//! Stage E6a-2 (panic path): the panic handler formats nothing. It renders one
//! fixed line (`panic_line.rs`, included here and run for real) and sends the
//! bytes to the UART without the formatted refusal notice, to ConOut and to the
//! screen; a nested panic prints one static line and halts. The [REAL + GUARD]
//! test runs the renderer and pins that no formatting is left on that path.
use groups::syscall::SyscallFrame;
use groups::thread_adapter::{Caller, Leaf, Table};
use groups::thread_group::entry::Fault;
use groups::thread_group::{Id, Op, Start};
use groups::thread_kernel::{run, Done, EvictBatch, Kernel, TakeRetired, Threads, EVICT_MAX};
use groups::thread_kernel::{make_group, SLOTS};
use groups::thread_model::{usable_range, PAGE_SIZE};
use groups::thread_proc::{group_cpu_policy, initial_thread_frame, next_live_thread_target, spin_wait_poll,
                          thread_gone_decision, thread_not_resident_decision, GroupCpuPolicy, StackSlotState,
                          ThreadStackRecord, ThreadView, WaitPoll};
use groups::thread_v1::{self as sdk, Call, Packet};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

const GLUE: &str = include_str!("../../kernel/src/thread_kernel.rs");
const PROC: &str = include_str!("../../kernel/src/proc.rs");
const ADAPTER: &str = include_str!("../../kernel/src/thread_adapter.rs");
const RULES: &str = include_str!("../../kernel/src/thread_proc.rs");
const MAIN_RS: &str = include_str!("../../kernel/src/main.rs");
const PANIC_RS: &str = include_str!("../../kernel/src/panic.rs");
const PANIC_LINE_RS: &str = include_str!("../../kernel/src/panic_line.rs");
const LOGGER_RS: &str = include_str!("../../kernel/src/logger.rs");
const SERIAL_RS: &str = include_str!("../../kernel/src/arch/x86_64/serial.rs");
const GROUP_RS: &str = include_str!("../../kernel/src/thread_group.rs");
const LOCK_SRC_RS: &str = include_str!("../../kernel/src/lock_src.rs");
const PROTOCOL_RS: &str = include_str!("../../xtask/src/protocol.rs");

#[path = "../../kernel/src/panic_line.rs"]
mod panic_line;

const TEXT: u64 = 0x20_000;
const TLS: u64 = 0x70_000;
const IN: u64 = 0x10_0000;
const ARG: u64 = 0x5eed_0000_0006;
/// Every page of the model maps at its address plus this.
const PHYS_OFFSET: u64 = 0x200_0000;
const MAIN: Caller = Caller { pid: 5, pid_generation: 3, tid: 9, tid_generation: 7 };
/// 65536 bytes are 16 pages (a run of 17 frames); 255 pages make a run of 256.
const LARGE: u64 = 65536;
const BIG: u64 = 255 * PAGE_SIZE;
/// The kernel threads of the model; slot 0 is never handed out.
const KTHREADS: usize = 16;
/// `mm::stack::NOT_REUSABLE` (D6).
const NOT_REUSABLE: u16 = u16::MAX;
/// `proc::RETAINED_STACK_FRAMES_MAX`.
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

/// SHA-256 (FIPS 180-4), for the teardown pins.
fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];
    let mut msg = data.to_vec();
    let bits = (data.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bits.to_be_bytes());
    for chunk in msg.chunks(64) {
        let mut w = [0u32; 64];
        for (i, word) in chunk.chunks(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for (k, wi) in K.iter().zip(w.iter()) {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(*k).wrapping_add(*wi);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (x, y) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *x = x.wrapping_add(y);
        }
    }
    h.iter().map(|x| format!("{x:08x}")).collect()
}

/// One item of `source`: from its head line to its first closing brace in
/// column 0, as the workflow's teardown hashes take it.
fn raw_item<'a>(source: &'a str, head: &str) -> &'a str {
    let key = format!("\n{head}");
    assert_eq!(source.matches(key.as_str()).count(), 1, "`{head}` must appear exactly once");
    let at = source.find(key.as_str()).unwrap() + 1;
    let end = source[at..].find("\n}\n").expect("item end") + at + 3;
    &source[at..end]
}

// ---- Model kernel -----------------------------------------------------------

/// One kernel thread slot of the model.
#[derive(Clone, Copy, Default)]
struct KThread {
    present: bool,
    generation: u32,
    stash: Option<(Option<Op>, Id)>,
}

/// What changes in the gap between G1 and G2 (applied at the first
/// `zero_stack_frames` of a spawn).
#[derive(Clone, Copy)]
enum Gap {
    /// F3: the process is no longer running.
    NotRunning,
    /// A sibling that already trapped its exit leaves its CPU
    /// (`finish_thread`: its live record retires), and then F3.
    SiblingFinishes(Caller),
}

#[derive(Default)]
struct State {
    held: Cell<bool>,
    pins_live: Cell<u32>,
    identity: Cell<Option<Caller>>,
    running: Cell<bool>,
    memory: RefCell<Vec<u8>>,
    space: RefCell<Vec<(u64, Leaf)>>,
    table: RefCell<Option<Box<Threads>>>,
    records: RefCell<[Option<ThreadStackRecord>; 7]>,
    frames: RefCell<BTreeSet<u64>>,
    mapped: RefCell<BTreeMap<u64, u64>>,
    next_run: Cell<u64>,
    allocs: Cell<u32>,
    reclaims: Cell<u32>,
    kthreads: RefCell<Vec<KThread>>,
    // Stage E6a: records taken by `take_evict_stacks`, Phase 1.5 hooks that
    // saw the group marked evicting, and the injections.
    evictions: Cell<u32>,
    mask_seen: Cell<u32>,
    gap: Cell<Option<Gap>>,
    reclaim_refuse: Cell<bool>,
    put_refuse: Cell<Option<u16>>,
    put_invariants: Cell<u32>,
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

/// Frames of the retired records (the quota's count).
fn retained_frames(records: &[Option<ThreadStackRecord>; 7]) -> u64 {
    records.iter().flatten().filter(|r| r.state != StackSlotState::Live).map(|r| r.run_pages).sum()
}

impl State {
    /// Phase 1.5 (and after G2): no guard, the pin held.
    fn phase15(&self) {
        assert!(!self.held.get(), "Phase 1.5 hook under the scheduler lock");
        assert_eq!(self.pins_live.get(), 1, "Phase 1.5 hook without the pin");
    }
    fn free(&self, base: u64, pages: u64) {
        let mut frames = self.frames.borrow_mut();
        for i in 0..pages {
            assert!(frames.remove(&(base + i * PAGE_SIZE)), "frame 0x{:x} freed twice or never allocated", base + i * PAGE_SIZE);
        }
    }
    fn unmap(&self, slot_tid: u16, pages: u64) {
        let (lo, _) = usable_range(slot_tid, pages);
        let mut mapped = self.mapped.borrow_mut();
        for i in 0..pages {
            assert!(mapped.remove(&(lo + i * PAGE_SIZE)).is_some(), "unmap of an absent page");
        }
    }
    fn apply_gap(&self) {
        match self.gap.take() {
            None => {}
            Some(Gap::NotRunning) => self.running.set(false),
            Some(Gap::SiblingFinishes(who)) => {
                assert!(finish(self, who));
                self.running.set(false);
            }
        }
    }
}

/// A retired record's frames go back: unmapped (unless a flush is pending),
/// shot down, freed.
fn reclaim(s: &State, r: ThreadStackRecord) {
    if r.state != StackSlotState::RetiredUnmappedPendingFlush {
        s.unmap(r.slot_tid, r.stack_pages);
    }
    s.free(r.run_base, r.run_pages);
}

impl Kernel for Model {
    type Guard = Held;
    type Pin = Pin;
    fn lock(&mut self) -> Held {
        let s = &self.0;
        assert!(!s.held.get(), "the scheduler lock is taken twice");
        s.held.set(true);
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
        s.pins_live.set(s.pins_live.get() + 1);
        Some(Pin(s.clone()))
    }
    fn copy(&mut self, address: u64, out: &mut [u8]) -> bool {
        let s = &self.0;
        assert!(!s.held.get(), "copy_from_user under the scheduler lock");
        let Some(start) = address.checked_sub(IN) else { return false };
        let memory = s.memory.borrow();
        let Some(src) = memory.get(start as usize..).and_then(|m| m.get(..out.len())) else { return false };
        out.copy_from_slice(src);
        true
    }
    fn leaf(&self, _pin: &Pin, page: u64) -> Option<Leaf> {
        assert!(self.0.held.get(), "page walk outside the scheduler lock");
        self.0.space.borrow().iter().find(|(base, _)| *base == page).map(|(_, leaf)| *leaf)
    }
    fn install_tls(_guard: &mut Held, _base: u64) -> bool {
        panic!("no set-TLS here")
    }
    fn cpu_policy(guard: &mut Held, _who: Caller) -> Option<GroupCpuPolicy> {
        assert!(guard.state.held.get(), "CPU policy read outside G1");
        policy()
    }
    fn exit(&mut self, code: i64) -> ! {
        panic!("the tests here use `run` ({code})")
    }
    fn take_retired_stack(guard: &mut Held, pid: u16, slot_tid: u16) -> TakeRetired {
        let s = &guard.state;
        assert!(s.held.get(), "retired stack taken outside G1");
        assert_eq!(pid, MAIN.pid);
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
        if s.put_refuse.get() == Some(slot_tid) {
            // A refused hand-back (counted, never expected in the kernel).
            s.put_refuse.set(None);
            s.put_invariants.set(s.put_invariants.get() + 1);
            return false;
        }
        let mut records = s.records.borrow_mut();
        assert!(records[index(slot_tid)].is_none(), "two records for one slot");
        // `put_retired_stack_locked`: only a fresh run is charged.
        if fresh && retained_frames(&records) + record.run_pages > RETAINED_STACK_FRAMES_MAX {
            s.quota_refusals.set(s.quota_refusals.get() + 1);
            return false;
        }
        records[index(slot_tid)] = Some(record);
        true
    }
    /// `take_evict_stacks_locked`, over the model's records.
    fn take_evict_stacks(guard: &mut Held, pid: u16, slot_tid: u16, need_frames: u64, out: &mut EvictBatch) -> u8 {
        let s = &guard.state;
        assert!(s.held.get(), "records evicted outside G1");
        assert_eq!(pid, MAIN.pid);
        assert!(out.iter().all(Option::is_none));
        let own = index(slot_tid);
        let mut records = s.records.borrow_mut();
        let mut retained = retained_frames(&records);
        let (mut mask, mut n) = (0u8, 0usize);
        for clean in [true, false] {
            for j in 0..records.len() {
                if retained + need_frames <= RETAINED_STACK_FRAMES_MAX || n == out.len() {
                    return mask;
                }
                let Some(r) = records[j] else { continue };
                let reusable = r.state == StackSlotState::RetiredMapped && r.owner_tid == 0;
                if j == own || r.state == StackSlotState::Live || reusable != clean {
                    continue;
                }
                records[j] = None;
                out[n] = Some(r);
                n += 1;
                mask |= 1u8 << j;
                retained -= r.run_pages;
                s.evictions.set(s.evictions.get() + 1);
            }
        }
        mask
    }
    fn alloc_stack_frames(&mut self, pages: u64) -> Option<u64> {
        let s = &self.0;
        s.phase15();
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
        {
            let frames = s.frames.borrow();
            assert!((1..=pages).all(|i| frames.contains(&(run_base + i * PAGE_SIZE))), "zeroing frames the stack does not hold");
        }
        s.apply_gap();
    }
    fn map_stack_pages(&mut self, _pin: &Pin, slot_tid: u16, run_base: u64, pages: u64) -> Result<(), u64> {
        let s = &self.0;
        s.phase15();
        let (lo, _) = usable_range(slot_tid, pages);
        let mut mapped = s.mapped.borrow_mut();
        for i in 0..pages {
            assert!(mapped.insert(lo + i * PAGE_SIZE, run_base + (1 + i) * PAGE_SIZE).is_none(), "map over a mapped page");
        }
        Ok(())
    }
    fn unmap_and_free_stack(&mut self, _pin: &Pin, _pid: u16, _slot_tid: u16, _run_base: u64, _pages: u64,
                            _mapped: u64) -> Option<ThreadStackRecord> {
        panic!("every map succeeds here")
    }
    fn reclaim_retired_stack(&mut self, _pin: &Pin, pid: u16, record: ThreadStackRecord)
        -> Result<(), ThreadStackRecord> {
        let s = &self.0;
        s.phase15();
        assert_eq!(pid, MAIN.pid);
        if s.table.borrow().as_ref().unwrap().is_evicting(MAIN.pid, MAIN.pid_generation) {
            s.mask_seen.set(s.mask_seen.get() + 1);
        }
        if s.reclaim_refuse.take() {
            // A shootdown that did not complete: the record comes back.
            return Err(record);
        }
        s.reclaims.set(s.reclaims.get() + 1);
        reclaim(s, record);
        Ok(())
    }
    fn release_orphan_stack(&mut self, pin: Option<&Pin>, pid: u16, record: ThreadStackRecord) -> bool {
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
        if !control_ok || !s.running.get() {
            return None;
        }
        initial_thread_frame(start.entry, start.sp, start.arg)?;
        let live = policy()?;
        let mask = live.affinity & !live.rt_isolated & live.limit_mask & start.ordinary_mask;
        if mask == 0 {
            return None;
        }
        let threads = s.kthreads.borrow();
        let tid = (1..KTHREADS).find(|&t| !threads[t].present)?;
        Some((tid as u16, threads[tid].generation + 1, mask))
    }
    fn spawn_child(guard: &mut Held, pid: u16, tid: u16, record: ThreadStackRecord, _start: Start, _mask: u32) -> bool {
        let s = &guard.state;
        assert!(s.held.get(), "child made runnable outside G2");
        assert_eq!(pid, MAIN.pid);
        let mut threads = s.kthreads.borrow_mut();
        let t = &mut threads[tid as usize];
        assert!(!t.present);
        t.present = true;
        t.generation += 1;
        t.stash = None;
        let mut records = s.records.borrow_mut();
        assert!(records[index(record.slot_tid)].is_none(), "the slot's record is the spawn's");
        records[index(record.slot_tid)] = Some(ThreadStackRecord { state: StackSlotState::Live, owner_tid: tid, ..record });
        true
    }
    fn write_control_record(_guard: &mut Held, _phys: u64, _state: u32, _code: i64, _words: Option<(u64, u64)>) {
        panic!("every child here is detached")
    }
    fn wake_control_key(&mut self, _phys: u64) {
        panic!("every child here is detached")
    }
    fn leave_thread(&mut self, code: i64) -> ! {
        panic!("the tests here use `run` ({code})")
    }
    fn invariant_bind_failed(_guard: &mut Held, _pid: u16) {
        panic!("every bind succeeds here")
    }
    fn stash_thread_exit(guard: &mut Held, tid: u16, op: Option<Op>, id: Id) {
        let s = &guard.state;
        assert!(s.held.get(), "thread exit stashed outside G1");
        s.kthreads.borrow_mut()[tid as usize].stash = Some((op, id));
    }
}

fn leaf(frame: u64, writable: bool, executable: bool) -> Leaf {
    Leaf { frame, user: true, writable, executable }
}

/// Parent CPUs 0-3, CPU 2 isolated for RT, budget mask 0-2.
fn policy() -> Option<GroupCpuPolicy> {
    group_cpu_policy(15, 4, 15, Some(7), 0)
}

fn model() -> Model {
    let s = State::default();
    s.running.set(true);
    s.identity.set(Some(MAIN));
    *s.memory.borrow_mut() = vec![0xd3u8; 8192];
    *s.space.borrow_mut() = vec![
        (TEXT, leaf(TEXT + PHYS_OFFSET, false, true)),
        (TLS, leaf(TLS + PHYS_OFFSET, true, false)),
        (IN, leaf(IN + PHYS_OFFSET, false, false)),
        (IN + 4096, leaf(IN + 4096 + PHYS_OFFSET, false, false)),
    ];
    *s.table.borrow_mut() = Some(Box::new(Table::new()));
    let mut threads = vec![KThread::default(); KTHREADS];
    threads[MAIN.tid as usize] = KThread { present: true, generation: MAIN.tid_generation, stash: None };
    *s.kthreads.borrow_mut() = threads;
    Model(Rc::new(s))
}

fn frame(call: Call) -> SyscallFrame {
    let [rdi, rsi, rdx, r10, r8] = call.args;
    SyscallFrame { rax: call.number, rcx: TEXT, r11: 0x202,
        rdi, rsi, rdx, r10, r8, r9: 0, rbx: 13, rbp: 14, r12: 15, r13: 16, r14: 17, r15: 18 }
}

fn detached(bytes: u64) -> Packet {
    Packet::new(TEXT + 7, ARG, bytes, 1, 0, TLS + 128)
}

/// One detached spawn by MAIN through the real glue.
fn spawn(m: &mut Model, bytes: u64) -> Done {
    m.0.identity.set(Some(MAIN));
    m.0.memory.borrow_mut()[..56].copy_from_slice(detached(bytes).bytes());
    run(m, &frame(detached(bytes).at(IN)))
}

/// One call by `who` through the real glue; MAIN is the caller again after.
fn call_as(m: &mut Model, who: Caller, c: Call) -> Done {
    m.0.identity.set(Some(who));
    let done = run(m, &frame(c));
    m.0.identity.set(Some(MAIN));
    done
}

/// `who` exits (its exit is trapped and stashed; it is still on its CPU).
fn exit_as(m: &mut Model, who: Caller) {
    assert_eq!(call_as(m, who, sdk::exit(0)), Done::ThreadExit(0));
}

/// `finish_thread` for an exited child: its member goes back to the group,
/// its live record retires, its slot is cleared.
fn finish(s: &State, who: Caller) -> bool {
    assert!(!s.held.get());
    let stash = s.kthreads.borrow_mut()[who.tid as usize].stash.take();
    let released = match stash {
        Some((op, id)) => s.table.borrow_mut().as_mut().unwrap().finish_exited_member(who.pid, op, id),
        None => false,
    };
    for r in s.records.borrow_mut().iter_mut().flatten() {
        if r.state == StackSlotState::Live && r.owner_tid == who.tid {
            r.state = StackSlotState::RetiredMapped;
            r.owner_tid = 0;
        }
    }
    s.kthreads.borrow_mut()[who.tid as usize].present = false;
    released
}

/// The child on kernel thread `tid`.
fn child(m: &Model, tid: u16) -> Caller {
    let t = m.0.kthreads.borrow()[tid as usize];
    assert!(t.present);
    Caller { pid: MAIN.pid, pid_generation: MAIN.pid_generation, tid, tid_generation: t.generation }
}

fn returned(done: Done) -> u64 {
    match done {
        Done::Return(id) => id,
        other => panic!("spawn refused: {other:?}"),
    }
}

/// After a call: no guard, no pin; every frame out is held by exactly one
/// record; the mapped pages are exactly those of mapped or live records.
/// Returns the frames the process holds.
fn check(m: &Model) -> u64 {
    let s = &m.0;
    assert!(!s.held.get(), "a guard is still held");
    assert_eq!(s.pins_live.get(), 0, "a pin is still live");
    let records = s.records.borrow();
    let mut held = BTreeSet::new();
    let mut mapped = BTreeMap::new();
    for (i, r) in records.iter().enumerate() {
        let Some(r) = r else { continue };
        assert_eq!(index(r.slot_tid), i, "record at the wrong index");
        for f in 0..r.run_pages {
            assert!(held.insert(r.run_base + f * PAGE_SIZE), "a frame held twice");
        }
        if r.state != StackSlotState::RetiredUnmappedPendingFlush {
            let (lo, _) = usable_range(r.slot_tid, r.stack_pages);
            for p in 0..r.stack_pages {
                mapped.insert(lo + p * PAGE_SIZE, r.run_base + (1 + p) * PAGE_SIZE);
            }
        }
    }
    assert_eq!(*s.frames.borrow(), held, "frames out == frames held by records");
    assert_eq!(*s.mapped.borrow(), mapped, "mapped pages == pages of mapped or live records");
    held.len() as u64
}

/// The reap: every record is reclaimed. Returns the frames still out.
fn reap(m: &Model) -> u64 {
    let s = &m.0;
    let records: Vec<ThreadStackRecord> = s.records.borrow_mut().iter_mut().filter_map(Option::take).collect();
    for r in records {
        reclaim(s, r);
    }
    assert_eq!(check(m), 0);
    let out = s.frames.borrow().len() as u64 + s.mapped.borrow().len() as u64;
    out
}

fn record(m: &Model, slot_tid: u16) -> Option<ThreadStackRecord> {
    m.0.records.borrow()[index(slot_tid)]
}

fn evicting(m: &Model) -> bool {
    m.0.table.borrow().as_ref().unwrap().is_evicting(MAIN.pid, MAIN.pid_generation)
}

/// Five 255-page children (runs of 256 frames, slots 2-6) spawn; the first
/// `exited` of them exit and leave their CPUs, so their stacks retire. The
/// others stay live (kernel threads `exited + 1..=5`).
fn children(m: &mut Model, exited: u16) {
    for tid in 1..=5u16 {
        returned(spawn(m, BIG));
        assert_eq!(record(m, tid + 1).map(|r| (r.state, r.owner_tid)), Some((StackSlotState::Live, tid)));
    }
    for tid in 1..=exited {
        let who = child(m, tid);
        exit_as(m, who);
        assert!(finish(&m.0, who));
    }
    assert_eq!(check(m), 5 * 256);
}

// ---- Tests ------------------------------------------------------------------

/// [REAL glue / MODEL hooks -> GUARD: test_e6_quota_evict_and_g2_cap_guard]
/// NOTE-B. (a) A process holding five retired 256-frame stacks (1280 frames,
/// over the 1024-frame quota) spawns a 16-page child: slot 2's run is not
/// reusable, so G1 evicts one other clean record (the fresh 17-frame run
/// then fits), Phase 1.5 reclaims it and slot 2's, and the spawn succeeds.
/// (b) The same spawn refused in G2 (F3) hands its fresh run back under the
/// quota: no orphan. (c) A refused reclaim of the evicted record allocates
/// nothing and hands every record back uncharged (Unavailable); a refused
/// hand-back of an evicted record is released after G2 (Stale). (d) A
/// sibling that retires in the gap pushes the process over the quota: G2's
/// fresh-run check refuses the hand-back and the run is released after G2.
/// (e) A same-size retired run is reused over the quota with no eviction.
/// (f) Clean records are evicted before the ones a failed unmap left.
/// Plus: while a group is marked evicting, the process's spawns are refused
/// before any stack is touched, and only for that process generation.
#[test]
fn test_e6_quota_evicts_before_alloc_never_wedges_or_orphans() {
    // (a)
    let mut m = model();
    children(&mut m, 5);
    let (slot2, slot3) = (record(&m, 2).unwrap(), record(&m, 3).unwrap());
    assert_eq!((slot2.stack_pages, slot3.run_pages), (255, 256));
    let id = returned(spawn(&mut m, LARGE));
    let wedge_ok = u32::from(id != u64::MAX);
    let evicted = m.0.evictions.get();
    assert_eq!((evicted, m.0.reclaims.get(), m.0.allocs.get()), (1, 2, 6), "one eviction, two reclaims, one fresh run");
    assert_eq!(m.0.mask_seen.get(), 2, "the group is marked evicting through Phase 1.5");
    assert!(!evicting(&m), "G2 clears the mark");
    assert_eq!(record(&m, 2).map(|r| (r.state, r.stack_pages)), Some((StackSlotState::Live, 16)));
    assert_eq!(record(&m, 3), None, "the evicted record is reclaimed");
    assert_eq!(check(&m), 3 * 256 + 17);
    assert_eq!((m.0.orphans.get(), m.0.quota_refusals.get()), (0, 0));
    assert_eq!(reap(&m), 0);

    // (b)
    let mut m = model();
    children(&mut m, 5);
    m.0.gap.set(Some(Gap::NotRunning));
    assert_eq!(spawn(&mut m, LARGE), Done::Refused(Fault::Exhausted));
    m.0.running.set(true);
    let f3_orphans = m.0.orphans.get();
    assert_eq!((f3_orphans, m.0.quota_refusals.get(), m.0.evictions.get()), (0, 0, 1));
    let back = record(&m, 2).expect("the fresh run is back");
    assert_eq!((back.state, back.owner_tid, back.stack_pages, back.run_pages), (StackSlotState::RetiredMapped, 0, 16, 17));
    assert_eq!(check(&m), 3 * 256 + 17, "under the quota");
    let fresh_ok = u32::from(check(&m) <= RETAINED_STACK_FRAMES_MAX);
    assert_eq!(reap(&m), 0);

    // (c)
    let mut m = model();
    children(&mut m, 5);
    let before = (record(&m, 2), record(&m, 3));
    m.0.reclaim_refuse.set(true);
    assert_eq!(spawn(&mut m, LARGE), Done::Refused(Fault::Unavailable));
    assert_eq!((record(&m, 2), record(&m, 3)), before, "both back unchanged");
    assert_eq!((m.0.allocs.get(), m.0.reclaims.get(), m.0.orphans.get()), (5, 0, 0), "nothing allocated or freed");
    assert!(!evicting(&m));
    assert_eq!(check(&m), 5 * 256);
    let busy_back = u32::from(m.0.quota_refusals.get() == 0 && m.0.put_invariants.get() == 0);
    // A refused hand-back of the evicted record: released after G2.
    m.0.reclaim_refuse.set(true);
    m.0.put_refuse.set(Some(3));
    assert_eq!(spawn(&mut m, LARGE), Done::Refused(Fault::Stale));
    assert_eq!((m.0.put_invariants.get(), m.0.orphans.get(), m.0.allocs.get()), (1, 1, 5));
    assert_eq!((record(&m, 2), record(&m, 3)), (before.0, None), "slot 2's record back, slot 3's released");
    assert!(!evicting(&m));
    assert_eq!(check(&m), 4 * 256);
    assert_eq!(reap(&m), 0);

    // (d)
    let mut m = model();
    children(&mut m, 4);
    let sibling = child(&m, 5);
    exit_as(&mut m, sibling);
    m.0.gap.set(Some(Gap::SiblingFinishes(sibling)));
    assert_eq!(spawn(&mut m, LARGE), Done::Refused(Fault::Stale));
    m.0.running.set(true);
    assert_eq!(m.0.evictions.get(), 0, "768 + 17 fit at G1");
    let gap_cap = m.0.quota_refusals.get();
    assert_eq!((gap_cap, m.0.orphans.get()), (1, 1), "the fresh run is refused at G2 and released after");
    assert_eq!(record(&m, 2), None);
    assert_eq!(record(&m, 6).map(|r| (r.state, r.owner_tid)), Some((StackSlotState::RetiredMapped, 0)));
    assert_eq!(check(&m), 4 * 256);
    assert_eq!(reap(&m), 0);

    // (e)
    let mut m = model();
    children(&mut m, 5);
    returned(spawn(&mut m, BIG));
    assert_eq!((m.0.evictions.get(), m.0.allocs.get(), m.0.reclaims.get()), (0, 5, 0), "reused, nothing evicted");
    let reused_ok = u32::from(record(&m, 2).is_some_and(|r| r.state == StackSlotState::Live && r.run_base == slot2.run_base));
    assert_eq!(check(&m), 5 * 256);
    assert_eq!(reap(&m), 0);

    // (f)
    let mut m = model();
    children(&mut m, 5);
    m.0.records.borrow_mut()[1].as_mut().unwrap().owner_tid = NOT_REUSABLE;
    returned(spawn(&mut m, LARGE));
    assert_eq!(m.0.evictions.get(), 1);
    assert!(record(&m, 3).is_some() && record(&m, 4).is_none(), "the clean record goes first");
    assert_eq!(reap(&m), 0);
    let mut m = model();
    children(&mut m, 5);
    for i in 1..5 {
        m.0.records.borrow_mut()[i].as_mut().unwrap().owner_tid = NOT_REUSABLE;
    }
    returned(spawn(&mut m, LARGE));
    assert_eq!(m.0.evictions.get(), 1);
    assert!(record(&m, 3).is_none() && record(&m, 4).is_some(), "with no clean record, the first other one goes");
    let frames_out = reap(&m);

    // The mark: spawns are refused before anything is touched, for this
    // process generation only.
    let mut m = model();
    children(&mut m, 5);
    m.0.table.borrow_mut().as_mut().unwrap().set_evicting(MAIN.pid, MAIN.pid_generation + 1, 1);
    assert!(!evicting(&m), "another generation is not marked");
    m.0.table.borrow_mut().as_mut().unwrap().set_evicting(MAIN.pid, MAIN.pid_generation, 1);
    assert_eq!(spawn(&mut m, LARGE), Done::Refused(Fault::Unavailable));
    assert_eq!((m.0.evictions.get(), m.0.allocs.get(), m.0.reclaims.get()), (0, 5, 0));
    assert_eq!(record(&m, 2), Some(slot2), "the slot's record is not taken");
    m.0.table.borrow_mut().as_mut().unwrap().set_evicting(MAIN.pid, MAIN.pid_generation, 0);
    returned(spawn(&mut m, LARGE));
    assert_eq!(EVICT_MAX, 6);
    assert_eq!(reap(&m), 0);
    println!("STAGEE6A_QUOTA_EVICT wedge_ok={wedge_ok} evicted={evicted} fresh_ok={fresh_ok} f3_orphans={f3_orphans} busy_back={busy_back} gap_cap={gap_cap} reused_ok={reused_ok} frames_out={frames_out}");
}

/// [GUARD] The sources the model stands for: `take_evict_stacks_locked` in
/// `proc.rs` (two passes, clean first, under G1 with the other readers of
/// the quota), the `(pid, generation)`-keyed mark in the adapter, the shared
/// `reusable` test, the unified reclaim loop before `alloc_stack_frames`,
/// the G2 hand-back of evicted records and the single release after G2, the
/// fresh-run check kept in `put_retired_stack_locked`, and the `Live` hook
/// (its import not between the two the E5a guard pins together).
#[test]
fn test_e6_quota_evict_and_g2_cap_guard() {
    let code = code_only(PROC);
    let evict = between(&code, "pub(crate) fn take_evict_stacks_locked(", "\n}\n");
    in_order(evict, &[
        "let Some(own) = stack_index(slot_tid) else { return 0 };",
        "if !p.present {\n        return 0;",
        ".filter(|r| r.state != rules::StackSlotState::Live)",
        "for clean in [true, false] {",
        "if retained.saturating_add(need_frames) <= RETAINED_STACK_FRAMES_MAX || n == out.len() {\n                return mask;",
        "let reusable = r.state == rules::StackSlotState::RetiredMapped && r.owner_tid == 0;",
        "if j == own || r.state == rules::StackSlotState::Live || reusable != clean {\n                continue;",
        "p.thread_stacks[j] = None;",
        "out[n] = Some(r);",
        "mask |= 1u8 << j;",
    ]);
    assert!(!evict.contains("lock_sched") && !evict.contains("alloc"), "under G1, no lock and no allocation");
    once(&code, "take_evict_stacks_locked(");
    let put = between(&code, "pub(crate) fn put_retired_stack_locked(", "\n}\n");
    in_order(put, &["if fresh {", "if retained.saturating_add(record.run_pages) > RETAINED_STACK_FRAMES_MAX {",
                    "p.thread_stacks[i] = Some(record);"]);
    let g2_fresh_cap = 1;
    // The adapter's mark.
    let adapter = code_only(ADAPTER);
    once(&adapter, "    evicting_mask: u8,\n");
    once(&adapter, "Entry { pid: who.pid, evicting_mask: 0, generation: who.pid_generation, group, members }");
    let set = between(&adapter, "    pub fn set_evicting(&mut self, pid: u16, generation: u32, mask: u8) {", "\n    }\n");
    once(set, "self.entry_mut(pid).filter(|e| e.generation == generation)");
    let is = between(&adapter, "    pub fn is_evicting(&self, pid: u16, generation: u32) -> bool {", "\n    }\n");
    once(is, "e.generation == generation && e.evicting_mask != 0");
    let evicting_mask = adapter.matches("evicting_mask").count() / 4;
    // The glue.
    let glue = code_only(GLUE);
    once(&glue, "fn reusable(record: ThreadStackRecord, pages: u64) -> bool {");
    assert_eq!(glue.matches("reusable(record, ").count(), 2, "Branch A and the G1 eviction");
    let reusable_shared = 1;
    once(&glue, "pub type EvictBatch = [Option<ThreadStackRecord>; EVICT_MAX];");
    let run = between(&glue, "fn stage<K: Kernel>", "\npub fn call<");
    in_order(run, &[
        "let mut g1 = k.lock();",
        "Ok(_) if frame.rax == THREAD_SPAWN && table.is_evicting(who.pid, who.pid_generation) => Err(Fault::Unavailable),",
        "retired: K::take_retired_stack(&mut g1, who.pid, slot_tid),",
        "TakeRetired::Record(record) => !reusable(record, start.pages),",
        "let mask = K::take_evict_stacks(&mut g1, who.pid, slot_tid, 1 + start.pages, &mut evict);",
        "K::threads(&mut g1).set_evicting(who.pid, who.pid_generation, mask);",
        "drop(g1);",
        "prepare_stack(k, p, who.pid, plan.slot_tid, plan.start.pages, plan.retired, &mut evict)",
        "let mut g2 = k.lock();",
        "if K::put_retired_stack(&mut g2, who.pid, plan.slot_tid, record, stack.fresh()) { None } else { Some(record) }",
        "K::threads(&mut g2).set_evicting(who.pid, who.pid_generation, 0);",
        "if K::put_retired_stack(&mut g2, who.pid, record.slot_tid, record, false) {\n                            *slot = None;",
        "let held = orphan.or_else(|| evict.iter().find_map(|r| *r));",
        "drop(g2);",
        "for record in evict.into_iter().chain(core::iter::once(orphan)).flatten() {",
        "drop(pin);\n            done",
    ]);
    assert_eq!(run.matches("k.release_orphan_stack(").count(), 1, "one release, after G2");
    let prepare = between(&glue, "fn prepare_stack<K: Kernel>(", "\n}\n");
    in_order(prepare, &[
        "TakeRetired::Record(record) if reusable(record, pages) => {",
        "for item in evict.iter_mut().chain(core::iter::once(&mut slot_rec)) {",
        "match k.reclaim_retired_stack(pin, pid, record) {",
        "rest => Stack::EvictFailed(rest),",
        "let Some(run_base) = k.alloc_stack_frames(pages) else { return Stack::Oom };",
    ]);
    once(&glue, "Stack::LiveInvariant | Stack::ReclaimFailed(_) | Stack::EvictFailed(_) => Some(Fault::Unavailable),");
    // The `Live` hook, and its import apart from the pinned pair.
    let live = between(&glue, "#[cfg(target_os = \"uefi\")]\npub(crate) mod live {", "\n}\n");
    once(live, "        fn take_evict_stacks(guard: &mut SchedGuard, pid: u16, slot_tid: u16, need_frames: u64, out: &mut EvictBatch) -> u8 {\n            proc::take_evict_stacks_locked(guard, pid, slot_tid, need_frames, out)\n        }\n");
    once(live, "    use super::{call, Caller, EvictBatch, Kernel, Leaf, Threads, SLOTS};\n");
    once(live, "    use super::TakeRetired;\n    use crate::mm::stack::ThreadStack;\n");
    let evict_hook = 1;
    let live_hooks = 1;
    println!("STAGEE6A_QUOTA_GUARD evict_hook={evict_hook} evicting_mask={evicting_mask} reusable_shared={reusable_shared} g2_fresh_cap={g2_fresh_cap} live_hooks={live_hooks}");
}

/// [REAL] The pure wait decisions `proc` now calls: a thread is gone when
/// its slot is clear, reused (another generation) or dead; not resident when
/// clear, reused or off every CPU; one poll checks the condition before the
/// clock; `drive_until_all_dead` targets the lowest live thread with its
/// slot's generation. A wait whose slot is reused in the middle ends at once
/// (no hang), a wait that never sees its condition gives up at the deadline,
/// and `drive_until_all_dead`'s `2 * MAX_THREADS` rounds cover every thread.
#[test]
fn test_e6_proc_wait_spin_model_slot_reuse_and_timeout() {
    // (present, slot generation, target generation, dead/resident, gone, not resident)
    let cases: [(bool, u32, u32, bool, bool, bool); 6] = [
        (false, 1, 1, false, true, true),
        (true, 2, 1, false, true, true),
        (true, 1, 1, true, true, false),
        (true, 1, 1, false, false, true),
        (true, 0, 1, true, true, true),
        (false, 2, 1, true, true, true),
    ];
    let mut gone_cases = 0;
    let mut nonres_cases = 0;
    for (present, slot_gen, target, flag, gone, not_resident) in cases {
        assert_eq!(thread_gone_decision(present, slot_gen, target, flag), gone, "gone {present} {slot_gen} {target} {flag}");
        gone_cases += 1;
        assert_eq!(thread_not_resident_decision(present, slot_gen, target, flag), not_resident,
                   "not resident {present} {slot_gen} {target} {flag}");
        nonres_cases += 1;
    }
    let polls = [
        (true, 0, 10, WaitPoll::Done),
        (false, 5, 10, WaitPoll::Continue),
        (false, 10, 10, WaitPoll::TimedOut),
        (false, 11, 10, WaitPoll::TimedOut),
        (true, 11, 10, WaitPoll::Done),
    ];
    let mut poll_cases = 0;
    for (met, now, deadline, want) in polls {
        assert_eq!(spin_wait_poll(met, now, deadline), want);
        poll_cases += 1;
    }
    // `drive_until_all_dead`'s target, over 32 slots.
    let view = |present: bool, pid_matches: bool, dead: bool| ThreadView { present, pid_matches, dead, ..ThreadView::default() };
    let mut slots = [(ThreadView::default(), 0u32); 32];
    let mut all_dead_cases = 0;
    assert_eq!(next_live_thread_target(&slots), None, "no thread");
    all_dead_cases += 1;
    slots[0] = (view(true, true, false), 4);
    assert_eq!(next_live_thread_target(&slots), None, "slot 0 is idle and never chosen");
    all_dead_cases += 1;
    slots[3] = (view(true, false, false), 1);
    slots[5] = (view(true, true, true), 2);
    slots[7] = (view(true, true, false), 9);
    slots[9] = (view(true, true, false), 3);
    assert_eq!(next_live_thread_target(&slots), Some((7, 9)), "another pid and a dead thread are skipped");
    all_dead_cases += 1;
    slots[7].0.dead = true;
    assert_eq!(next_live_thread_target(&slots), Some((9, 3)));
    all_dead_cases += 1;
    // The loop of `drive_until_all_dead`: each target is driven dead; every
    // live thread is reached well inside 2 * MAX_THREADS rounds.
    let mut table = [(ThreadView::default(), 0u32); 32];
    for (s, slot) in table.iter_mut().enumerate().skip(1) {
        *slot = (view(true, s % 3 != 0, false), s as u32);
    }
    let mut rounds = 0;
    while let Some((s, generation)) = next_live_thread_target(&table) {
        assert!(rounds < 2 * table.len(), "bounded");
        assert_eq!(table[s as usize].1, generation);
        table[s as usize].0.dead = true;
        rounds += 1;
    }
    assert_eq!(rounds, (1..32).filter(|s| s % 3 != 0).count());
    // A wait whose slot is reused (generation 1 -> 2) mid-wait: the next
    // poll ends it. The thread it waited for is gone.
    let (deadline, mut now, mut slot_gen) = (100u64, 0u64, 1u32);
    let mut waited = 0;
    let reuse_no_hang = loop {
        match spin_wait_poll(thread_gone_decision(true, slot_gen, 1, false), now, deadline) {
            WaitPoll::Done => break u32::from(waited == 3 && now < deadline),
            WaitPoll::TimedOut => panic!("a reused slot must not hang the wait"),
            WaitPoll::Continue => {}
        }
        waited += 1;
        now += 1;
        if waited == 3 {
            slot_gen = 2;
        }
    };
    // A thread that stays resident: the wait gives up exactly at the deadline.
    let mut now = 0u64;
    let timeout_refused = loop {
        match spin_wait_poll(thread_not_resident_decision(true, 1, 1, true), now, 8) {
            WaitPoll::Done => panic!("a resident thread is not gone"),
            WaitPoll::TimedOut => break u32::from(now == 8),
            WaitPoll::Continue => now += 1,
        }
    };
    println!("STAGEE6A_PROC_WAIT_MODEL gone_cases={gone_cases} nonres_cases={nonres_cases} poll_cases={poll_cases} all_dead_cases={all_dead_cases} reuse_no_hang={reuse_no_hang} timeout_refused={timeout_refused}");
}

/// [GUARD] `proc` binds its waits to the pure decisions: `thread_gone_locked`
/// (and through it `wait_kill_finalized` and `drive_until_dead`),
/// `wait_not_resident` and `drive_until_all_dead`; the loops, the lock and
/// the clock stay in `proc`. The six teardown bodies the workflow pins are
/// unchanged (their hashes), and `thread_proc.rs` stays pure.
#[test]
fn test_e6_proc_wait_spin_model_bound_guard() {
    let code = code_only(PROC);
    let gone = between(&code, "fn thread_gone_locked(sg: &mut SchedGuard, tid: u16, generation: u32) -> bool {", "\n}\n");
    once(gone, "rules::thread_gone_decision(t.present, t.generation, generation, t.state.is_dead())");
    let kill = between(&code, "fn wait_kill_finalized(tid: u16, generation: u32) -> bool {", "\n}\n");
    in_order(kill, &["thread_gone_locked(&mut sg, tid, generation)", "match rules::spin_wait_poll(gone, tick_now(), deadline) {",
                     "rules::WaitPoll::Done => return true,", "rules::WaitPoll::TimedOut => {", "return false;",
                     "rules::WaitPoll::Continue => {}", "for _ in 0..TERMINATE_WAIT_PAUSES {"]);
    let resident = between(&code, "fn wait_not_resident(tid: u16, generation: u32) -> bool {", "\n}\n");
    in_order(resident, &["rules::thread_not_resident_decision(t.present, t.generation, generation, t.run_cpu != NO_CPU)",
                         "match rules::spin_wait_poll(gone, tick_now(), deadline) {", "rules::WaitPoll::Done => return true,",
                         "rules::WaitPoll::TimedOut => {", "rules::WaitPoll::Continue => {}", "for _ in 0..TERMINATE_WAIT_PAUSES {"]);
    let dead = between(&code, "fn drive_until_dead(tid: u16, generation: u32) -> bool {", "\n}\n");
    once(dead, "thread_gone_locked(&mut sg, tid, generation)");
    let all = between(&code, "fn drive_until_all_dead(pid: u16) -> bool {", "\n}\n");
    in_order(all, &["for _ in 0..2 * MAX_THREADS {", "let mut sg = lock_sched();", "rules::next_live_thread_target(&slots)",
                    "let Some((s, generation)) = next else { return true };", "if !drive_until_dead(s, generation) {"]);
    let bound_helpers = ["rules::thread_gone_decision(", "rules::thread_not_resident_decision(", "rules::spin_wait_poll(",
                         "rules::next_live_thread_target("]
        .iter()
        .filter(|h| code.contains(*h))
        .count();
    assert_eq!(bound_helpers, 4);
    assert_eq!(code.matches("rules::spin_wait_poll(").count(), 2);
    // The six teardown bodies (the workflow's pins).
    let teardown = [
        ("pub fn exit_current(code: i64) -> ! {", "4ce2ef97582598bfa6ac5a041e7dcc6b227a4da0ed91df03834fa186fbe04072"),
        ("fn terminate_checked(pid: u16, code: i64, owner: Option<u64>, local_budget: bool) -> bool {",
         "3a8f80f7eac634055677e985d865634aa958ae81b1a8891275ebe7f295950ad5"),
        ("pub fn kill(pid: u16) -> bool {", "a36ef626eccf2a028d9baff895532c142ab2efd74736b1358bf97aedfaca3348"),
        ("fn finish_thread(tid: u16) {", "82e5084e6556318919b5aab08f1bd109ed4e7fd0df42a19da3527fa005af1269"),
        ("pub fn join(pid: u16) -> Option<i64> {", "48e70f926ec018392bb55a43793fda5984043a3427c0017c8f9e27c3c1e18301"),
        ("fn reap_checked(pid: u16, owner: Option<u64>) -> Option<i64> {", "6bc65cc1025b038bd50c30a711cbab8f718be990c380a762ef1619b7adb5f012"),
    ];
    let mut teardown_unchanged = 0;
    for (head, want) in teardown {
        assert_eq!(sha256_hex(raw_item(PROC, head).as_bytes()), want, "`{head}` changed");
        teardown_unchanged += 1;
    }
    // thread_proc.rs stays pure: one path, no unsafe, no crate attribute.
    assert_eq!(RULES.matches("crate::").count(), 1);
    assert!(!RULES.contains("unsafe") && !RULES.contains("#!["));
    println!("STAGEE6A_PROC_WAIT_GUARD bound_helpers={bound_helpers} teardown_unchanged={teardown_unchanged}");
}

/// [REAL + GUARD] Stage E6a-2 (stack). The real `Table::open`: a new process
/// gets one group (made once) bound to the caller; the same generation gets
/// its bound member and nothing is made; an unbound thread of it is Stale; a
/// later generation kills the old group first and is then replaced once
/// drained (else Unavailable, nothing made); a full table is Exhausted and
/// nothing is made. Pinned: the stale kill only in `retire_stale_group`, the
/// new group only in `place_group`, both `#[inline(never)]`, the glue's
/// `open_group` unchanged, the adapter's purity, and the one ConOut call kept
/// out of line in `firmware_console_chunk` behind the exit latch.
#[test]
fn test_e6_stack_panic_and_open_group_bound_guard() {
    let made = Cell::new(0u32);
    let mut t: Box<Threads> = Box::new(Table::new());
    let mut cases = 0;
    // (a) A new process.
    let owner = t.open(MAIN, || { made.set(made.get() + 1); make_group(policy()) }).unwrap();
    assert_eq!(made.get(), 1);
    assert!(t.group(MAIN.pid, MAIN.pid_generation).is_some_and(|g| g.owner() == owner));
    cases += 1;
    // (b) The same generation: the bound caller.
    assert_eq!(t.open(MAIN, || { made.set(made.get() + 1); make_group(policy()) }), Ok(owner));
    assert_eq!(made.get(), 1);
    cases += 1;
    // (c) An unbound thread of the same generation.
    let unbound = Caller { tid: MAIN.tid + 1, ..MAIN };
    assert_eq!(t.open(unbound, || { made.set(made.get() + 1); make_group(policy()) }), Err(Fault::Stale));
    assert_eq!(made.get(), 1);
    cases += 1;
    // (d) A later generation of the same pid.
    let next = Caller { pid_generation: MAIN.pid_generation + 1, ..MAIN };
    // The old group has no waiter, operation or session, so kill drains it at
    // once and the slot is replaced (the Unavailable arm is not taken here).
    let replaced = t.open(next, || { made.set(made.get() + 1); make_group(policy()) });
    assert!(replaced.is_ok(), "(d) a drained stale group is replaced: {replaced:?}");
    let id = replaced.unwrap();
    assert_eq!(made.get(), 2);
    assert!(t.group(MAIN.pid, MAIN.pid_generation).is_none());
    assert!(!t.is_sealed(MAIN.pid));
    assert!(t.group(next.pid, next.pid_generation).is_some_and(|g| g.owner() == id));
    cases += 1;
    // (e) A full table.
    let mut full: Box<Threads> = Box::new(Table::new());
    for k in 0..SLOTS {
        let who = Caller { pid: 100 + k as u16, ..MAIN };
        assert!(full.open(who, || make_group(policy())).is_ok());
    }
    let late = Caller { pid: 100 + SLOTS as u16, ..MAIN };
    let before = made.get();
    assert_eq!(full.open(late, || { made.set(made.get() + 1); make_group(policy()) }), Err(Fault::Exhausted));
    assert_eq!(made.get(), before);
    cases += 1;
    assert_eq!(cases, 5);
    // The split.
    let code = code_only(ADAPTER);
    let open = between(&code, "    pub fn open(&mut self, who: Caller, make: impl FnOnce() -> Result<Group<E>, Error>)", "\n    }\n");
    in_order(open, &["if let Some(id) = self.retire_stale_group(who)? {", "return Ok(id);", "self.place_group(who, make)"]);
    assert!(!open.contains("kill") && !open.contains("make()"));
    once(&code, "    #[inline(never)]\n    fn retire_stale_group(&mut self, who: Caller) -> Result<Option<Id>, Fault> {\n");
    once(&code, "    #[inline(never)]\n    fn place_group(&mut self, who: Caller, make: impl FnOnce() -> Result<Group<E>, Error>)\n");
    let retire = between(&code, "    fn retire_stale_group(", "\n    }\n");
    in_order(retire, &["e.group.kill();", "if !e.group.drained() {", "return Err(Fault::Unavailable);",
                       "return self.caller(who).map(Some);", "self.slots[i] = None;"]);
    assert!(!retire.contains("make"));
    let place = between(&code, "    fn place_group(", "\n    }\n");
    in_order(place, &["let slot = self.slots.iter_mut().find(|s| s.is_none()).ok_or(Fault::Exhausted)?;",
                      "let group = make().map_err(Fault::from)?;",
                      "*slot = Some(Entry { pid: who.pid, evicting_mask: 0, generation: who.pid_generation, group, members });"]);
    assert!(!place.contains("kill") && !place.contains("self.slots["));
    once(&code, "make().map_err(Fault::from)?;");
    let inline_never = code.matches("#[inline(never)]\n    fn ").count() - 1;
    assert_eq!((inline_never, code.matches("#[inline(never)]").count()), (2, 3));
    assert_eq!(ADAPTER.matches("crate::").count(), 4);
    assert!(!ADAPTER.contains("unsafe") && !ADAPTER.contains("alloc::"));
    once(&code_only(GLUE), "#[inline(never)]\nfn open_group(table: &mut Threads, who: Caller, policy: Option<GroupCpuPolicy>) -> Result<Id, Fault> {\n    table.open(who, || make_group(policy))\n}\n");
    // The ConOut cut: one firmware call, out of line, behind the exit latch.
    let main = code_only(MAIN_RS);
    once(&main, "#[inline(never)]\nfn firmware_console_chunk(text: &[u16]) -> bool {\n");
    once(&main, "(*output).output_string");
    let live = between(&main, "fn console_services_live() -> bool {", "\n}\n");
    in_order(live, &["!CONOUT_CLOSED.load(", "&& !entry_stack::AIOS_EBS_COMMITTED.load("]);
    assert_eq!((main.matches("CONOUT_CLOSED.store(").count(), main.matches("CONOUT_CLOSED.store(true,").count()), (1, 1));
    assert_eq!((main.matches("AIOS_EBS_COMMITTED.store(").count(), main.matches("AIOS_EBS_COMMITTED.store(true,").count()), (1, 1));
    println!("STAGEE6A_STACK_HARDEN single_group=1 stale_kill_apart=1 inline_never={inline_never} conout_cut_guard=1 open_cases={cases}");
}


/// [REAL + GUARD] Stage E6a-2 (panic path). The real panic-line renderer:
/// location and plain message exactly as `PanicInfo`'s Display wrote them, a
/// message with arguments replaced by `[fmt_elided]`, no location, the decimal
/// edges, and a line longer than the buffer cut at 513 bytes. Pinned: the
/// handler renders, emits the bytes without formatting, guards a nested panic
/// first; the fatal UART path leaves the (formatting) refusal notice owed; the
/// ConOut path sends bytes; the two deep-path panics carry static messages.
#[test]
fn test_e6_panic_line_renders_without_fmt_guard() {
    use panic_line::{render, PanicLine, FMT_ELIDED, PANIC_LINE_BYTES, TRUNCATED};
    let text = |location: Option<(&str, u32, u32)>, message: Option<&str>| {
        let mut line = PanicLine::new();
        render(&mut line, location, message);
        String::from_utf8(line.as_bytes().to_vec()).unwrap()
    };
    let mut cases = 0;
    let at = ("kernel/src/thread_group.rs", 438, 21);
    let msg = "registered waiter has exactly one queue entry";
    assert_eq!(text(Some(at), Some(msg)), format!("!! KERNEL PANIC: panicked at {}:{}:{}:\n{}", at.0, at.1, at.2, msg));
    cases += 1;
    assert_eq!(text(Some(at), None), format!("!! KERNEL PANIC: panicked at {}:{}:{}:\n[fmt_elided]", at.0, at.1, at.2));
    assert_eq!(FMT_ELIDED, b"[fmt_elided]");
    cases += 1;
    assert_eq!(text(None, Some("x")), "!! KERNEL PANIC: panicked:\nx");
    cases += 1;
    assert_eq!(text(Some(("f", 0, u32::MAX)), Some("")), format!("!! KERNEL PANIC: panicked at f:0:{}:\n", u32::MAX));
    cases += 1;
    let long = "y".repeat(2 * PANIC_LINE_BYTES);
    let cut = text(Some(at), Some(long.as_str()));
    assert_eq!(cut.len(), PANIC_LINE_BYTES);
    assert!(cut.as_bytes().ends_with(TRUNCATED) && TRUNCATED == b" [truncated]");
    let kept = &cut[..PANIC_LINE_BYTES - TRUNCATED.len()];
    assert!(long.starts_with(kept.rsplit('\n').next().unwrap()));
    // A line that exactly fills the buffer is not marked.
    let head = text(Some(at), Some("")).len();
    let fill = "z".repeat(PANIC_LINE_BYTES - head);
    let full = text(Some(at), Some(fill.as_str()));
    assert_eq!(full.len(), PANIC_LINE_BYTES);
    assert!(full.ends_with(fill.as_str()) && !full.contains("[truncated]"));
    cases += 1;
    assert_eq!((PANIC_LINE_BYTES, cases), (513, 5));
    // The renderer is pure and formats nothing.
    let line_code = code_only(PANIC_LINE_RS);
    for banned in ["core::fmt", "format", "write!", "crate::", "unsafe", "panic!", "unwrap()", "expect("] {
        assert!(!line_code.contains(banned), "panic_line.rs contains `{banned}`");
    }
    // The handler: nested guard first, then render, then bytes to the three sinks.
    let panic_code = code_only(PANIC_RS);
    let handler = between(&panic_code, "fn panic(info: &PanicInfo<'_>) -> ! {", "\n}\n");
    in_order(handler, &["if PANICKING.swap(true, Ordering::AcqRel) {", "nested_panic();", "render(",
                        "info.message().as_str()", "crate::logger::emit_fatal_bytes(line.as_bytes());",
                        "crate::pre_exit_panic(line.as_bytes());", "crate::graphics::paint_fatal_refusal_bytes(line.as_bytes());",
                        "loop {"]);
    for banned in ["format_args", "{info}", "emit_fatal(", "kprintln", "write!"] {
        assert!(!panic_code.contains(banned), "panic.rs contains `{banned}`");
    }
    let nested = between(&panic_code, "fn nested_panic() -> ! {", "\n}\n");
    once(nested, "crate::arch::x86_64::serial::write_byte_raw_bounded(byte)");
    assert!(!nested.contains("logger::") && !nested.contains("graphics::") && !nested.contains("render("));
    let nested_guard = 1;
    // The fatal console path: bytes only, the refusal notice left owed.
    let logger = code_only(LOGGER_RS);
    let emit = between(&logger, "pub(crate) fn emit_fatal_bytes(line: &[u8]) {", "\n}\n");
    in_order(emit, &["lock_console(terminal::Admission::Fatal)", "if !guard.silent {",
                     "serial::pump_fatal(line);", "mirror::write_bytes(line);"]);
    assert!(!emit.contains("format") && !emit.contains("fmt"));
    let serial = code_only(SERIAL_RS);
    let pump = between(&serial, "pub(crate) fn pump_fatal(bytes: &[u8]) {", "\n}\n");
    assert_eq!(pump.matches("write_byte_fatal(").count(), 2);
    let byte = between(&serial, "fn write_byte_fatal(byte: u8) {", "\n}\n");
    in_order(byte, &["record_absent_loss();", "record_refusal();", "out_u8(THR, byte);", "crate::logger::witness_push(byte);"]);
    assert!(!byte.contains("write_notice_if_owed") && !byte.contains("kprintln"));
    // r3: the same writer at other sizes builds the serial refusal notice and
    // the [LOCK:*] lines, so no serial write and no lock report formats.
    let mut small = PanicLine::<32>::new();
    small.push(b"lsr=0x");
    small.push_hex2(0x6f);
    small.push(b" n=");
    small.push_decimal(u64::MAX);
    small.seal();
    assert_eq!(small.as_bytes(), b"lsr=0x6f n=18446744073709551615");
    let mut short = PanicLine::<16>::new();
    short.push(b"01234567890123456789");
    short.seal();
    assert_eq!(short.as_bytes(), b"0123 [truncated]");
    let notice = between(&serial, "fn write_notice_if_owed() {", "\n}\n");
    in_order(notice, &["TX_NOTICE.store(false, Ordering::Relaxed);", "line.push(b\"serial: tx refused lsr=0x\");",
                       "line.push_hex2(", "line.push(b\" dropped\");", "pump_fatal(line.as_bytes());",
                       "TX_NOTICE_WRITING.store(false, Ordering::Release);"]);
    assert!(!notice.contains("kprintln") && !notice.contains("format_args"));
    once(&serial, "#[inline(never)]\n#[cold]\nfn write_notice_if_owed() {\n");
    let line_out = between(&logger, "pub(crate) fn emit_line_bytes(line: &[u8]) {", "\n}\n");
    in_order(line_out, &["lock_console(terminal::Admission::Ordinary)", "serial::pump(line);", "mirror::write_bytes(line);"]);
    assert!(!line_out.contains("fmt"));
    let lock_src = code_only(LOCK_SRC_RS);
    for banned in ["kprintln", "format_args", "write!", "core::fmt"] {
        assert!(!lock_src.contains(banned), "lock_src.rs contains `{banned}`");
    }
    assert_eq!(lock_src.matches("emit_diag(&mut line);").count(), 3);
    once(&lock_src, "fn emit_diag(line: &mut DiagLine) {\n");
    // r4 (N10): `report_order`'s builder, replayed step by step through the
    // real writer for the negative control's pair, is the harness shape.
    let probe_at = "pub const LOCK_ORDER_PROBE: &str = \"";
    let probe = &between(PROTOCOL_RS, probe_at, "\";")[probe_at.len()..];
    let order = between(&lock_src, "fn report_order(v: OrderViolation<'_>) {\n", "\n}\n");
    let mut replay = PanicLine::<192>::new();
    let mut steps = 0;
    for step in order.lines().skip(1).map(str::trim) {
        match step {
            "let mut line = DiagLine::new();" | "emit_diag(&mut line);" => {}
            "line.push(v.acquiring.as_bytes());" => replay.push(b"ipc.order_probe"),
            "line.push_decimal(u64::from(v.acquiring_rank));" => replay.push_decimal(0),
            "line.push(v.held.as_bytes());" => replay.push(b"pmm.order_probe"),
            "line.push_decimal(u64::from(v.held_rank));" => replay.push_decimal(2),
            other => {
                let literal = other.strip_prefix("line.push(b\"").and_then(|r| r.strip_suffix("\");"))
                    .unwrap_or_else(|| panic!("unknown step in report_order: {other}"));
                assert!(!literal.contains('\\'), "no escapes in a literal step");
                replay.push(literal.as_bytes());
            }
        }
        steps += 1;
    }
    replay.seal();
    assert_eq!(steps, 11);
    assert_eq!(std::str::from_utf8(replay.as_bytes()), Ok(format!("[LOCK:ORDER] {probe}").as_str()));
    in_order(&lock_src, &["line.push(b\"[LOCK:FATAL] recursive lock=\");", "line.push(b\"[LOCK:FATAL] poisoned lock=\");",
                          "line.push(b\"[LOCK:FATAL] timeout lock=\");", "line.push(b\"[LOCK:FATAL] registry overflow capacity=\");",
                          "line.push(b\"[LOCK:ORDER] acquiring=\");", "line.push(b\"[LOCK:SLEEP] \");"]);
    let fmt_free = 1;
    // ConOut: the same bytes, before exit only.
    let main = code_only(MAIN_RS);
    let conout = between(&main, "pub(crate) fn pre_exit_panic(line: &[u8]) {", "\n}\n");
    in_order(conout, &["CONOUT_PANIC_SEEN.swap(true", "if console_services_live() {",
                       "boot_refusal::console_bytes(line, firmware_console_chunk)"]);
    assert!(!conout.contains("format_args"));
    // The two deep-path panics below thread_syscall carry static messages.
    let group = code_only(GROUP_RS);
    let kill = between(&group, "    pub fn kill(&mut self) {", "\n    }\n");
    once(kill, "panic!(\"registered waiter has exactly one queue entry\");");
    assert!(!kill.contains(".expect("));
    let publish = between(&group, "    fn publish(&mut self, t: Task) {", "\n    }\n");
    once(publish, "assert!(woke == 1, \"a published waiter wakes exactly once\");");
    assert!(!publish.contains("assert_eq!"));
    let static_panics = 2;
    println!("STAGEE6A_PANIC_LINE render_cases={cases} fmt_free={fmt_free} nested_guard={nested_guard} static_panics={static_panics} line_bytes={PANIC_LINE_BYTES}");
}

