//! Host checks for Stage E5a: the child stack of a spawn, as a dry run.
//!
//! Live syscall 43 now takes the retired stack record of its slot under G1,
//! then in Phase 1.5 (no guard, the address-space pin held) reuses it
//! (Branch A), gives it back first (Branch B), or allocates, zeroes and maps
//! a fresh stack (Branch C), undoing a refused map there; under G2 the stack
//! goes back to the process as a retired record and the reservation still
//! commits `NoFrame`, so every spawn still returns `u64::MAX`.
//!
//! [REAL glue / MODEL hooks] tests run the real `thread_kernel::run` over a
//! model kernel that owns frames and page-table entries as sets, so every
//! frame and every mapping is accounted for after each call:
//! (I1) every allocated frame is held by exactly one process record or was
//! freed once; (I2) every mapped page belongs to a mapped record; (I3) a
//! shootdown runs exactly when mapped pages were given back; (I4) at most
//! one record per slot; (I5) no guard held and no pin live afterwards;
//! (I6) the caller sees `u64::MAX`. The [GUARD] tests pin the real `Live`
//! hooks, `mm::stack::ThreadStack` and the other kernel sources these
//! models stand for. Stage E5a also carries: the E4a review SHOULD-1 (shared
//! memory maps refuse the thread-stack window and mapped pages), the
//! spawned-stack record lifecycle guard, the E4c2 review pins of the
//! teardown helpers, and the `ThreadFrame` size in the `proc.rs` docs.
//! Stage E5a r2 (review 1): a spawn reclaims a retired stack itself (unmap,
//! shootdown, free) and never takes an entry in the reap's 64-entry
//! reclaim-record table; a refused hand-back is reclaimed after G2 or its
//! frames are counted, and the spawn is refused Stale.
use groups::syscall::SyscallFrame;
use groups::thread_adapter::{Caller, Leaf, Table};
use groups::thread_group::entry::Fault;
use groups::thread_kernel::{call, run, Done, Kernel, TakeRetired, Threads};
use groups::thread_model::{guard_range, overlaps_stack_window, slot_top, stack_window, usable_range, PAGE_SIZE};
use groups::thread_proc::{group_cpu_policy, GroupCpuPolicy, StackSlotState, ThreadStackRecord};
use groups::thread_v1::{self as sdk, Call, Packet};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

const GLUE: &str = include_str!("../../kernel/src/thread_kernel.rs");
const PROC: &str = include_str!("../../kernel/src/proc.rs");
const STACK: &str = include_str!("../../kernel/src/mm/stack.rs");
const SHOOTDOWN_RT: &str = include_str!("../../kernel/src/mm/shootdown_rt.rs");
const SHM: &str = include_str!("../../kernel/src/mm/shared_channel.rs");
const MULTICORE: &str = include_str!("../../kernel/src/multicore_test.rs");

const TEXT: u64 = 0x20_000;
const CONTROL: u64 = 0x40_000;
const TLS: u64 = 0x70_000;
const IN: u64 = 0x10_0000;
const ARG: u64 = 0x5eed_0000_0001;
const MAIN: Caller = Caller { pid: 5, pid_generation: 3, tid: 9, tid_generation: 7 };
/// The slot every spawn here reserves (the group's first free child slot).
const SLOT: u16 = 2;
/// 4097 bytes round to 2 pages; 65536 bytes are 16 pages.
const SMALL: u64 = 4097;
const LARGE: u64 = 65536;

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

/// SHA-256 of `data`, lower-case hex (FIPS 180-4; no dependency).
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

/// The raw text of the item that starts at the line `head` (no leading
/// newline), through its first closing brace in column 0: the method the
/// Stage E4b/E4c1 teardown hashes use.
fn raw_item<'a>(source: &'a str, head: &str) -> &'a str {
    let key = format!("\n{head}");
    assert_eq!(source.matches(key.as_str()).count(), 1, "`{head}` must appear exactly once");
    let at = source.find(key.as_str()).unwrap() + 1;
    let end = source[at..].find("\n}\n").expect("item end") + at + 3;
    &source[at..end]
}

// ---- Model kernel -----------------------------------------------------------

#[derive(Default)]
struct State {
    held: Cell<bool>,
    locks: Cell<u32>,
    pins_live: Cell<u32>,
    pinnable: Cell<bool>,
    no_cpu: Cell<bool>,
    identity: Cell<Option<Caller>>,
    memory: RefCell<Vec<u8>>,
    space: RefCell<Vec<(u64, Leaf)>>,
    table: RefCell<Option<Box<Threads>>>,
    // The process's spawned-stack array, as `proc` holds it.
    records: RefCell<[Option<ThreadStackRecord>; 7]>,
    // Frames out of the allocator, and user mappings (va -> pa).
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
    invariants: Cell<u32>,
    // The reap's reclaim-record table (`shootdown_rt::RECLAIM_RECS`, 64
    // entries, cleared only by `destroy_space` at the end of a reap), as
    // (usable va, pages) keys, and the most entries ever in use.
    recs: RefCell<Vec<(u64, u64)>>,
    recs_max: Cell<usize>,
    // Every entry ever taken (spawn or reap).
    claims: Cell<u32>,
    // Refused hand-backs: released after G2, or kept out of use (frames).
    put_refused: Cell<u32>,
    released: Cell<u32>,
    orphaned: Cell<u32>,
    orphans: RefCell<BTreeSet<u64>>,
    // Injections.
    oom: Cell<bool>,
    map_refuse: Cell<Option<u64>>,
    shootdown_busy: Cell<bool>,
    reclaim_busy: Cell<bool>,
    // Control only: reclaim at a spawn the r1 way (through the reap's table).
    table_path: Cell<bool>,
    put_refuse: Cell<bool>,
    // Every unmap of a refused map fails (the `stuck` arm of unmap_and_free).
    unmap_stuck: Cell<bool>,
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

/// Capacity of `shootdown_rt::RECLAIM_RECS`.
const RECLAIM_RECS: usize = 64;

impl State {
    /// Take an entry in the reap's reclaim-record table for a mapped record,
    /// as `unmap_reclaim` does; `false` when the table is full.
    fn claim(&self, r: &ThreadStackRecord) -> bool {
        let mut recs = self.recs.borrow_mut();
        if recs.len() == RECLAIM_RECS {
            return false;
        }
        recs.push((usable_range(r.slot_tid, r.stack_pages).0, r.stack_pages));
        self.recs_max.set(self.recs_max.get().max(recs.len()));
        self.claims.set(self.claims.get() + 1);
        true
    }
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
        assert!(self.0.held.get(), "page walk outside the scheduler lock");
        self.0.space.borrow().iter().find(|(base, _)| *base == page).map(|(_, leaf)| *leaf)
    }
    fn install_tls(guard: &mut Held, _base: u64) -> bool {
        assert!(guard.state.held.get(), "FS base installed outside G1");
        true
    }
    fn cpu_policy(guard: &mut Held, _who: Caller) -> Option<GroupCpuPolicy> {
        assert!(guard.state.held.get(), "CPU policy read outside G1");
        if guard.state.no_cpu.get() {
            return None;
        }
        group_cpu_policy(15, 4, 15, Some(7), 0)
    }
    fn exit(&mut self, code: i64) -> ! {
        panic!("no test leaves the process here ({code})")
    }
    fn take_retired_stack(guard: &mut Held, pid: u16, slot_tid: u16) -> TakeRetired {
        let s = &guard.state;
        assert!(s.held.get(), "retired stack taken outside G1");
        assert_eq!(pid, MAIN.pid);
        s.takes.set(s.takes.get() + 1);
        let mut records = s.records.borrow_mut();
        match records[index(slot_tid)] {
            None => TakeRetired::Empty,
            Some(r) if r.state == StackSlotState::Live => {
                s.invariants.set(s.invariants.get() + 1);
                TakeRetired::LiveInvariant
            }
            Some(r) => {
                records[index(slot_tid)] = None;
                TakeRetired::Record(r)
            }
        }
    }
    fn put_retired_stack(guard: &mut Held, pid: u16, slot_tid: u16, record: ThreadStackRecord, _fresh: bool) -> bool {
        let s = &guard.state;
        assert!(s.held.get(), "retired stack handed back outside G2");
        assert_eq!(pid, MAIN.pid);
        assert_ne!(record.state, StackSlotState::Live);
        assert_eq!((record.slot_tid, record.owner_tid), (slot_tid, 0));
        if s.put_refuse.get() {
            s.put_refused.set(s.put_refused.get() + 1);
            return false;
        }
        s.puts.set(s.puts.get() + 1);
        let mut records = s.records.borrow_mut();
        assert!(records[index(slot_tid)].is_none(), "two records for one slot (I4)");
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
        let frames = s.frames.borrow();
        assert!((1..=pages).all(|i| frames.contains(&(run_base + i * PAGE_SIZE))), "zeroing frames the stack does not hold");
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
            // No page came off: the whole run stays, as a mapped record.
            return Some(ThreadStackRecord {
                state: StackSlotState::RetiredMapped,
                owner_tid: 0,
                slot_tid,
                stack_pages: pages,
                run_base,
                run_pages: 1 + pages,
            });
        }
        s.unmap(slot_tid, pages, mapped);
        if mapped == 0 {
            s.free(run_base, 1 + pages);
            return None;
        }
        s.shootdowns.set(s.shootdowns.get() + 1);
        if !s.shootdown_busy.get() {
            s.free(run_base, 1 + pages);
            return None;
        }
        s.free(run_base + (1 + mapped) * PAGE_SIZE, pages - mapped);
        Some(ThreadStackRecord {
            state: StackSlotState::RetiredUnmappedPendingFlush,
            owner_tid: 0,
            slot_tid,
            stack_pages: pages,
            run_base,
            run_pages: 1 + mapped,
        })
    }
    fn reclaim_retired_stack(&mut self, _pin: &Pin, pid: u16, record: ThreadStackRecord)
        -> Result<(), ThreadStackRecord> {
        let s = &self.0;
        s.phase15();
        assert_eq!(pid, MAIN.pid);
        s.reclaims.set(s.reclaims.get() + 1);
        if s.reclaim_busy.get() {
            return Err(record);
        }
        if s.table_path.get() && record.state == StackSlotState::RetiredMapped && !s.claim(&record) {
            return Err(record);
        }
        reclaim_spawn(s, record)
    }
    fn release_orphan_stack(&mut self, pin: Option<&Pin>, pid: u16, record: ThreadStackRecord) -> bool {
        let s = &self.0;
        s.phase15();
        assert!(pin.is_some(), "a Commit route always holds the pin");
        assert_eq!(pid, MAIN.pid);
        match reclaim_spawn(s, record) {
            Ok(()) => {
                s.released.set(s.released.get() + 1);
                true
            }
            Err(still) => {
                s.orphaned.set(s.orphaned.get() + 1);
                let mut orphans = s.orphans.borrow_mut();
                for f in 0..still.run_pages {
                    assert!(orphans.insert(still.run_base + f * PAGE_SIZE));
                }
                false
            }
        }
    }
    // Stage E5b: this model keeps the E5a dry run. G2 refuses every child
    // (F3, as if no thread slot were free), so the stack is handed back
    // and the reservation commits `NoFrame` exactly as before; the
    // other E5b hooks are never reached.
    fn g2_prepare_spawn(guard: &mut Held, who: Caller, _start: groups::thread_group::Start, _control_ok: bool)
        -> Option<(u16, u32, u32)> {
        assert!(guard.state.held.get(), "G2 checks outside the scheduler lock");
        assert_eq!(who, MAIN);
        None
    }
    fn spawn_child(_guard: &mut Held, _pid: u16, _tid: u16, _record: ThreadStackRecord,
                   _start: groups::thread_group::Start, _mask: u32) -> bool {
        panic!("the E5a dry run spawns no child")
    }
    fn write_control_record(_guard: &mut Held, _phys: u64, _state: u32, _code: i64, _words: Option<(u64, u64)>) {
        panic!("the E5a dry run spawns no child")
    }
    fn wake_control_key(&mut self, _phys: u64) {
        panic!("the E5a dry run spawns no child")
    }
    fn leave_thread(&mut self, _code: i64) -> ! {
        panic!("the E5a dry run spawns no child")
    }
    fn invariant_bind_failed(_guard: &mut Held, _pid: u16) {
        panic!("the E5a dry run spawns no child")
    }
    fn stash_thread_exit(_guard: &mut Held, _tid: u16, _op: Option<groups::thread_group::Op>,
                         _id: groups::thread_group::Id) {
        panic!("the E5a dry run spawns no child")
    }
}

/// What `ThreadStack::reclaim_retired` does at a spawn (r2): a mapped record
/// is unmapped and shot down, and freed only if the shootdown completed;
/// otherwise it comes back pending-flush, holding the whole run. A pending
/// record is shot down again. No reclaim-record table entry.
fn reclaim_spawn(s: &State, r: ThreadStackRecord) -> Result<(), ThreadStackRecord> {
    match r.state {
        StackSlotState::RetiredMapped => {
            s.unmap(r.slot_tid, r.stack_pages, r.stack_pages);
            s.shootdowns.set(s.shootdowns.get() + 1);
            if s.shootdown_busy.get() {
                return Err(ThreadStackRecord { state: StackSlotState::RetiredUnmappedPendingFlush, ..r });
            }
            s.free(r.run_base, r.run_pages);
            Ok(())
        }
        StackSlotState::RetiredUnmappedPendingFlush => {
            s.shootdowns.set(s.shootdowns.get() + 1);
            if s.shootdown_busy.get() {
                return Err(r);
            }
            s.free(r.run_base, r.run_pages);
            Ok(())
        }
        StackSlotState::Live => Err(r),
    }
}

/// What the reap does with a record (its flush waits until complete).
fn reclaim(s: &State, r: ThreadStackRecord) {
    match r.state {
        StackSlotState::RetiredMapped => {
            s.unmap(r.slot_tid, r.stack_pages, r.stack_pages);
            s.shootdowns.set(s.shootdowns.get() + 1);
            s.free(r.run_base, r.run_pages);
        }
        StackSlotState::RetiredUnmappedPendingFlush => {
            s.shootdowns.set(s.shootdowns.get() + 1);
            s.free(r.run_base, r.run_pages);
        }
        StackSlotState::Live => panic!("a live record is never reclaimed here"),
    }
}

fn leaf(frame: u64, writable: bool, executable: bool) -> Leaf {
    Leaf { frame, user: true, writable, executable }
}

fn model() -> Model {
    let s = State::default();
    s.pinnable.set(true);
    s.identity.set(Some(MAIN));
    *s.memory.borrow_mut() = vec![0xd3u8; 8192];
    *s.space.borrow_mut() = vec![
        (TEXT, leaf(TEXT + 0x200_0000, false, true)),
        (CONTROL, leaf(CONTROL + 0x200_0000, true, false)),
        (TLS, leaf(TLS + 0x200_0000, true, false)),
        (IN, leaf(IN + 0x200_0000, false, false)),
        (IN + 4096, leaf(IN + 4096 + 0x200_0000, false, false)),
    ];
    *s.table.borrow_mut() = Some(Box::new(Table::new()));
    Model(Rc::new(s))
}

fn frame(call: Call) -> SyscallFrame {
    let [rdi, rsi, rdx, r10, r8] = call.args;
    SyscallFrame { rax: call.number, rcx: TEXT, r11: 0x202,
        rdi, rsi, rdx, r10, r8, r9: 0, rbx: 13, rbp: 14, r12: 15, r13: 16, r14: 17, r15: 18 }
}

fn packet(bytes: u64) -> Packet {
    Packet::new(TEXT + 7, ARG, bytes, 0, CONTROL, TLS + 128)
}

/// One spawn of a `bytes` stack through the real glue.
fn spawn(m: &mut Model, bytes: u64) -> Done {
    m.0.memory.borrow_mut()[..56].copy_from_slice(packet(bytes).bytes());
    run(m, &frame(packet(bytes).at(IN)))
}

/// The same through `call`: the value the caller sees (I6).
fn spawn_value(m: &mut Model, bytes: u64) -> u64 {
    m.0.memory.borrow_mut()[..56].copy_from_slice(packet(bytes).bytes());
    call(m, &frame(packet(bytes).at(IN)))
}

/// I1, I2, I4, I5 after a call. Returns the frames the process holds.
fn check(m: &Model) -> u64 {
    let s = &m.0;
    assert!(!s.held.get(), "a guard is still held (I5)");
    assert_eq!(s.pins_live.get(), 0, "a pin is still live (I5)");
    let records = s.records.borrow();
    let mut held = BTreeSet::new();
    let mut mapped = BTreeMap::new();
    for (i, r) in records.iter().enumerate() {
        let Some(r) = r else { continue };
        assert_eq!(index(r.slot_tid), i, "record at the wrong index");
        assert_eq!(r.owner_tid, 0);
        for f in 0..r.run_pages {
            assert!(held.insert(r.run_base + f * PAGE_SIZE), "a frame held twice (I4)");
        }
        if r.state == StackSlotState::RetiredMapped {
            assert_eq!(r.run_pages, 1 + r.stack_pages);
            let (lo, _) = usable_range(r.slot_tid, r.stack_pages);
            for p in 0..r.stack_pages {
                mapped.insert(lo + p * PAGE_SIZE, r.run_base + (1 + p) * PAGE_SIZE);
            }
        }
    }
    for f in s.orphans.borrow().iter() {
        assert!(held.insert(*f), "an orphaned frame also held by a record");
    }
    assert_eq!(*s.frames.borrow(), held, "frames out == frames held by records or counted orphans (I1)");
    assert_eq!(*s.mapped.borrow(), mapped, "mapped pages == pages of mapped records (I2)");
    held.len() as u64
}

/// The reap: a mapped record goes through `unmap_reclaim` (one entry in the
/// reclaim-record table, refused when the table is full), every record is
/// reclaimed (its flush waits), then `destroy_space` clears the process's
/// entries. Returns the frames still out afterwards (counted orphans only).
fn reap_result(m: &Model) -> Result<u64, &'static str> {
    let s = &m.0;
    let records: Vec<ThreadStackRecord> = s.records.borrow_mut().iter_mut().filter_map(Option::take).collect();
    for r in records {
        if r.state == StackSlotState::RetiredMapped && !s.claim(&r) {
            return Err("reclaim record table full");
        }
        reclaim(s, r);
    }
    s.recs.borrow_mut().clear();
    assert_eq!(check(m), s.orphans.borrow().len() as u64);
    Ok(s.frames.borrow().len() as u64)
}

fn reap(m: &Model) -> u64 {
    reap_result(m).expect("the reap")
}

/// The record at the test slot.
fn record(m: &Model) -> Option<ThreadStackRecord> {
    m.0.records.borrow()[index(SLOT)]
}

/// (allocs, zeroes, maps, unmaps, shootdowns, frees).
fn touched(m: &Model) -> (u32, u32, u64, u64, u32, u32) {
    let s = &m.0;
    (s.allocs.get(), s.zeroes.get(), s.maps.get(), s.unmaps.get(), s.shootdowns.get(), s.frees.get())
}

/// The group of the caller is back to its owner alone (the reservation
/// rolled back) and unsealed.
fn rolled_back(m: &Model) -> bool {
    let table = m.0.table.borrow();
    let g = table.as_ref().unwrap().group(MAIN.pid, MAIN.pid_generation).expect("group");
    g.occupied() == 1 && !g.sealed()
}

// ---- Tests ------------------------------------------------------------------

/// [REAL glue / MODEL hooks -> GUARD: test_e5a_live_hooks_and_thread_stack_shootdown_before_free_guard]
/// A fresh stack is allocated, zeroed and mapped outside every guard and
/// handed to the process as `RetiredMapped` in G2 (no third guard, no
/// shootdown); the next spawn of the same size reuses it (Branch A: zeroed
/// again, nothing allocated or mapped); a spawn of another size gives it
/// back first (Branch B: one shootdown, every frame freed once) and maps a
/// fresh one. I1..I6 hold after every call; the reap leaves no frame out.
#[test]
fn test_e5a_dry_run_alloc_zero_map_and_g2_retired_handoff_accounting() {
    let mut m = model();
    // Fresh (Branch C), handed back in G2.
    assert_eq!(spawn(&mut m, SMALL), Done::Refused(Fault::Exhausted));
    assert_eq!(touched(&m), (1, 1, 2, 0, 0, 0));
    assert_eq!(m.0.locks.get(), 3, "G0, G1, G2: no third guard");
    assert_eq!(check(&m), 3);
    let first = record(&m).expect("handed back");
    assert_eq!((first.state, first.stack_pages, first.run_pages), (StackSlotState::RetiredMapped, 2, 3));
    assert!(rolled_back(&m));
    let handoff = 1;
    // Branch A: same size, reused.
    assert_eq!(spawn(&mut m, SMALL), Done::Refused(Fault::Exhausted));
    assert_eq!(touched(&m), (1, 2, 2, 0, 0, 0));
    assert_eq!(record(&m), Some(first), "the same stack, back once");
    assert_eq!(check(&m), 3);
    let reused = 1;
    // Branch B: another size; the old stack is reclaimed, then a fresh one.
    assert_eq!(spawn_value(&mut m, LARGE), u64::MAX);
    assert_eq!(touched(&m), (2, 3, 18, 2, 1, 1));
    let second = record(&m).expect("handed back");
    assert_eq!((second.stack_pages, second.run_pages), (16, 17));
    assert_ne!(second.run_base, first.run_base);
    assert_eq!(check(&m), 17);
    let reclaimed = 1;
    assert_eq!((m.0.takes.get(), m.0.puts.get(), m.0.reclaims.get()), (3, 3, 1));
    assert_eq!(m.0.locks.get(), 9);
    assert!(rolled_back(&m));
    let out = reap(&m);
    println!("STAGEE5A_DRY fresh=2 handoff={handoff} reused={reused} reclaimed={reclaimed} g3=0 shootdowns=1 frames_out={out}");
}

/// [REAL glue / MODEL hooks -> GUARD: test_e5a_live_hooks_and_thread_stack_shootdown_before_free_guard]
/// F1: no frames. Nothing is zeroed, mapped, shot down or freed; nothing is
/// handed back; the reservation rolls back, Exhausted.
#[test]
fn test_e5a_f1_pmm_oom_zero_maps_zero_shootdowns() {
    let mut m = model();
    m.0.oom.set(true);
    assert_eq!(spawn(&mut m, SMALL), Done::Refused(Fault::Exhausted));
    assert_eq!(touched(&m), (0, 0, 0, 0, 0, 0));
    assert_eq!(record(&m), None);
    assert_eq!((m.0.takes.get(), m.0.puts.get()), (1, 0));
    assert_eq!(check(&m), 0);
    assert!(rolled_back(&m));
    assert_eq!(spawn_value(&mut m, SMALL), u64::MAX);
    let out = reap(&m);
    println!("STAGEE5A_F1 f1=1 maps=0 shootdowns=0 puts=0 frames_out={out}");
}

/// [REAL glue / MODEL hooks -> GUARD: test_e5a_live_hooks_and_thread_stack_shootdown_before_free_guard]
/// F2, all four triggers, every shootdown complete: the slot already mapped
/// (k = 0), the first map refused (k = 0), the sixth map refused (k = 5),
/// the guard found mapped after all 16 (k = 16). With k = 0 the run is
/// freed at once (no shootdown); with k > 0 the k pages are unmapped and
/// shot down before the run is freed. Nothing is handed back.
#[test]
fn test_e5a_f2_all_four_triggers_accounting() {
    let mut m = model();
    let (mut k0, mut kgt0) = (0, 0);
    for (k, allocs, maps, unmaps, shootdowns, frees) in
        [(0u64, 1, 0, 0, 0, 1), (0, 2, 0, 0, 0, 2), (5, 3, 5, 5, 1, 3), (16, 4, 21, 21, 2, 4)] {
        m.0.map_refuse.set(Some(k));
        assert_eq!(spawn(&mut m, LARGE), Done::Refused(Fault::Exhausted));
        assert_eq!(touched(&m), (allocs, allocs, maps, unmaps, shootdowns, frees), "k={k}");
        assert_eq!(record(&m), None);
        assert_eq!(check(&m), 0);
        assert!(rolled_back(&m));
        if k == 0 { k0 += 1 } else { kgt0 += 1 }
    }
    assert_eq!(m.0.puts.get(), 0);
    let out = reap(&m);
    println!("STAGEE5A_F2 f2_k0={k0} f2_kgt0={kgt0} shootdowns=2 puts=0 frames_out={out}");
}

/// [REAL glue / MODEL hooks -> GUARD: test_e5a_live_hooks_and_thread_stack_shootdown_before_free_guard]
/// A-NEW-MUST-2: F2 with k > 0 whose shootdown is busy or incomplete. Only
/// the never-mapped tail is freed; the guard frame and the k unmapped frames
/// are handed to the process as `RetiredUnmappedPendingFlush` in the same G2,
/// while the reservation still owns the slot (no third guard).
#[test]
fn test_e5a_f2_shootdown_busy_and_incomplete_retains_in_g2_no_g3() {
    let mut pending = 0;
    for (case, k) in [("busy", 5u64), ("incomplete", 16)] {
        let mut m = model();
        m.0.shootdown_busy.set(true);
        m.0.map_refuse.set(Some(k));
        assert_eq!(spawn(&mut m, LARGE), Done::Refused(Fault::Exhausted), "{case}");
        assert_eq!(m.0.locks.get(), 3, "no third guard");
        let r = record(&m).expect("pending record handed back in G2");
        assert_eq!((r.state, r.stack_pages, r.run_pages), (StackSlotState::RetiredUnmappedPendingFlush, 16, 1 + k));
        assert_eq!(touched(&m), (1, 1, k, k, 1, u32::from(k < 16)));
        assert_eq!(check(&m), 1 + k);
        assert!(rolled_back(&m));
        pending += 1;
        // The reap frees the owed frames after its own flush.
        assert_eq!(reap(&m), 0);
    }
    println!("STAGEE5A_F2_BUSY f2_busy={pending} pending={pending} tail_freed=1 g3=0 frames_out=0");
}

/// [REAL glue / MODEL hooks -> GUARD: test_e5a_live_hooks_and_thread_stack_shootdown_before_free_guard]
/// A-NEW-MUST-3 + A-SHOULD-2: `take` runs under G1 and `put` under G2 (the
/// model asserts the guard). Branch B refused (busy): nothing is allocated,
/// the record goes back exactly once, Unavailable. Branch B on a pending
/// record that now flushes: freed, then a fresh stack. A `Live` record at
/// the free slot: counted, refused Unavailable, nothing touched, the record
/// left as it was.
#[test]
fn test_e5a_retired_stack_reuse_and_reclaim_busy_refusal() {
    let mut m = model();
    // A pending record from a busy F2.
    m.0.shootdown_busy.set(true);
    m.0.map_refuse.set(Some(5));
    assert_eq!(spawn(&mut m, LARGE), Done::Refused(Fault::Exhausted));
    m.0.shootdown_busy.set(false);
    let pending = record(&m).unwrap();
    // Branch B refused: reinstalled once, nothing allocated.
    m.0.reclaim_busy.set(true);
    let before = touched(&m);
    assert_eq!(spawn(&mut m, LARGE), Done::Refused(Fault::Unavailable));
    assert_eq!(touched(&m), before, "a refused reclaim allocates and maps nothing");
    assert_eq!(record(&m), Some(pending), "the record goes back unchanged");
    assert_eq!(check(&m), 6);
    assert!(rolled_back(&m));
    let (busy, reinstalled) = (1, 1);
    // Branch B succeeds: the owed frames are freed after a shootdown, then a
    // fresh stack is mapped and handed back.
    m.0.reclaim_busy.set(false);
    assert_eq!(spawn(&mut m, LARGE), Done::Refused(Fault::Exhausted));
    let fresh = record(&m).unwrap();
    assert_eq!((fresh.state, fresh.run_pages), (StackSlotState::RetiredMapped, 17));
    assert_eq!(check(&m), 17);
    let reclaimed = 1;
    assert_eq!((m.0.takes.get(), m.0.puts.get(), m.0.reclaims.get()), (3, 3, 2));
    // A live record at the slot the group holds free.
    let live = ThreadStackRecord { state: StackSlotState::Live, owner_tid: 12, ..fresh };
    m.0.records.borrow_mut()[index(SLOT)] = Some(live);
    let before = touched(&m);
    assert_eq!(spawn_value(&mut m, LARGE), u64::MAX);
    assert_eq!(spawn(&mut m, LARGE), Done::Refused(Fault::Unavailable));
    assert_eq!(touched(&m), before, "nothing touched on the invariant");
    assert_eq!(record(&m), Some(live), "the live record is left as it was");
    assert_eq!(m.0.invariants.get(), 2);
    assert!(rolled_back(&m));
    assert!(!m.0.held.get() && m.0.pins_live.get() == 0);
    m.0.records.borrow_mut()[index(SLOT)] = Some(fresh);
    let out = reap(&m);
    println!("STAGEE5A_RETIRED take_g1={} put_g2={} reclaim_busy={busy} reinstalled={reinstalled} reclaimed={reclaimed} live_invariant={} live_untouched=1 frames_out={out}",
             m.0.takes.get(), m.0.puts.get(), m.0.invariants.get());
}

/// [REAL glue / MODEL hooks -> GUARD: test_e5a_live_hooks_and_thread_stack_shootdown_before_free_guard]
/// Every refusal before Phase 1.5 touches no frame, no mapping, no record:
/// bad lengths (3), non-zero reserved registers (3), bad pointers (2), the
/// text or the descriptor page not walkable (2), no pin (1), a failed copy
/// (1), an unknown caller (1), no CPU policy (1).
#[test]
fn test_e5a_all_pre_phase15_refusals_touch_zero_memory() {
    let (mut refusals, mut zero_touch) = (0, 0);
    let mut cases: Vec<(&str, Box<dyn Fn(&Model) -> Call>, Done)> = Vec::new();
    for len in [0u64, 48, 57] {
        cases.push(("length", Box::new(move |_: &Model| { let mut c = packet(SMALL).at(IN); c.args[1] = len; c }), Done::Refused(Fault::Invalid)));
    }
    for k in 2..5usize {
        cases.push(("register", Box::new(move |_: &Model| { let mut c = packet(SMALL).at(IN); c.args[k] = 1; c }), Done::Refused(Fault::Invalid)));
    }
    for ptr in [0u64, IN + 4] {
        cases.push(("pointer", Box::new(move |_: &Model| packet(SMALL).at(ptr)), Done::Refused(Fault::Invalid)));
    }
    for page in [TEXT, IN] {
        cases.push(("walk", Box::new(move |m: &Model| { m.0.space.borrow_mut().retain(|(b, _)| *b != page); packet(SMALL).at(IN) }),
                    Done::Refused(Fault::Denied)));
    }
    cases.push(("pin", Box::new(|m: &Model| { m.0.pinnable.set(false); packet(SMALL).at(IN) }), Done::Refused(Fault::Denied)));
    cases.push(("copy", Box::new(|m: &Model| { m.0.memory.borrow_mut().clear(); packet(SMALL).at(IN) }), Done::Refused(Fault::Denied)));
    cases.push(("caller", Box::new(|m: &Model| { m.0.identity.set(None); packet(SMALL).at(IN) }), Done::Refused(Fault::Stale)));
    cases.push(("policy", Box::new(|m: &Model| { m.0.no_cpu.set(true); packet(SMALL).at(IN) }), Done::Refused(Fault::Unavailable)));
    for (name, make, want) in &cases {
        let mut m = model();
        let c = make(&m);
        if !m.0.memory.borrow().is_empty() {
            m.0.memory.borrow_mut()[..56].copy_from_slice(packet(SMALL).bytes());
        }
        assert_eq!(run(&mut m, &frame(c)), *want, "{name}");
        refusals += 1;
        assert_eq!(touched(&m), (0, 0, 0, 0, 0, 0), "{name}");
        assert_eq!((m.0.takes.get(), m.0.puts.get(), m.0.reclaims.get()), (0, 0, 0), "{name}");
        assert_eq!(check(&m), 0);
        zero_touch += 1;
    }
    let _ = sdk::SPAWN;
    println!("STAGEE5A_PRE15 pre15_refusals={refusals} zero_touch={zero_touch}");
}

/// The seven `Live` stack hooks, exactly.
/// [REAL glue / MODEL hooks -> GUARD: test_e5a_live_hooks_and_thread_stack_shootdown_before_free_guard]
/// Review 1 MUST-1. 72 spawns, each of another size than the one before, so
/// each one after the first reclaims the mapped stack the last one handed
/// back (Branch B). The spawn-time reclaim takes no entry in the reap's
/// 64-entry reclaim-record table, so the table stays empty however long the
/// loop runs, and the reap afterwards still succeeds. A busy shootdown turns
/// the mapped record into a pending-flush one holding the whole run, and the
/// next spawn finishes it. Control: the r1 path (through the table) fills it
/// at the 64th reclaim and the reap fails, so the model sees the bug.
/// r3: spawn-time and reap-time table use are measured apart. The spawns
/// take 0 entries; the reap takes exactly 1 (the one mapped record left,
/// through `unmap_reclaim`) and clears it at the end (`destroy_space`).
#[test]
fn test_e5a_spawn_reclaim_keeps_reclaim_table_bounded_and_reap_succeeds() {
    const SPAWNS: u64 = 72;
    let pages_of = |i: u64| 1 + i % 16;
    let mut m = model();
    for i in 0..SPAWNS {
        assert_eq!(spawn(&mut m, pages_of(i) * PAGE_SIZE), Done::Refused(Fault::Exhausted), "spawn {i}");
        let r = record(&m).expect("handed back");
        assert_eq!((r.state, r.stack_pages), (StackSlotState::RetiredMapped, pages_of(i)));
        assert_eq!(check(&m), 1 + pages_of(i));
        assert!(rolled_back(&m));
    }
    assert_eq!(m.0.reclaims.get() as u64, SPAWNS - 1, "every spawn after the first reclaimed the last stack");
    assert_eq!(m.0.recs_max.get(), 0, "no reclaim-record table entry from a spawn");
    // A busy shootdown at a Branch B: unmapped, kept whole as pending-flush.
    let before = record(&m).unwrap();
    m.0.shootdown_busy.set(true);
    assert_eq!(spawn(&mut m, pages_of(SPAWNS) * PAGE_SIZE), Done::Refused(Fault::Unavailable));
    m.0.shootdown_busy.set(false);
    let pending = record(&m).unwrap();
    assert_eq!(pending, ThreadStackRecord { state: StackSlotState::RetiredUnmappedPendingFlush, ..before });
    assert_eq!(check(&m), before.run_pages, "the whole run stays accounted for");
    assert!(m.0.mapped.borrow().is_empty());
    assert_eq!(spawn(&mut m, pages_of(SPAWNS) * PAGE_SIZE), Done::Refused(Fault::Exhausted));
    assert_eq!(record(&m).unwrap().state, StackSlotState::RetiredMapped);
    assert_eq!(m.0.recs_max.get(), 0);
    let spawn_claims = m.0.claims.get();
    let spawn_table_max = m.0.recs_max.get();
    assert_eq!((spawn_claims, spawn_table_max), (0, 0), "the spawns take no reclaim-record table entry");
    let mapped_at_reap = m.0.records.borrow().iter().flatten().filter(|r| r.state == StackSlotState::RetiredMapped).count();
    assert_eq!(mapped_at_reap, 1);
    let out = reap_result(&m).expect("the reap still succeeds");
    assert_eq!(out, 0);
    let reap_entries = m.0.claims.get() - spawn_claims;
    assert_eq!(reap_entries, 1, "the reap takes one entry per mapped record");
    let table_after_reap = m.0.recs.borrow().len();
    assert_eq!(table_after_reap, 0, "destroy_space clears the reap's entries");
    // Control: the r1 spawn path through the table.
    let mut c = model();
    c.0.table_path.set(true);
    let mut refused_at = None;
    for i in 0..SPAWNS {
        let done = spawn(&mut c, pages_of(i) * PAGE_SIZE);
        if done == Done::Refused(Fault::Unavailable) && refused_at.is_none() {
            refused_at = Some(i);
        }
        check(&c);
    }
    assert_eq!(refused_at, Some(RECLAIM_RECS as u64 + 1), "the 65th spawn finds the table full");
    assert_eq!(reap_result(&c), Err("reclaim record table full"));
    println!("STAGEE5A_RECLAIM_TABLE spawns={SPAWNS} branch_b={} spawn_table_max={spawn_table_max} reap_entries={reap_entries} table_after_reap={table_after_reap} table_cap={RECLAIM_RECS} busy_pending=1 reap_ok=1 frames_out={out} r1_control_full_at={}",
             SPAWNS - 1, refused_at.unwrap());
}

/// [REAL glue / MODEL hooks -> GUARD: test_e5a_glue_single_noframe_commit_guard]
/// Review 1 SHOULD-1. A hand-back refused in G2 is never dropped: the spawn
/// is refused Stale, and after G2 (no guard, the pin held) the stack is
/// reclaimed and its frames freed (a fresh stack and a reused one), or, when
/// that reclaim is refused too, its frames are counted as kept out of use.
/// Frames out always equal the frames records hold plus those counted.
#[test]
fn test_e5a_refused_handback_is_released_or_counted_never_leaked() {
    // A fresh stack (Branch C) whose hand-back is refused.
    let mut m = model();
    m.0.put_refuse.set(true);
    assert_eq!(spawn(&mut m, SMALL), Done::Refused(Fault::Stale));
    assert_eq!(spawn_value(&mut m, SMALL), u64::MAX);
    assert_eq!((m.0.put_refused.get(), m.0.released.get(), m.0.orphaned.get()), (2, 2, 0));
    assert_eq!(record(&m), None);
    assert_eq!(check(&m), 0, "both stacks freed");
    assert!(m.0.mapped.borrow().is_empty());
    assert!(rolled_back(&m));
    // A reused stack (Branch A) whose hand-back is refused.
    m.0.put_refuse.set(false);
    assert_eq!(spawn(&mut m, LARGE), Done::Refused(Fault::Exhausted));
    assert_eq!(check(&m), 17);
    m.0.put_refuse.set(true);
    let allocs = m.0.allocs.get();
    assert_eq!(spawn(&mut m, LARGE), Done::Refused(Fault::Stale));
    assert_eq!(m.0.allocs.get(), allocs, "reused, not allocated");
    assert_eq!((record(&m), check(&m)), (None, 0));
    assert_eq!(m.0.released.get(), 3);
    // Its release refused too (a busy shootdown): the frames are counted.
    m.0.shootdown_busy.set(true);
    assert_eq!(spawn(&mut m, SMALL), Done::Refused(Fault::Stale));
    m.0.shootdown_busy.set(false);
    assert_eq!(m.0.orphaned.get(), 1);
    assert_eq!(m.0.orphans.borrow().len(), 3, "the whole run of the orphan is counted");
    assert_eq!(check(&m), 3, "frames out are exactly the counted ones");
    assert!(m.0.mapped.borrow().is_empty(), "the orphan was unmapped");
    assert!(rolled_back(&m));
    assert!(!m.0.held.get() && m.0.pins_live.get() == 0);
    let out = reap(&m);
    assert_eq!(out, 3);
    println!("STAGEE5A_HANDBACK refused={} released={} kept_counted={} kept_frames={out} fault=stale leaked=0",
             m.0.put_refused.get(), m.0.released.get(), m.0.orphaned.get());
}

/// [REAL glue / MODEL hooks -> GUARD: test_e5a_live_hooks_and_thread_stack_shootdown_before_free_guard]
/// Review 2 SHOULD-2. The `stuck` arm of `unmap_and_free`: the guard check
/// fails after every page was mapped (k = pages) and the undo cannot unmap.
/// Nothing is shot down or freed; the whole run comes back as a mapped
/// record and is handed back in G2, Exhausted. In E5a (dry run) the next
/// spawn of that size reuses it (Branch A; binding for E5b: such a record is
/// never reused for a live child), one of another size reclaims it (Branch
/// B), and the reap leaves no frame out.
#[test]
fn test_e5a_f2_unmap_stuck_keeps_the_whole_run_accounted() {
    let mut m = model();
    m.0.map_refuse.set(Some(16));
    m.0.unmap_stuck.set(true);
    assert_eq!(spawn(&mut m, LARGE), Done::Refused(Fault::Exhausted));
    let stuck = record(&m).expect("handed back");
    assert_eq!((stuck.state, stuck.stack_pages, stuck.run_pages), (StackSlotState::RetiredMapped, 16, 17));
    assert_eq!(touched(&m), (1, 1, 16, 0, 0, 0), "no unmap, no shootdown, no free");
    assert_eq!(check(&m), 17);
    assert!(rolled_back(&m));
    assert_eq!(spawn(&mut m, LARGE), Done::Refused(Fault::Exhausted));
    assert_eq!(record(&m), Some(stuck), "dry run: reused (E5b must not do this for a live child)");
    assert_eq!(spawn(&mut m, SMALL), Done::Refused(Fault::Exhausted));
    assert_eq!(record(&m).unwrap().stack_pages, 2);
    assert_eq!(check(&m), 3);
    let out = reap(&m);
    println!("STAGEE5A_F2_STUCK stuck=1 kept_pages=17 shootdowns=0 frees=0 reused_dry=1 reclaimed=1 frames_out={out}");
}

const LIVE_HOOKS: [&str; 8] = [
    "        fn take_retired_stack(guard: &mut SchedGuard, pid: u16, slot_tid: u16) -> TakeRetired {\n            proc::take_retired_stack_locked(guard, pid, slot_tid)\n        }\n",
    "        fn put_retired_stack(guard: &mut SchedGuard, pid: u16, slot_tid: u16, record: ThreadStackRecord, fresh: bool) -> bool {\n            proc::put_retired_stack_locked(guard, pid, slot_tid, record, fresh)\n        }\n",
    "        fn alloc_stack_frames(&mut self, pages: u64) -> Option<u64> {\n            ThreadStack::allocate(pages)\n        }\n",
    "        fn zero_stack_frames(&mut self, run_base: u64, pages: u64) {\n            ThreadStack::zero_frames(run_base, pages)\n        }\n",
    "        fn map_stack_pages(&mut self, pin: &AspacePin, slot_tid: u16, run_base: u64, pages: u64) -> Result<(), u64> {\n            ThreadStack::map_pages(pin.pml4(), slot_tid, run_base, pages)\n        }\n",
    "        fn unmap_and_free_stack(&mut self, pin: &AspacePin, pid: u16, slot_tid: u16, run_base: u64, pages: u64,\n                                mapped: u64) -> Option<ThreadStackRecord> {\n            ThreadStack::unmap_and_free(pid, pin.pml4(), slot_tid, run_base, pages, mapped)\n        }\n",
    "        fn reclaim_retired_stack(&mut self, pin: &AspacePin, pid: u16, record: ThreadStackRecord)\n            -> Result<(), ThreadStackRecord> {\n            ThreadStack::reclaim_retired(pid, pin.pml4(), record)\n        }\n",
    "        fn release_orphan_stack(&mut self, pin: Option<&AspacePin>, pid: u16, record: ThreadStackRecord) -> bool {\n            ThreadStack::release_orphan(pid, pin.map(|p| p.pml4()), record)\n        }\n",
];

const PHASE15_HOOKS: [&str; 5] =
    ["alloc_stack_frames(", "zero_stack_frames(", "map_stack_pages(", "unmap_and_free_stack(", "reclaim_retired_stack("];

/// [GUARD] B-MUST-3 + A-NEW-MUST-3 + B-SHOULD-2. The eight `Live` stack hooks
/// forward exactly to `proc` (the two guard-held ones) and to
/// `mm::stack::ThreadStack` (the five Phase 1.5 ones). In `run`, `take` is
/// inside G1, `put` inside G2, and Phase 1.5 (`prepare_stack`) between them
/// with no guard; `prepare_stack` takes no guard. In `ThreadStack`, every
/// page-table write is under `vmm.pt`, a freed frame that was mapped is freed
/// only after a completed shootdown, and the non-complete arm keeps the
/// frames in a pending-flush record. r2: no `unmap_reclaim` in stack.rs (the
/// reap is its only caller), and a refused hand-back is released after G2.
/// `shootdown_rt::unmap_original_leaves` removes leaves under `vmm.pt`.
#[test]
fn test_e5a_live_hooks_and_thread_stack_shootdown_before_free_guard() {
    let glue = code_only(GLUE);
    let live = between(&glue, "#[cfg(target_os = \"uefi\")]\npub(crate) mod live {", "\n}\n");
    for hook in LIVE_HOOKS {
        once(live, hook);
    }
    once(live, "    use super::TakeRetired;\n    use crate::mm::stack::ThreadStack;\n");
    for name in PHASE15_HOOKS {
        // The trait, `prepare_stack` (one call each; Branches A and C both
        // zero) and `Live`.
        let calls = if name == "zero_stack_frames(" { 2 } else { 1 };
        assert_eq!(glue.matches(name).count(), 2 + calls, "`{name}`");
    }
    // Stage E6a: G2 also hands back the evicted records Phase 1.5 did not
    // reclaim (`put_retired_stack(` 3 -> 4).
    for (name, count) in [("take_retired_stack(", 3), ("put_retired_stack(", 4), ("release_orphan_stack(", 3)] {
        assert_eq!(glue.matches(name).count(), count, "`{name}`: trait, run, Live");
    }
    let run = between(&glue, "pub fn run<K: Kernel>", "\npub fn call<");
    let g1 = once(run, "let mut g1 = k.lock();");
    let take = once(run, "K::take_retired_stack(&mut g1, who.pid, slot_tid)");
    let g1_end = once(run, "drop(g1);");
    let arm_at = once(run, "Route::Commit(reservation) => {");
    assert!(g1 < take && take < g1_end && g1_end < arm_at, "take in G1");
    // The commit arm: Phase 1.5 with no guard, then the commit and (any
    // refusal) the hand-back in G2, then (r2) a refused hand-back released
    // with no guard, before the pin goes. Stage E5b re-pin: the commit is
    // `Mapped` after the G2 checks, and the hand-back follows it.
    let arm = between(run, "Route::Commit(reservation) => {", "Route::ProcessExit(code) => {");
    in_order(arm, &[
        "prepare_stack(k, p, who.pid, plan.slot_tid, plan.start.pages, plan.retired, &mut evict)",
        "let mut g2 = k.lock();",
        ".commit(who.pid, reservation, allocation)",
        "if K::put_retired_stack(&mut g2, who.pid, plan.slot_tid, record, stack.fresh()) { None } else { Some(record) }",
        "(None, Some(_), _, _, _) => Done::Refused(Fault::Stale),",
        "drop(g2);",
        "for record in evict.into_iter().chain(core::iter::once(orphan)).flatten() {\n                k.release_orphan_stack(pin.as_ref(), who.pid, record);\n            }",
        "drop(pin);\n            done",
    ]);
    let prepare = between(&glue, "fn prepare_stack<K: Kernel>(", "\n}\n");
    for banned in ["k.lock()", "K::threads", "drop(", "take_retired_stack", "put_retired_stack"] {
        assert!(!prepare.contains(banned), "Phase 1.5 must not touch `{banned}`");
    }
    for name in PHASE15_HOOKS {
        let calls = if name == "zero_stack_frames(" { 2 } else { 1 };
        assert_eq!(prepare.matches(name).count(), calls, "`{name}` in Phase 1.5");
        assert!(!run.contains(name), "`{name}` only in prepare_stack");
    }
    // ThreadStack (comments removed).
    let stack = code_only(STACK);
    let map = between(&stack, "    pub fn map_pages(pml4: u64, slot_tid: u16, run_base: u64, pages: u64) -> Result<(), u64> {", "\n    }\n");
    in_order(map, &["let _pt = vmm::lock_pt();", "if vmm::walk(pml4, va).is_some() {\n                return Err(0);",
                    "if vmm::map_page(pml4, lo + i * mm::PAGE_SIZE, pa, flags::USER_RW).is_err() {\n                return Err(i);",
                    "if guard_state(pml4, Range::new(lo, pages)) != GuardState::Unmapped {\n            return Err(pages);"]);
    let unmap = between(&stack, "    pub fn unmap_and_free(pid: u16, pml4: u64, slot_tid: u16, run_base: u64, pages: u64, mapped: u64)", "\n    }\n");
    in_order(unmap, &[
        "let _pt = vmm::lock_pt();",
        "stuck |= vmm::unmap_page(pml4, lo + i * mm::PAGE_SIZE).is_err();",
        "if stuck {\n            return Some(crate::thread_proc::ThreadStackRecord {\n                owner_tid: NOT_REUSABLE,\n                ..record(crate::thread_proc::StackSlotState::RetiredMapped, USER_GUARD_PAGES + pages)\n            });",
        "if mapped == 0 {\n            free_run(run_base, USER_GUARD_PAGES + pages);\n            return None;",
        "Some(r) => crate::mm::shootdown_rt::shootdown(pid, crate::mm::shootdown::Op::Unmap, r),",
        "if outcome.is_complete() {\n            free_run(run_base, USER_GUARD_PAGES + pages);\n            None\n        } else {",
        "free_run(run_base + owed * mm::PAGE_SIZE, pages - mapped);",
        "Some(record(crate::thread_proc::StackSlotState::RetiredUnmappedPendingFlush, owed))",
    ]);
    assert_eq!(unmap.matches("free_run(").count(), 3);
    assert_eq!(unmap.matches("vmm::lock_pt()").count(), 1);
    // r2 (review 1 MUST-1): the spawn-time reclaim checks, unmaps under
    // vmm.pt, shoots down and frees itself; no `unmap_reclaim` (whose
    // record-table entry only `destroy_space` clears) anywhere in stack.rs.
    let reclaim = between(&stack, "    pub fn reclaim_retired(pid: u16, pml4: u64, record: crate::thread_proc::ThreadStackRecord)", "\n    }\n");
    in_order(reclaim, &[
        "if record.run_pages != USER_GUARD_PAGES + record.stack_pages {\n                    return Err(record);",
        "let _pt = vmm::lock_pt();",
        "Some(m) if (m.phys & !(mm::PAGE_SIZE - 1)) == pa => {}\n                            _ => return Err(not_reusable(record)),",
        "stuck |= vmm::unmap_page(pml4, lo + i * mm::PAGE_SIZE).is_err();",
        "if stuck {\n                    return Err(not_reusable(record));",
        "state: StackSlotState::RetiredUnmappedPendingFlush,\n                    ..record",
        "Some(r) => crate::mm::shootdown_rt::shootdown(pid, crate::mm::shootdown::Op::Unmap, r).is_complete(),\n                    None => false,",
        "if complete {\n                    free_run(record.run_base, record.run_pages);\n                    Ok(())\n                } else {\n                    Err(pending)",
        "Some(r) => crate::mm::shootdown_rt::shootdown(pid, crate::mm::shootdown::Op::Unmap, r).is_complete(),\n                    None => mapped == 0,",
        "if complete {\n                    free_run(record.run_base, record.run_pages);\n                    Ok(())\n                } else {\n                    Err(record)",
        "StackSlotState::Live => Err(record),",
    ]);
    assert_eq!(reclaim.matches("free_run(").count(), 2);
    assert_eq!(reclaim.matches("vmm::lock_pt()").count(), 1);
    assert_eq!(stack.matches("unmap_reclaim").count(), 0, "no reclaim-record table entry from a spawn");
    assert_eq!(code_only(PROC).matches("shootdown_rt::unmap_reclaim(").count(), 1, "the reap only");
    let orphan = between(&stack, "    pub fn release_orphan(pid: u16, pml4: Option<u64>, record: crate::thread_proc::ThreadStackRecord) -> bool {", "\n    }\n");
    in_order(orphan, &["let reclaimed = match pml4 {", "Some(pml4) => Self::reclaim_retired(pid, pml4, record),", "None => Err(record),",
                       "Ok(()) => true,", "ORPHANED_STACK_FRAMES.fetch_add(still.run_pages, core::sync::atomic::Ordering::SeqCst);",
                       "crate::kprintln!(", "false"]);
    assert!(!orphan.contains("free_run(") && !orphan.contains("vmm::"), "an orphan is freed only through reclaim_retired");
    let alloc = between(&stack, "    pub fn allocate(pages: u64) -> Option<u64> {", "\n    }\n");
    once(alloc, "if pages == 0 || pages > crate::thread_model::MAX_THREAD_STACK_PAGES {");
    once(alloc, "mm::alloc_frame_range(USER_GUARD_PAGES + pages)");
    let free = between(&stack, "fn free_run(base: u64, pages: u64) {", "\n}\n");
    once(free, "if !mm::with(|fa| fa.free(base, pages)) {");
    assert!(!free.contains("lock"), "free_run takes no lock of its own");
    // The reclaim transaction removes leaves under vmm.pt.
    let rt = code_only(SHOOTDOWN_RT);
    let leaves = between(&rt, "fn unmap_original_leaves(", "\n}\n");
    in_order(leaves, &["let Some(pml4) = crate::proc::pml4_of(pid) else {", "let _pt = crate::mm::vmm::lock_pt();",
                       "for i in 0..pages {", "if crate::mm::vmm::unmap_page(pml4, va).is_err() {"]);
    assert_eq!(rt.matches("lock_pt()").count(), 1);
    println!("STAGEE5A_LIVE_HOOKS live_hooks={} take_in_g1=1 put_in_g2=1 phase15_outside_guards=1 shootdown_before_free=2 unmap_reclaim_lock_pt=1 spawn_unmap_reclaim=0 orphan_after_g2=1",
             LIVE_HOOKS.len());
}

/// [GUARD] The glue still names no frame allocator, no user stack type, no
/// page-table walk of its own and no r9 (Stage C), now that it drives the
/// child stack.
#[test]
fn test_e5a_glue_has_no_vmm_walk_or_banned_substrings_guard() {
    for banned in ["vmm::walk(", "pmm", "alloc_frame", "UserStack", ".r9"] {
        assert!(!GLUE.contains(banned), "the glue must not name `{banned}`");
    }
    let code = code_only(GLUE);
    for banned in ["vmm::map_page", "vmm::unmap_page", "shootdown", "lock_pt", "free_run(", "fa.free("] {
        assert!(!code.contains(banned), "no page-table write, shootdown or free in the glue: `{banned}`");
    }
    // The user copy, the leaf read and the `ThreadStack` import.
    assert_eq!(code.matches("crate::mm::").count(), 3);
    once(&code, "    use crate::mm::stack::ThreadStack;\n");
    assert_eq!(GLUE.matches("walk_user_page(").count(), 2);
    assert_eq!(GLUE.matches("vmm::read_entry").count(), 1);
    println!("STAGEE5A_BANNED vmm_walk=0 pmm=0 alloc_frame=0 user_stack=0 r9=0");
}

/// [GUARD] B-MUST-2. One `.commit(` in the glue (Stage E5b re-pin: its
/// allocation is chosen in G2, `NoFrame` named once, beside `Mapped` and
/// `MapFailed`; Stage C's guard is now
/// `test_glue_commits_mapped_only_after_checked_alloc`), and the
/// `Route::Commit` arm holds one guard, one release, and no `return`
/// inside the guard: `let (done, orphan) = { .. }; drop(g2);` then (r2)
/// an orphan released with no guard, `drop(pin); done`.
#[test]
fn test_e5a_glue_single_noframe_commit_guard() {
    once(GLUE, ".commit(");
    once(GLUE, ".commit(who.pid, reservation, allocation)");
    once(GLUE, "Allocation::NoFrame");
    assert_eq!(GLUE.matches("Allocation::").count(), 3);
    let code = code_only(GLUE);
    let run = between(&code, "pub fn run<K: Kernel>", "\npub fn call<");
    let arm = between(run, "Route::Commit(reservation) => {", "Route::ProcessExit(code) => {");
    assert_eq!(arm.matches("let mut g2 = k.lock();").count(), 1);
    assert_eq!(arm.matches("k.lock()").count(), 1);
    assert_eq!(arm.matches("drop(g2);").count(), 1);
    assert_eq!(arm.matches("drop(pin);").count(), 1);
    let inside = between(arm, "let mut g2 = k.lock();", "drop(g2);");
    assert!(!inside.contains("return"), "no early return inside G2");
    assert!(!inside.contains("Err(Fault::Invalid)"));
    in_order(arm, &["let stack = match (plan, pin.as_ref()) {", "let mut g2 = k.lock();", "let (done, orphan) = {",
                    "(done, orphan)\n            };\n            drop(g2);\n",
                    "            }\n            drop(pin);\n            done\n"]);
    let after = between(arm, "drop(g2);", "drop(pin);");
    assert_eq!(after.matches("k.release_orphan_stack(pin.as_ref(), who.pid, record);").count(), 1);
    assert!(!after.contains("k.lock()") && !after.contains("K::"), "the orphan is released with no guard");
    assert!(!arm.contains("return"), "no return anywhere in the commit arm");
    // E0: one `Err(Fault::Invalid)` and one `drop(g1);` in run.
    once(run, "Err(Fault::Invalid)");
    once(run, "drop(g1);");
    println!("STAGEE5A_G2_SHAPE commits=1 noframe=1 g2_locks=1 g2_drops=1 early_returns=0");
}

/// [GUARD + REAL predicate] E4a review SHOULD-1 (binding by E5a):
/// `shared_channel::map_into_cr3` (and `map_into`, which calls it) refuses
/// a span over the user stack guard or the thread-stack window, then a span
/// any page of which the table already maps, before a reference is taken or
/// a PTE written. The window test it uses is the real
/// `thread_model::overlaps_stack_window`, run here over every slot's guard
/// and usable range. The guest test that mapped over the kernel mirror moved
/// to a page above RAM.
#[test]
fn test_e5a_shm_map_into_refuses_stack_window_and_mapped_pages_guard() {
    let shm = code_only(SHM);
    let map = between(&shm, "pub unsafe fn map_into_cr3(region_id: RegionId, cr3: u64, vaddr: u64) -> Result<(), &'static str> {", "\n}\n");
    in_order(map, &[
        "let span = s.regions[i].frames.pages;",
        "if overlaps_user_stack_guard(vaddr, span) {\n            return Err(\"shared: vaddr overlaps user stack guard\");",
        "if crate::thread_model::overlaps_stack_window(vaddr, span) {\n            return Err(\"shared: vaddr overlaps thread stack window\");",
        "if slot_claimed(&s, cr3, vaddr, span) {\n            return Err(\"shared: target range already mapped\");",
        "for p in 0..span {\n            if vmm::walk(cr3, vaddr.saturating_add(p * PAGE_SIZE)).is_some() {\n                return Err(\"shared: target range already mapped in page table\");",
        "region.frames.add_ref();",
        "pt_map(cr3, v, p, flags::USER_RW)",
    ]);
    let into = between(&shm, "pub fn map_into(region_id: RegionId, pid: u16, vaddr: u64) -> Result<(), &'static str> {", "\n}\n");
    once(into, "unsafe { map_into_cr3(region_id, pin.pml4(), vaddr) }");
    assert_eq!(shm.matches("overlaps_stack_window(").count(), 2, "hinted map and map_into_cr3");
    assert_eq!(shm.matches("vmm::lock_pt()").count(), 4, "still only the four page-table helpers");
    // The real predicate over every slot (1..=31) and size class.
    let (lo, hi) = stack_window();
    let mut cases = 0;
    for slot in 1..=31u16 {
        for pages in [1u64, 16, 255] {
            let (g, _) = guard_range(slot, pages);
            let (u, top) = usable_range(slot, pages);
            assert!(overlaps_stack_window(g, 1) && overlaps_stack_window(u, pages) && overlaps_stack_window(top - PAGE_SIZE, 1));
            cases += 1;
        }
        assert!(slot_top(slot) <= hi && slot_top(slot) > lo);
    }
    let main_guard = hi - 256 * PAGE_SIZE;
    assert!(overlaps_stack_window(main_guard, 1));
    assert!(!overlaps_stack_window(lo - PAGE_SIZE, 1) && overlaps_stack_window(lo - PAGE_SIZE, 2) && !overlaps_stack_window(hi, 1));
    // The guest test's page, out of the mirror and the window.
    let mc = code_only(MULTICORE);
    once(&mc, "let v = 0x1_0010_0000u64;\n            let mapped = crate::mm::shared_channel::map_into(id, pid, v);");
    assert!(!mc.contains("0x00B0_0000"));
    assert!(!overlaps_stack_window(0x1_0010_0000, 1));
    println!("STAGEE5A_SHM_MAP window_refused=1 guard_refused=1 mapped_refused=1 map_into_wrapped=1 slot_cases={cases} guest_page_moved=1");
}

/// [GUARD] Carried from Stage E4b: a spawned-stack record leaves its process
/// only at a spawn (taken under G1, then given back under G2 or reclaimed
/// with its frames freed in Phase 1.5) or at the reap. In `proc.rs` the only
/// writes of `thread_stacks` are: the empty array of a new process slot
/// (`Proc::empty`, `spawn_profile`), the reap (`reap_checked` and its
/// `drop_stack_record`), `take_retired_stack_locked`,
/// `put_retired_stack_locked`, `finish_thread`'s state flip
/// (`Live` -> `RetiredMapped`, the record stays) and (Stage E5b)
/// `spawn_user_thread_locked`, which installs the `Live` record of a
/// spawned child. In the glue, a taken record ends as `Reused`,
/// `ReclaimFailed` (back unchanged) or reclaimed, and G2 hands back every
/// record Phase 1.5 holds unless the child was spawned on it.
#[test]
fn test_e5a_stack_records_leave_only_at_spawn_or_reap_guard() {
    let code = code_only(PROC);
    // Stage E5b: the spawn's `Live` record and the quota scan (15 -> 17;
    // `thread_stacks[` 5 -> 6). Stage E5b-r2: the spawn's empty-index check
    // (17 -> 18; `thread_stacks[` 6 -> 7). Stage E6a: the spawn's eviction,
    // `take_evict_stacks_locked` (18 -> 22; `thread_stacks[` 7 -> 9).
    assert_eq!(code.matches("thread_stacks").count(), 22);
    assert_eq!(code.matches("thread_stacks = ").count(), 2);
    assert_eq!(code.matches("thread_stacks[").count(), 9);
    assert_eq!(code.matches("thread_stacks.iter_mut()").count(), 1);
    for banned in ["thread_stacks.take", "mem::take(&mut p.thread_stacks", "mem::replace(&mut p.thread_stacks", "thread_stacks.fill("] {
        assert!(!code.contains(banned), "`{banned}`");
    }
    let body = |head: &str| between(&code, head, "\n}\n").to_string();
    let spawn = body("fn spawn_profile(\n");
    once(&spawn, "        p.thread_stacks = NO_THREAD_STACKS;\n");
    let reap = body("\nfn reap_checked(pid: u16, owner: Option<u64>) -> Option<i64> {");
    once(&reap, "            p.thread_stacks = NO_THREAD_STACKS;\n");
    assert_eq!(reap.matches("drop_stack_record(pid, generation, i);").count(), 2);
    assert_eq!(code.matches("drop_stack_record(").count(), 3, "defined once, called only by the reap");
    let dropped = body("fn drop_stack_record(pid: u16, generation: u32, i: usize) {");
    once(&dropped, "p.thread_stacks[i] = None;");
    let take = body("pub(crate) fn take_retired_stack_locked(sg: &mut SchedGuard, pid: u16, slot_tid: u16)");
    in_order(&take, &["Some(r) if r.state == rules::StackSlotState::Live => {", "TakeRetired::LiveInvariant",
                      "Some(r) => {\n            p.thread_stacks[i] = None;\n            TakeRetired::Record(r)"]);
    let put = body("pub(crate) fn put_retired_stack_locked(");
    in_order(&put, &["p.thread_stacks[i].is_none()", "record.state != rules::StackSlotState::Live", "p.thread_stacks[i] = Some(record);"]);
    let spawned = body("pub(crate) fn spawn_user_thread_locked(");
    in_order(&spawned, &["p.thread_stacks[i] = Some(rules::ThreadStackRecord {", "state: rules::StackSlotState::Live,",
                         "owner_tid: claimed,", "..record"]);
    let finish = body("\nfn finish_thread(tid: u16) {");
    once(&finish, "for r in p.thread_stacks.iter_mut().flatten() {");
    // Strict (review 2 NOTE-2): no indexed write and no whole-array write.
    assert!(!finish.contains("thread_stacks["), "finish_thread indexes no record");
    assert!(!finish.contains("thread_stacks ="), "finish_thread replaces no array");
    once(&code, "                    thread_stacks: NO_THREAD_STACKS,\n");
    // Callers: the glue hooks only.
    assert_eq!(code.matches("take_retired_stack_locked(").count(), 1);
    assert_eq!(code.matches("put_retired_stack_locked(").count(), 1);
    let glue = code_only(GLUE);
    assert_eq!(glue.matches("proc::take_retired_stack_locked(").count(), 1);
    assert_eq!(glue.matches("proc::put_retired_stack_locked(").count(), 1);
    // In the glue, a taken record is reused, reclaimed or handed back.
    let prepare = between(&glue, "fn prepare_stack<K: Kernel>(", "\n}\n");
    // Stage E6a: the evicted records and this slot's are reclaimed in one
    // loop; a refusal stops it with nothing allocated, and every record left
    // is handed back (`ReclaimFailed` when only this slot's is left).
    in_order(prepare, &["TakeRetired::LiveInvariant => return Stack::LiveInvariant,",
                        "k.zero_stack_frames(record.run_base, pages);\n            return Stack::Reused(record);",
                        "for item in evict.iter_mut().chain(core::iter::once(&mut slot_rec)) {",
                        "match k.reclaim_retired_stack(pin, pid, record) {",
                        "Err(still) => {\n                *item = Some(still);\n                failed = true;\n                break;",
                        "Some(still) if evict.iter().all(Option::is_none) => Stack::ReclaimFailed(still),",
                        "rest => Stack::EvictFailed(rest),"]);
    once(&glue, "Stack::ReclaimFailed(r) | Stack::EvictFailed(Some(r)) | Stack::MapFailed(Some(r)) | Stack::FreshMapped(r)\n            | Stack::Reused(r) => Some(r),");
    once(&glue, "let orphan = match (spawned, plan, stack.retired()) {");
    once(&glue, "(None, Some(plan), Some(record)) => {");
    once(&glue, "if K::put_retired_stack(&mut g2, who.pid, plan.slot_tid, record, stack.fresh()) { None } else { Some(record) }");
    once(&glue, "(Some(Plan { retired: TakeRetired::Record(record), .. }), None) => Stack::ReclaimFailed(record),");
    once(&glue, "if K::spawn_child(&mut g2, who.pid, tid, record, start, mask) {");
    println!("STAGEE5A_RECORDS writers=7 removals=spawn_take,reap drop_sites=2 resets=2 flips=1 glue_handback=1 handback_checked=1");
}

/// The six E4c2 teardown helpers, one pin each (E4c2 review 2 SHOULD-1):
/// (marker, item heads, sha256 of the raw items concatenated). An item runs
/// from its head line to its first closing brace in column 0, as the
/// teardown hashes do. Each pin prints its own marker line, so a later stage
/// that changes one helper re-pins exactly that line.
const HELPERS: [(&str, &[&str], &str); 6] = [
    ("STAGEE5A_PIN_KILL_THREAD_NOW", &["fn kill_thread_now_locked(t: &mut Thread, code: i64) -> Option<(u8, u64)> {"],
     "9c13bce4842b4e7c3efe24a3c50a5c9bcf6130a3cd0c2bc035e0e3741709f114"),
    // Stage E5b re-pin: each killed sibling is unbound from its group
    // (E4c2 review N1, `release_killed_member_locked`).
    ("STAGEE5A_PIN_END_SIBLINGS", &["fn end_siblings_locked(sg: &mut SchedGuard, pid: u16, tid: u16, code: i64) -> SiblingEnd {"],
     "2cf0bc0c1e8258c7d2d71159bc1de441a0cb4a309a66c2c0daae050b3fc5ddfb"),
    ("STAGEE5A_PIN_SIBLING_END", &["struct SiblingEnd {", "impl SiblingEnd {"],
     "b9bb0bd161335d944d6849a6cdbeb602ac6958ff1c212131d71d484c92b56183"),
    ("STAGEE5A_PIN_CLEAR_THREAD_SLOT", &["fn clear_thread_slot_locked(t: &mut Thread) {"],
     "cd0692e094e2565487ada7c238847cb79aea01f6565c0f18192d52e7f22ee528"),
    ("STAGEE5A_PIN_ALL_THREADS_DEAD", &["fn all_threads_dead_locked(sg: &mut SchedGuard, pid: u16) -> bool {"],
     "461bb414f9e5f73d48d4888be635902484fcc83ac1f3c2913de1275628c5ebc2"),
    ("STAGEE5A_PIN_DROP_STACK_RECORD", &["fn drop_stack_record(pid: u16, generation: u32, i: usize) {"],
     "42da87755a81070614f32eba3726e66c387b6c0808d845c7fd3165222cc410ae"),
];

/// The raw items of one pin, concatenated.
fn pinned_text(heads: &[&str]) -> String {
    heads.iter().map(|h| raw_item(PROC, h)).collect()
}

/// [GUARD] E4c2 review 2 SHOULD-1 (binding in E5a): the six E4c2 teardown
/// helpers are pinned by hash, one named marker each, so any edit fails
/// here. The six mutations the review found unpinned are applied to the real
/// text and each changes its pin. Plus the `proc.rs` module doc now gives
/// `ThreadFrame` as 160 bytes (the size its const assert pins;
/// `IrqTrapFrame` is the 168-byte one).
#[test]
fn test_e5a_e4c2_helpers_pinned_and_frame_doc_guard() {
    let mut pinned = 0;
    for (marker, heads, want) in HELPERS {
        let got = sha256_hex(pinned_text(heads).as_bytes());
        assert_eq!(got, want, "`{}` changed", heads[0]);
        println!("{marker} sha={got}");
        pinned += 1;
    }
    // (pin index, text in the helper, mutated text)
    let mutations: [(usize, &str, &str); 6] = [
        (0, "    t.kill_requested = false;\n    wq\n", "    wq\n"),
        (0, "        crate::ipc::port_release_waiter(was_blocked_on);\n", ""),
        (1, "        runq_take(sg, s);\n", ""),
        (3, "    t.cr3 = 0;\n", "    t.cr3 = 1;\n"),
        (3, "    t.present = false;\n", "    t.present = true;\n"),
        (4, "    !threads(sg).iter().skip(1).any(|t| rules::is_live_thread(t.present, t.pid == pid, t.state.is_dead()))\n", "    true\n"),
    ];
    let mut caught = 0;
    for (i, from, to) in mutations {
        let (_, heads, want) = HELPERS[i];
        let text = pinned_text(heads);
        assert_eq!(text.matches(from).count(), 1, "mutation site `{from}`");
        assert_ne!(sha256_hex(text.replacen(from, to, 1).as_bytes()), want, "mutation not caught: `{from}`");
        caught += 1;
    }
    once(PROC, "//! (`rip`, `cs`, `rflags`, `user_rsp`, `ss`). It is 160 bytes — the IRQ\n");
    assert!(!PROC.contains("It is 168 bytes"));
    once(PROC, "        core::mem::size_of::<ThreadFrame>() == 160,\n");
    println!("STAGEE5A_E4C2_HELPERS pinned={pinned} mutations_caught={caught} frame_doc=160");
}
