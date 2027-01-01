//! Host checks for Stage E0: the page walk behind syscalls 43-46 checks
//! every level, and an accepted set-TLS (46) reaches the FS-base install.
//!
//! `walk_user_page` is the real walk from `kernel/src/thread_kernel.rs`; in
//! the kernel `live::Live::leaf` runs it over `mm::vmm::read_entry`. Here it
//! runs over a model of physical page tables. The glue (`run`, `call`), the
//! adapter and the group lifecycle are the real ones; the kernel below is a
//! model that fails the test if the scheduler lock is taken twice, if user
//! memory is copied or a pin is dropped under it, if a page is walked outside
//! it, or if the FS base is installed outside it.
use groups::syscall::SyscallFrame;
use groups::thread_adapter::{Caller, Leaf, Table};
use groups::thread_group::entry::Fault;
use groups::thread_kernel::{call, run, walk_user_page, Done, Kernel, Threads};
use groups::thread_proc::{group_cpu_policy, GroupCpuPolicy};
use groups::thread_v1::{self as sdk, Call, Packet};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

const P: u64 = 1;
const W: u64 = 1 << 1;
const U: u64 = 1 << 2;
const PS: u64 = 1 << 7;
const PAT_LARGE: u64 = 1 << 12;
const NX: u64 = 1 << 63;
const ADDRESS: u64 = 0x000f_ffff_ffff_f000;
/// Upper-level entries as the kernel builds them for user space.
const UPPER: u64 = P | W | U;

/// Each page sits in its own 1 GiB slot, so its PDPT, PD and PT entries are
/// its own; the PML4 entry (index 0) is shared by all four.
const TEXT: u64 = 0x4000_0000;
const CONTROL: u64 = 0x8000_0000;
const TLS: u64 = 0xc000_0000;
const IN: u64 = 0x1_0000_0000;
const ARG: u64 = 0x5eed_0000_0001;
const KERNEL_HALF: u64 = 0xffff_8000_0000_0000;
const MAIN: Caller = Caller { pid: 5, pid_generation: 3, tid: 9, tid_generation: 7 };
const ROOT: u64 = 0x1000;

/// Physical page tables: (table, index) -> entry. Absent entries read 0.
#[derive(Clone)]
struct Space {
    entries: HashMap<(u64, usize), u64>,
    next: u64,
    reads: Cell<u32>,
}

fn index(va: u64, level: u32) -> usize {
    ((va >> (39 - 9 * level)) & 0x1ff) as usize
}

impl Space {
    fn new() -> Space {
        Space { entries: HashMap::new(), next: 0x10_0000, reads: Cell::new(0) }
    }

    /// Map `va` to `frame` with the leaf at `leaf` (1: 1 GiB, 2: 2 MiB,
    /// 3: 4 KiB). `flags[l]` are the bits of the level-`l` entry.
    fn map(&mut self, va: u64, leaf: u32, flags: &[u64], frame: u64) {
        let mut table = ROOT;
        for level in 0..=leaf {
            let key = (table, index(va, level));
            if level == leaf {
                let large = if leaf < 3 { PS } else { 0 };
                self.entries.insert(key, frame | flags[level as usize] | large);
            } else {
                let next = match self.entries.get(&key) {
                    Some(e) => e & ADDRESS,
                    None => {
                        self.next += 0x1000;
                        self.next
                    }
                };
                self.entries.insert(key, next | flags[level as usize]);
                table = next;
            }
        }
    }

    /// The entry for `va` at `level`, as the walk would reach it.
    fn slot(&self, va: u64, level: u32) -> (u64, usize) {
        let mut table = ROOT;
        for l in 0..level {
            table = self.entries[&(table, index(va, l))] & ADDRESS;
        }
        (table, index(va, level))
    }

    fn entry(&self, va: u64, level: u32) -> u64 {
        self.entries[&self.slot(va, level)]
    }

    fn edit(&mut self, va: u64, level: u32, change: impl Fn(u64) -> u64) {
        let key = self.slot(va, level);
        let e = self.entries[&key];
        self.entries.insert(key, change(e));
    }

    fn read(&self, table: u64, i: usize) -> u64 {
        self.reads.set(self.reads.get() + 1);
        self.entries.get(&(table, i)).copied().unwrap_or(0)
    }

    fn walk(&self, page: u64) -> Option<Leaf> {
        walk_user_page(ROOT, page, |t, i| self.read(t, i))
    }
}

/// The four ways to take an access right away from one entry.
#[derive(Clone, Copy, Debug)]
enum Bit {
    Absent,
    NotUser,
    ReadOnly,
    NoExec,
}
const BITS: [Bit; 4] = [Bit::Absent, Bit::NotUser, Bit::ReadOnly, Bit::NoExec];

fn spoil(bit: Bit) -> impl Fn(u64) -> u64 {
    move |e| match bit {
        Bit::Absent => e & !P,
        Bit::NotUser => e & !U,
        Bit::ReadOnly => e & !W,
        Bit::NoExec => e | NX,
    }
}

/// What the walk must return once `bit` is taken away anywhere on the path.
fn expect(full: Leaf, bit: Bit) -> Option<Leaf> {
    match bit {
        Bit::Absent => None,
        Bit::NotUser => Some(Leaf { user: false, ..full }),
        Bit::ReadOnly => Some(Leaf { writable: false, ..full }),
        Bit::NoExec => Some(Leaf { executable: false, ..full }),
    }
}

/// Spoil each bit at each level from `levels` of a fresh copy of `space`;
/// returns the cases run and how many of them lost each kind of access.
fn every_level(space: &Space, page: u64, levels: u32, full: Leaf) -> (u32, [u32; 4]) {
    let mut cases = 0;
    let mut lost = [0u32; 4];
    for level in 0..levels {
        for (k, bit) in BITS.iter().enumerate() {
            let mut s = space.clone();
            s.edit(page, level, spoil(*bit));
            let got = s.walk(page);
            assert_eq!(got, expect(full, *bit), "level {level} {bit:?}");
            cases += 1;
            if got != Some(full) {
                lost[k] += 1;
            }
        }
    }
    (cases, lost)
}

// ---- The model kernel ------------------------------------------------------

#[derive(Default)]
struct State {
    held: Cell<bool>,
    locks: Cell<u32>,
    copies: Cell<u32>,
    walks: Cell<u32>,
    pins: Cell<u32>,
    pins_live: Cell<u32>,
    identity: Cell<Option<Caller>>,
    memory: RefCell<Vec<u8>>,
    space: RefCell<Option<Space>>,
    table: RefCell<Option<Box<Threads>>>,
    refuse_install: Cell<bool>,
    install_calls: Cell<u32>,
    /// Every base installed, in order, each taken under the lock.
    installed: RefCell<Vec<u64>>,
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
    fn pin(&mut self, pid: u16) -> Option<Pin> {
        let s = &self.0;
        assert!(!s.held.get(), "pin_aspace takes the scheduler lock itself");
        assert_eq!(s.identity.get().map(|c| c.pid), Some(pid));
        s.pins.set(s.pins.get() + 1);
        s.pins_live.set(s.pins_live.get() + 1);
        Some(Pin(s.clone()))
    }
    fn copy(&mut self, address: u64, out: &mut [u8]) -> bool {
        let s = &self.0;
        assert!(!s.held.get(), "copy_from_user under the scheduler lock");
        // Stage E1: the one copy runs before the pin is taken.
        assert_eq!(s.pins_live.get(), 0, "copy with the address-space pin held");
        assert_eq!(out.len(), 56);
        s.copies.set(s.copies.get() + 1);
        let Some(start) = address.checked_sub(IN) else { return false };
        let memory = s.memory.borrow();
        let Some(src) = memory.get(start as usize..).and_then(|m| m.get(..out.len())) else { return false };
        out.copy_from_slice(src);
        true
    }
    fn leaf(&self, _pin: &Pin, page: u64) -> Option<Leaf> {
        let s = &self.0;
        assert!(s.held.get(), "page walk outside the scheduler lock");
        s.walks.set(s.walks.get() + 1);
        s.space.borrow().as_ref().unwrap().walk(page)
    }
    fn install_tls(guard: &mut Held, base: u64) -> bool {
        let s = &guard.state;
        assert!(s.held.get(), "FS base installed outside G1");
        s.install_calls.set(s.install_calls.get() + 1);
        if s.refuse_install.get() {
            return false;
        }
        s.installed.borrow_mut().push(base);
        true
    }
    fn cpu_policy(guard: &mut Held, _who: Caller) -> Option<GroupCpuPolicy> {
        // Stage E2: the old model group (affinity 15, RT CPU 2 reserved,
        // budget mask 7) as a policy; the real `make_group` builds it.
        assert!(guard.state.held.get(), "CPU policy read outside G1");
        group_cpu_policy(15, 4, 15, Some(7), 0)
    }
    fn exit(&mut self, code: i64) -> ! {
        panic!("no test leaves the process here ({code})")
    }
    // Stage E5a: this model has no frames. A spawn takes nothing under G1,
    // allocation fails in Phase 1.5 (F1), and the reservation rolls back as
    // before; the other stack hooks are never reached.
    fn take_retired_stack(guard: &mut Held, _pid: u16, _slot_tid: u16) -> groups::thread_kernel::TakeRetired {
        assert!(guard.state.held.get(), "retired stack taken outside G1");
        groups::thread_kernel::TakeRetired::Empty
    }
    fn put_retired_stack(_guard: &mut Held, _pid: u16, _slot_tid: u16, _record: groups::thread_proc::ThreadStackRecord,
                         _fresh: bool) -> bool {
        panic!("no stack record exists in this model")
    }
    fn alloc_stack_frames(&mut self, _pages: u64) -> Option<u64> {
        assert!(!self.0.held.get(), "stack frames allocated under the scheduler lock");
        assert_eq!(self.0.pins_live.get(), 1, "stack frames allocated without the pin");
        None
    }
    fn zero_stack_frames(&mut self, _run_base: u64, _pages: u64) {
        panic!("no frames in this model")
    }
    fn map_stack_pages(&mut self, _pin: &Pin, _slot_tid: u16, _run_base: u64, _pages: u64) -> Result<(), u64> {
        panic!("no frames in this model")
    }
    fn unmap_and_free_stack(&mut self, _pin: &Pin, _pid: u16, _slot_tid: u16, _run_base: u64, _pages: u64,
                            _mapped: u64) -> Option<groups::thread_proc::ThreadStackRecord> {
        panic!("no frames in this model")
    }
    fn reclaim_retired_stack(&mut self, _pin: &Pin, _pid: u16, _record: groups::thread_proc::ThreadStackRecord)
        -> Result<(), groups::thread_proc::ThreadStackRecord> {
        panic!("no stack record exists in this model")
    }
    fn release_orphan_stack(&mut self, _pin: Option<&Pin>, _pid: u16, _record: groups::thread_proc::ThreadStackRecord) -> bool {
        panic!("no stack record exists in this model")
    }
    // Stage E5b: never reached here: allocation fails (F1), so no spawn
    // commits, and no thread exit leaves other members live.
    fn g2_prepare_spawn(_guard: &mut Held, _who: Caller, _start: groups::thread_group::Start, _control_ok: bool)
        -> Option<(u16, u32, u32)> {
        panic!("no frames in this model")
    }
    fn spawn_child(_guard: &mut Held, _pid: u16, _tid: u16, _record: groups::thread_proc::ThreadStackRecord,
                   _start: groups::thread_group::Start, _mask: u32) -> bool {
        panic!("no frames in this model")
    }
    fn write_control_record(_guard: &mut Held, _phys: u64, _state: u32, _code: i64, _words: Option<(u64, u64)>) {
        panic!("no live sibling in this model")
    }
    fn wake_control_key(&mut self, _phys: u64) {
        panic!("no live sibling in this model")
    }
    fn leave_thread(&mut self, _code: i64) -> ! {
        panic!("no live sibling in this model")
    }
    fn invariant_bind_failed(_guard: &mut Held, _pid: u16) {
        panic!("no frames in this model")
    }
    fn stash_thread_exit(_guard: &mut Held, _tid: u16, _op: Option<groups::thread_group::Op>,
                         _id: groups::thread_group::Id) {
        panic!("no live sibling in this model")
    }
}

/// The four pages a spawn names, each leaf as user space maps it.
fn space() -> Space {
    let mut s = Space::new();
    for (va, leaf) in [(TEXT, P | U), (CONTROL, P | W | U | NX), (TLS, P | W | U | NX), (IN, P | U | NX)] {
        s.map(va, 3, &[UPPER, UPPER, UPPER, leaf], va + 0x20_0000_0000);
    }
    s
}

fn model(space: Space) -> Model {
    let s = State::default();
    s.identity.set(Some(MAIN));
    let mut memory = vec![0xd3u8; 8192];
    memory[..56].copy_from_slice(packet().bytes());
    *s.memory.borrow_mut() = memory;
    *s.space.borrow_mut() = Some(space);
    *s.table.borrow_mut() = Some(Box::new(Table::new()));
    Model(Rc::new(s))
}

fn packet() -> Packet { Packet::new(TEXT + 7, ARG, 4097, 0, CONTROL, TLS + 128) }

fn frame(call: Call) -> SyscallFrame {
    let [rdi, rsi, rdx, r10, r8] = call.args;
    SyscallFrame { rax: call.number, rcx: TEXT, r11: 0x202,
        rdi, rsi, rdx, r10, r8, r9: 0, rbx: 13, rbp: 14, r12: 15, r13: 16, r14: 17, r15: 18 }
}

/// (locks, copies, pins, walks), with no guard or pin left over.
fn counts(m: &Model) -> (u32, u32, u32, u32) {
    let s = &m.0;
    assert!(!s.held.get());
    assert_eq!(s.pins_live.get(), 0);
    (s.locks.get(), s.copies.get(), s.pins.get(), s.walks.get())
}

fn installed(m: &Model) -> Vec<u64> {
    m.0.installed.borrow().clone()
}

// ---- S3: every level -------------------------------------------------------

#[test]
fn test_walk_checks_every_level_4k() {
    let page = 0x7f12_3456_7000;
    let frame = 0x9_8765_4000;
    let mut s = Space::new();
    s.map(page, 3, &[UPPER, UPPER, UPPER, UPPER], frame);
    let full = Leaf { frame, user: true, writable: true, executable: true };
    assert_eq!(s.walk(page), Some(full));
    assert_eq!(s.walk(page + 0x10_0000), None, "a neighbour with no PT entry");
    let (cases, lost) = every_level(&s, page, 4, full);
    println!("STAGEE0_WALK4K levels=4 cases={cases} absent={} not_user={} not_writable={} no_exec={}",
             lost[0], lost[1], lost[2], lost[3]);
}

#[test]
fn test_walk_huge_pages_check_every_level() {
    // 1 GiB: the PDPT entry is the leaf.
    let gib = 0x40_0000_0000u64;
    let page = gib + 0x1234_5000;
    let mut s = Space::new();
    s.map(gib, 1, &[UPPER, UPPER], 0x1_4000_0000);
    let full = Leaf { frame: 0x1_5234_5000, user: true, writable: true, executable: true };
    s.reads.set(0);
    assert_eq!(s.walk(page), Some(full));
    let reads_gib = s.reads.get();
    let (gib_cases, gib_lost) = every_level(&s, page, 2, full);
    let mut pat = s.clone();
    pat.edit(page, 1, |e| e | PAT_LARGE);
    let mut pat_masked = u32::from(pat.walk(page) == Some(full));

    // 2 MiB: the PD entry is the leaf.
    let mib = 0x7f00_0020_0000u64;
    let page = mib + 0x5000;
    let mut s = Space::new();
    s.map(mib, 2, &[UPPER, UPPER, UPPER], 0x3_0060_0000);
    let full = Leaf { frame: 0x3_0060_5000, user: true, writable: true, executable: true };
    s.reads.set(0);
    assert_eq!(s.walk(page), Some(full));
    let reads_mib = s.reads.get();
    let (mib_cases, mib_lost) = every_level(&s, page, 3, full);
    let mut pat = s.clone();
    pat.edit(page, 2, |e| e | PAT_LARGE);
    pat_masked += u32::from(pat.walk(page) == Some(full));

    // 4 KiB reads all four levels; PS in a PML4 entry is reserved.
    let mut s = Space::new();
    s.map(0x7f00_0000_0000, 3, &[UPPER, UPPER, UPPER, UPPER], 0x5000);
    s.reads.set(0);
    assert!(s.walk(0x7f00_0000_0000).is_some());
    let reads_4k = s.reads.get();
    s.edit(0x7f00_0000_0000, 0, |e| e | PS);
    let pml4_large_refused = u32::from(s.walk(0x7f00_0000_0000).is_none());

    assert_eq!(gib_lost.iter().sum::<u32>(), gib_cases);
    assert_eq!(mib_lost.iter().sum::<u32>(), mib_cases);
    println!("STAGEE0_HUGE gib={gib_cases} mib={mib_cases} pat_masked={pat_masked} pml4_large_refused={pml4_large_refused} reads_gib={reads_gib} reads_mib={reads_mib} reads_4k={reads_4k}");
}

#[test]
fn test_glue_upper_level_bad_refuses_leaf_good() {
    // The good space: a spawn is accepted (commit, NoFrame rollback) and a
    // set-TLS installs its base.
    let m = model(space());
    assert_eq!(run(&mut Model(m.0.clone()), &frame(packet().at(IN))), Done::Refused(Fault::Exhausted));
    assert_eq!(counts(&m).0, 3);
    assert_eq!(run(&mut Model(m.0.clone()), &frame(sdk::set_tls(TLS + 16))), Done::Return(0));
    assert_eq!(installed(&m), vec![TLS + 16]);
    let mut accepted = 2;

    // Spoil one upper entry (PML4: shared; PDPT, PD: the page's own) and
    // leave every PT entry as it was.
    let mut cases: Vec<(u64, u32, Bit)> = Vec::new();
    for bit in BITS {
        cases.push((IN, 0, bit));
    }
    for page in [IN, TEXT, CONTROL, TLS] {
        for level in 1..3 {
            cases.push((page, level, Bit::Absent));
            cases.push((page, level, Bit::NotUser));
        }
    }
    for level in 1..3 {
        cases.push((CONTROL, level, Bit::ReadOnly));
        cases.push((TEXT, level, Bit::NoExec));
    }
    let (mut denied, mut leaf_good, mut commits) = (0, 0, 0);
    let mut by = [0u32; 4];
    for (page, level, bit) in &cases {
        let mut s = space();
        s.edit(*page, *level, spoil(*bit));
        let pt = s.entry(*page, 3);
        let leaf_only = pt & (P | U) == P | U
            && (*page != CONTROL || pt & W != 0)
            && (*page != TEXT || pt & NX == 0);
        leaf_good += u32::from(leaf_only);
        let m = model(s);
        let got = run(&mut Model(m.0.clone()), &frame(packet().at(IN)));
        assert_eq!(got, Done::Refused(Fault::Denied), "{page:#x} level {level} {bit:?}");
        let (locks, copies, pins, _) = counts(&m);
        assert_eq!((copies, pins), (1, 1));
        commits += u32::from(locks == 3);
        denied += 1;
        by[*bit as usize] += 1;
        assert_eq!(call(&mut Model(m.0.clone()), &frame(packet().at(IN))), u64::MAX);
    }

    // set-TLS on a TLS page whose path is not present or not user.
    let mut tls_denied = 0;
    for (page, level) in [(TLS, 0), (TLS, 1), (TLS, 2)] {
        for bit in [Bit::Absent, Bit::NotUser] {
            let mut s = space();
            s.edit(page, level, spoil(bit));
            let m = model(s);
            assert_eq!(run(&mut Model(m.0.clone()), &frame(sdk::set_tls(TLS + 16))), Done::Refused(Fault::Denied));
            assert_eq!(m.0.install_calls.get(), 0);
            tls_denied += 1;
        }
    }
    // The same set-TLS once the path is whole again.
    let m = model(space());
    assert_eq!(run(&mut Model(m.0.clone()), &frame(sdk::set_tls(TLS + 16))), Done::Return(0));
    accepted += 1;
    println!("STAGEE0_GLUE spawn_denied={denied} absent={} not_user={} not_writable={} no_exec={} leaf_good={leaf_good} commits={commits} tls_denied={tls_denied} accepted={accepted}",
             by[0], by[1], by[2], by[3]);
}

// ---- S2: set-TLS installs the FS base --------------------------------------

#[test]
fn test_set_tls_refuses_non_canonical_and_kernel_half() {
    let values = [1, 0x8000, 0xffff, 0x7fff_ffff_ffff, 1 << 47, (1 << 47) + 0x1000,
                  0x0000_ffff_ffff_f000, KERNEL_HALF, 1 << 63, u64::MAX];
    let m = model(space());
    let mut invalid = 0;
    for v in values {
        assert_eq!(run(&mut Model(m.0.clone()), &frame(sdk::set_tls(v))), Done::Refused(Fault::Invalid), "{v:#x}");
        assert_eq!(call(&mut Model(m.0.clone()), &frame(sdk::set_tls(v))), u64::MAX);
        invalid += 1;
    }
    let (_, copies, _, walks) = counts(&m);
    assert_eq!(copies, 0);
    println!("STAGEE0_TLS_REFUSED values={} invalid={invalid} installs={} walks={walks}",
             values.len(), m.0.install_calls.get());
}

#[test]
fn test_set_tls_accepted_value_reaches_fs_base_write() {
    let values = [TLS, TLS + 16, TLS + 0xff8, 0];
    let m = model(space());
    for v in values {
        let before = counts(&m).0;
        assert_eq!(run(&mut Model(m.0.clone()), &frame(sdk::set_tls(v))), Done::Return(0));
        assert_eq!(counts(&m).0 - before, 2, "G0 and G1 only: the install takes no lock of its own");
        assert_eq!(installed(&m).last(), Some(&v));
    }
    let exact = installed(&m).iter().zip(values).filter(|(a, b)| **a == *b).count();
    let installs = installed(&m).len();
    // Spawn, self and exit install nothing.
    let other = [packet().at(IN), sdk::current(), sdk::exit(3)];
    for c in other {
        let _ = run(&mut Model(m.0.clone()), &frame(c));
    }
    let other_installs = installed(&m).len() - installs;
    // An install the kernel refuses is a refusal, never a silent success.
    let r = model(space());
    r.0.refuse_install.set(true);
    assert_eq!(run(&mut Model(r.0.clone()), &frame(sdk::set_tls(TLS + 16))), Done::Refused(Fault::Invalid));
    assert_eq!(call(&mut Model(r.0.clone()), &frame(sdk::set_tls(TLS + 16))), u64::MAX);
    assert!(installed(&r).is_empty());
    println!("STAGEE0_TLS_INSTALL accepted={} installs={installs} exact={exact} other_calls={} other_installs={other_installs} install_refused={}",
             values.len(), other.len(), r.0.install_calls.get());
}
