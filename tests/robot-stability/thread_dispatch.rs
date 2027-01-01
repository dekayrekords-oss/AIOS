//! Host checks for the syscall 43-46 dispatch arm (Stage D).
//!
//! `groups::syscall::dispatch_syscall` is built by the workflow from
//! `kernel/src/syscall.rs`: the real locals, the real thread arm and the real
//! `other =>` arm, extracted unchanged, with each older arm reduced to a
//! marker under its own `SYS_*` pattern. The thread arm calls
//! `crate::thread_kernel::live::thread_syscall`, which on the host runs the
//! Stage C `call` over the model kernel below. The model fails the test if
//! the scheduler lock is taken twice, if user memory is copied or a pin is
//! dropped under it, or if a page is walked outside it. The group lifecycle,
//! the adapter and the glue are the real ones.
use groups::syscall::{self, host, SyscallFrame};
use groups::thread_adapter::{Caller, Leaf, Table};
use groups::thread_group::entry::Fault;
use groups::thread_kernel::{call, live, run, Done, Kernel, Threads};
use groups::thread_proc::{group_cpu_policy, GroupCpuPolicy};
use groups::thread_v1::{self as sdk, Call, Packet};
use std::cell::{Cell, RefCell};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::rc::Rc;

const TEXT: u64 = 0x20_000;
const CONTROL: u64 = 0x40_000;
const TLS: u64 = 0x70_000;
const IN: u64 = 0x10_0000;
const ARG: u64 = 0x5eed_0000_0001;
const STACK: u64 = 0x7000;
const KERNEL_HALF: u64 = 0xffff_8000_0000_0000;
const MAIN: Caller = Caller { pid: 5, pid_generation: 3, tid: 9, tid_generation: 7 };
/// Values for registers the calls do not read.
const NOISE: [u64; 6] = [0, 1, IN, TLS + 16, KERNEL_HALF, u64::MAX];

thread_local! {
    static NO_CPU: Cell<bool> = const { Cell::new(false) };
    static LIVE: RefCell<Option<Rc<State>>> = const { RefCell::new(None) };
}

#[derive(Default)]
struct State {
    held: Cell<bool>,
    locks: Cell<u32>,
    copies: Cell<u32>,
    walks: Cell<u32>,
    pins: Cell<u32>,
    pins_live: Cell<u32>,
    pinnable: Cell<bool>,
    identity: Cell<Option<Caller>>,
    memory: RefCell<Vec<u8>>,
    space: RefCell<Vec<(u64, Leaf)>>,
    table: RefCell<Option<Box<Threads>>>,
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

struct Exited(i64);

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
        if !s.pinnable.get() {
            return None;
        }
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
        s.space.borrow().iter().find(|(base, _)| *base == page).map(|(_, leaf)| *leaf)
    }
    fn install_tls(guard: &mut Held, _base: u64) -> bool {
        assert!(guard.state.held.get(), "FS base installed outside G1");
        true
    }
    fn cpu_policy(guard: &mut Held, _who: Caller) -> Option<GroupCpuPolicy> {
        // Stage E2: the old model group (affinity 15, RT CPU 2 reserved,
        // budget mask 7) as a policy; the real `make_group` builds it.
        assert!(guard.state.held.get(), "CPU policy read outside G1");
        if NO_CPU.with(Cell::get) {
            return None;
        }
        group_cpu_policy(15, 4, 15, Some(7), 0)
    }
    fn exit(&mut self, code: i64) -> ! {
        assert!(!self.0.held.get(), "exit with the scheduler lock held");
        assert_eq!(self.0.pins_live.get(), 0, "exit with the address space pinned");
        std::panic::panic_any(Exited(code))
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

fn leaf(frame: u64, writable: bool, executable: bool) -> Leaf {
    Leaf { frame, user: true, writable, executable }
}

fn model() -> Model {
    let s = State::default();
    s.pinnable.set(true);
    s.identity.set(Some(MAIN));
    let mut memory = vec![0xd3u8; 8192];
    memory[..56].copy_from_slice(packet().bytes());
    *s.memory.borrow_mut() = memory;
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

/// Replace (or, with `None`, remove) the walk's leaf for `base`.
fn set_leaf(m: &Model, base: u64, to: Option<Leaf>) {
    let mut space = m.0.space.borrow_mut();
    space.retain(|(b, _)| *b != base);
    if let Some(l) = to {
        space.push((base, l));
    }
}

fn packet() -> Packet { Packet::new(TEXT + 7, ARG, 4097, 0, CONTROL, TLS + 128) }

fn frame(call: Call, stack: u64) -> SyscallFrame {
    let [rdi, rsi, rdx, r10, r8] = call.args;
    SyscallFrame { rax: call.number, rcx: TEXT, r11: 0x202,
        rdi, rsi, rdx, r10, r8, r9: stack, rbx: 13, rbp: 14, r12: 15, r13: 16, r14: 17, r15: 18 }
}

/// `frame(call, STACK)` with one register the calls do not read set to `value`:
/// rcx, r11, r9, rbx, rbp, r12, r13, r14, r15.
fn vary(call: Call, slot: usize, value: u64) -> SyscallFrame {
    let mut f = frame(call, STACK);
    let r = match slot {
        0 => &mut f.rcx,
        1 => &mut f.r11,
        2 => &mut f.r9,
        3 => &mut f.rbx,
        4 => &mut f.rbp,
        5 => &mut f.r12,
        6 => &mut f.r13,
        7 => &mut f.r14,
        8 => &mut f.r15,
        _ => panic!("no register slot {slot}"),
    };
    *r = value;
    f
}
const SLOTS: usize = 9;

/// One valid call of each number: spawn, exit, self, set TLS.
fn valid() -> [Call; 4] {
    [packet().at(IN), sdk::exit(3), sdk::current(), sdk::set_tls(TLS + 16)]
}

/// (occupied, remaining budget, sealed) of the caller's group, if any.
fn shape(m: &Model, who: Caller) -> Option<(usize, u64, bool)> {
    let table = m.0.table.borrow();
    let g = table.as_ref().unwrap().group(who.pid, who.pid_generation)?;
    Some((g.occupied(), g.remaining(0), g.sealed()))
}

fn owner(m: &Model) -> Option<u64> {
    let table = m.0.table.borrow();
    table.as_ref().unwrap().group(MAIN.pid, MAIN.pid_generation).map(|g| g.owner().raw())
}

/// (locks, copies, pins, walks), with no guard or pin left over.
fn counts(m: &Model) -> (u32, u32, u32, u32) {
    let s = &m.0;
    assert!(!s.held.get());
    assert_eq!(s.pins_live.get(), 0);
    (s.locks.get(), s.copies.get(), s.pins.get(), s.walks.get())
}

/// The installed kernel: the Stage C `call` over the installed model.
fn live_call(f: &SyscallFrame) -> u64 {
    let state = LIVE.with(|l| l.borrow().clone()).expect("no model installed");
    call(&mut Model(state), f)
}

/// Through the dispatch arm, with `m` as the kernel.
fn dispatch(m: &Model, f: &SyscallFrame) -> u64 {
    LIVE.with(|l| *l.borrow_mut() = Some(m.0.clone()));
    live::install(live_call);
    syscall::dispatch_syscall(f)
}

/// What user space sees. Group ids carry a global epoch, so the caller's own
/// id is named, not compared by value.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Out {
    Value(u64),
    Owner,
    Exit(i64),
}

type Seen = (Out, (u32, u32, u32, u32), Option<(usize, u64, bool)>);

/// One call on a fresh model after `setup`, through the dispatch arm or
/// straight into the Stage C glue: the outcome, the kernel counters and the
/// caller's group afterwards.
fn seen(setup: &dyn Fn(&Model), f: &SyscallFrame, through_arm: bool) -> Seen {
    let m = model();
    setup(&m);
    let before = live::calls();
    let result = catch_unwind(AssertUnwindSafe(|| {
        if through_arm { dispatch(&m, f) } else { call(&mut Model(m.0.clone()), f) }
    }));
    assert_eq!(live::calls() - before, u64::from(through_arm), "the arm runs the glue exactly once");
    let out = match result {
        Ok(v) if Some(v) == owner(&m) => Out::Owner,
        Ok(v) => Out::Value(v),
        Err(p) => Out::Exit(p.downcast_ref::<Exited>().expect("only a process exit unwinds").0),
    };
    (out, counts(&m), shape(&m, MAIN))
}

/// The Stage C result for the same setup and frame, without the arm.
fn direct(setup: &dyn Fn(&Model), f: &SyscallFrame) -> Done {
    let mut m = model();
    setup(&m);
    run(&mut m, f)
}

fn nothing(_: &Model) {}

#[test]
fn test_dispatch_43_happy_path_rdi_rsi_only() {
    let spawn = packet().at(IN);
    let want = seen(&nothing, &frame(spawn, STACK), true);
    // Accepted: G0, G1 and the G2 commit, one copy under one pin, then the
    // reviewed NoFrame rollback with the budget intact, as u64::MAX.
    let (out, (locks, copies, pins, walks), after) = want;
    assert_eq!(out, Out::Value(u64::MAX));
    assert_eq!((locks, copies, pins), (3, 1, 1));
    assert!(walks >= 4, "descriptor, entry, control and TLS pages walked");
    assert_eq!(after, Some((1, 1, false)));
    assert_eq!(direct(&nothing, &frame(spawn, STACK)), Done::Refused(Fault::Exhausted));
    assert_eq!(seen(&nothing, &frame(spawn, STACK), false), want, "the arm adds nothing to the glue");
    let (mut calls, mut commits, mut rollbacks) = (0, 0, 0);
    for slot in 0..SLOTS {
        for value in NOISE {
            let got = seen(&nothing, &vary(spawn, slot, value), true);
            assert_eq!(got, want, "register slot {slot} = {value:#x} changed the spawn");
            calls += 1;
            commits += u32::from(got.1 .0 == 3);
            rollbacks += u32::from(got.0 == Out::Value(u64::MAX) && got.2 == Some((1, 1, false)));
        }
    }
    println!("DISPATCH_SPAWN calls={} commits={} rollbacks={} registers={SLOTS} values={}",
        calls + 1, commits + 1, rollbacks + 1, NOISE.len());
}

#[test]
fn test_dispatch_43_refuses_nonzero_rdx_r10_r8() {
    let values = [1, 2, 1 << 31, 1 << 32, 1 << 63, u64::MAX];
    let (mut refused, mut copies, mut walks) = (0, 0, 0);
    for c in valid() {
        for k in 2..5 {
            for value in values {
                let mut bad = c;
                bad.args[k] = value;
                let f = frame(bad, STACK);
                let got = seen(&nothing, &f, true);
                let (out, (locks, cp, pins, wk), after) = got;
                assert_eq!(out, Out::Value(u64::MAX), "call {} register {k} = {value:#x}", c.number);
                assert_eq!(locks, 2, "refused before any commit");
                assert_eq!(pins, u32::from(c.number == sdk::TLS), "only set-TLS pins, as in Stage C");
                assert_eq!(after, Some((1, 1, false)), "no state change");
                assert_eq!(seen(&nothing, &f, false), got);
                assert_eq!(direct(&nothing, &f), Done::Refused(Fault::Invalid));
                refused += 1;
                copies += cp;
                walks += wk;
            }
        }
    }
    println!("DISPATCH_RESERVED calls={} registers=3 values={} refused={refused} copies={copies} walks={walks}",
        valid().len(), values.len());
}

#[test]
fn test_dispatch_43_r9_ignored() {
    let stacks = [STACK, IN, TLS + 16, KERNEL_HALF, u64::MAX, 1];
    let expected = [Out::Value(u64::MAX), Out::Exit(3), Out::Owner, Out::Value(0)];
    let mut identical = 0;
    for (c, outcome) in valid().into_iter().zip(expected) {
        let want = seen(&nothing, &frame(c, 0), true);
        assert_eq!(want.0, outcome);
        for r9 in stacks {
            assert_eq!(seen(&nothing, &frame(c, r9), true), want, "call {} r9 = {r9:#x}", c.number);
            identical += 1;
        }
    }
    // r9 never stands in for the descriptor: rdi null, the descriptor's
    // address in r9.
    let mut c = packet().at(IN);
    c.args[0] = 0;
    let (out, (_, copies, pins, walks), _) = seen(&nothing, &frame(c, IN), true);
    assert_eq!((out, copies, pins, walks), (Out::Value(u64::MAX), 0, 0, 0));
    assert_eq!(direct(&nothing, &frame(c, IN)), Done::Refused(Fault::Invalid));
    println!("DISPATCH_R9 calls={} values={} identical={identical} r9_descriptor_copies={copies}",
        valid().len(), stacks.len());
}

#[test]
fn test_dispatch_44_45_46_unchanged() {
    let mut frames = Vec::new();
    for c in [sdk::exit(-5), sdk::current(), sdk::set_tls(TLS + 16), sdk::set_tls(0)] {
        for rsi in [0, 55, 56, 57, u64::MAX] {
            let mut b = c;
            b.args[1] = rsi;
            frames.push((b, if rsi == 0 { None } else { Some(Fault::Invalid) }));
        }
    }
    for rdi in [1, 8, TLS, u64::MAX] {
        let mut b = sdk::current();
        b.args[0] = rdi;
        frames.push((b, Some(Fault::Invalid)));
    }
    // A TLS base on no mapped page.
    frames.push((sdk::set_tls(0x80_000), Some(Fault::Denied)));
    let (mut identical, mut accepted, mut refused) = (0, 0, 0);
    let mut numbers = Vec::new();
    for (c, fault) in &frames {
        let f = frame(*c, STACK);
        let arm = seen(&nothing, &f, true);
        assert_eq!(arm, seen(&nothing, &f, false), "{c:?}: dispatch differs from the glue");
        identical += 1;
        if !numbers.contains(&c.number) {
            numbers.push(c.number);
        }
        match fault {
            Some(fault) => {
                assert_eq!(arm.0, Out::Value(u64::MAX));
                assert_eq!(direct(&nothing, &f), Done::Refused(*fault));
                refused += 1;
            }
            None => {
                let want = match c.number {
                    sdk::EXIT => Out::Exit(-5),
                    sdk::SELF => Out::Owner,
                    _ => Out::Value(0),
                };
                assert_eq!(arm.0, want);
                accepted += 1;
            }
        }
    }
    // One process through the arm: self is stable, TLS is set, exit seals the
    // group and leaves the process, and the exited thread is then Stale.
    let m = model();
    let me = dispatch(&m, &frame(sdk::current(), STACK));
    assert_eq!(Some(me), owner(&m));
    assert_eq!(dispatch(&m, &frame(sdk::current(), 0x8000)), me);
    assert_eq!(dispatch(&m, &frame(sdk::set_tls(TLS + 32), STACK)), 0);
    let left = catch_unwind(AssertUnwindSafe(|| dispatch(&m, &frame(sdk::exit(-5), STACK))));
    let payload = left.expect_err("a sealed thread exit leaves the process");
    assert_eq!(payload.downcast_ref::<Exited>().map(|e| e.0), Some(-5));
    assert_eq!(shape(&m, MAIN).map(|s| s.2), Some(true));
    assert_eq!(dispatch(&m, &frame(sdk::current(), STACK)), u64::MAX);
    let (_, copies, _, _) = counts(&m);
    assert_eq!(copies, 0);
    println!("DISPATCH_DIRECT calls={} frames={} identical={identical} accepted={accepted} refused={refused}",
        numbers.len(), frames.len());
}

#[test]
fn test_dispatch_bad_length_and_pointer() {
    let mut cases = Vec::new();
    for rsi in [0, 55, 57, u64::MAX, 1, 48, 64, 4096, (1 << 32) + 56] {
        let mut c = packet().at(IN);
        c.args[1] = rsi;
        cases.push(c);
    }
    for c in [sdk::exit(3), sdk::current(), sdk::set_tls(TLS + 16)] {
        for rsi in [55, 56, 57, u64::MAX] {
            let mut b = c;
            b.args[1] = rsi;
            cases.push(b);
        }
    }
    let lengths = cases.len();
    // Null, unaligned, below USER_MIN, kernel half, wrapping, past USER_TOP.
    for ptr in [0, IN + 4, 0x8000, KERNEL_HALF, u64::MAX - 7, 0x7fff_ffff_ffd0] {
        cases.push(packet().at(ptr));
    }
    let (mut refused, mut copies, mut walks) = (0, 0, 0);
    for c in &cases {
        let f = frame(*c, STACK);
        let got = seen(&nothing, &f, true);
        let (out, (locks, cp, pins, wk), _) = got;
        assert_eq!(out, Out::Value(u64::MAX), "{c:?}");
        assert_eq!(locks, 2);
        assert_eq!(pins, u32::from(c.number == sdk::TLS), "no page access before the gate");
        assert_eq!(seen(&nothing, &f, false), got);
        assert_eq!(direct(&nothing, &f), Done::Refused(Fault::Invalid));
        refused += 1;
        copies += cp;
        walks += wk;
    }
    println!("DISPATCH_SHAPE lengths={lengths} pointers={} refused={refused} copies={copies} walks={walks}",
        cases.len() - lengths);
}

#[test]
fn test_dispatch_foreign_pages_denied() {
    let spawn = frame(packet().at(IN), STACK);
    let cases: [&dyn Fn(&Model); 7] = [
        // Descriptor page not user, executable, or not mapped.
        &|m| set_leaf(m, IN, Some(Leaf { frame: IN + 0x200_0000, user: false, writable: false, executable: false })),
        &|m| set_leaf(m, IN, Some(leaf(IN + 0x200_0000, false, true))),
        &|m| set_leaf(m, IN, None),
        // Entry page not executable, control page not writable, TLS page gone.
        &|m| set_leaf(m, TEXT, Some(leaf(TEXT + 0x200_0000, false, false))),
        &|m| set_leaf(m, CONTROL, Some(leaf(CONTROL + 0x200_0000, false, false))),
        &|m| set_leaf(m, TLS, None),
        // No address-space pin: nothing is walked (Stage E1: the copy runs first).
        &|m| m.0.pinnable.set(false),
    ];
    let (mut denied, mut legacy, mut commits) = (0, 0, 0);
    for setup in cases {
        let got = seen(setup, &spawn, true);
        assert_eq!(got, seen(setup, &spawn, false));
        assert_eq!(direct(setup, &spawn), Done::Refused(Fault::Denied));
        denied += 1;
        legacy += u32::from(got.0 == Out::Value(u64::MAX));
        commits += u32::from(got.1 .0 == 3);
    }
    // Stage E2 re-pin of case 8 (name and counts kept): the mirror is per
    // call, so a page remapped between calls is accepted; the case is now a
    // same-call alias, the descriptor page on the entry page's frame.
    let alias = |m: &Model| set_leaf(m, IN, Some(leaf(TEXT + 0x200_0000, false, false)));
    let m = model();
    assert_eq!(dispatch(&m, &spawn), u64::MAX);
    let (first, ..) = counts(&m);
    alias(&m);
    assert_eq!(dispatch(&m, &spawn), u64::MAX);
    let (second, ..) = counts(&m);
    let mut d = model();
    assert_eq!(run(&mut d, &spawn), Done::Refused(Fault::Exhausted));
    alias(&d);
    assert_eq!(run(&mut d, &spawn), Done::Refused(Fault::Denied));
    assert_eq!(counts(&d), counts(&m));
    denied += 1;
    legacy += 1;
    commits += u32::from(second - first == 3);
    println!("DISPATCH_DENIED cases={denied} legacy={legacy} commits={commits}");
}

#[test]
fn test_dispatch_unknown_numbers_refused() {
    let unknown = [21, 29, 47, 48, 64, (1 << 32) | 43, (1 << 63) | 44, u64::MAX - 1, u64::MAX];
    let m = model();
    let hook = live::calls();
    let denied = host::denied().len();
    let routed = host::routed().len();
    let mut other = 0;
    for n in unknown {
        assert!(!(43..=46).contains(&n) && !syscall::ARMS.iter().any(|a| a.1 == n));
        let mut c = packet().at(IN);
        c.number = n;
        assert_eq!(dispatch(&m, &frame(c, STACK)), u64::MAX, "{n:#x}");
        assert_eq!(host::denied().last(), Some(&(n, "unknown op")));
        other += 1;
    }
    // 42 is SYS_SET_BUDGET in this kernel: it keeps its own arm.
    let mut c = packet().at(IN);
    c.number = 42;
    assert_eq!(syscall::SYS_SET_BUDGET, 42);
    assert_eq!(dispatch(&m, &frame(c, STACK)), host::EXISTING | 42);
    assert_eq!(host::routed().last(), Some(&"SYS_SET_BUDGET"));
    let set_budget = host::routed().len() - routed;
    assert_eq!(host::denied().len(), denied + other);
    let (locks, copies, pins, walks) = counts(&m);
    assert_eq!((copies, pins, walks), (0, 0, 0));
    assert_eq!(shape(&m, MAIN), None, "caller state intact");
    println!("DISPATCH_UNKNOWN numbers={} other_arm={other} hook={} locks={locks} set_budget={set_budget}",
        unknown.len(), live::calls() - hook);
}

#[test]
fn test_dispatch_existing_numbers_route_as_before() {
    let m = model();
    let hook = live::calls();
    let denied = host::denied().len();
    let mut own = 0;
    for (i, &(name, n)) in syscall::ARMS.iter().enumerate() {
        assert!(!(43..=46).contains(&n), "{name} = {n}");
        assert!(syscall::ARMS[..i].iter().all(|a| a.1 != n), "{name} = {n} twice");
        let mut c = packet().at(IN);
        c.number = n;
        assert_eq!(dispatch(&m, &frame(c, STACK)), host::EXISTING | n, "{name}");
        assert_eq!(host::routed().last(), Some(&name));
        own += 1;
    }
    let (locks, copies, pins, walks) = counts(&m);
    assert_eq!((locks, copies, pins, walks), (0, 0, 0, 0));
    println!("DISPATCH_EXISTING arms={} own_arm={own} hook={} denied={}",
        syscall::ARMS.len(), live::calls() - hook, host::denied().len() - denied);
}

#[test]
fn test_dispatch_fault_classes_reach_user_as_u64_max() {
    let mut bad_length = packet().at(IN);
    bad_length.args[1] = 57;
    let cases: [(Fault, &dyn Fn(&Model), Call); 5] = [
        (Fault::Stale, &|m| m.0.identity.set(None), packet().at(IN)),
        (Fault::Denied, &|m| set_leaf(m, IN, None), packet().at(IN)),
        (Fault::Invalid, &nothing, bad_length),
        (Fault::Exhausted, &nothing, packet().at(IN)),
        // Stage E4a re-pin: without a CPU policy only a spawn is refused
        // (thread-self works as in Stage E1), so the class is reached by 43.
        (Fault::Unavailable, &|_| NO_CPU.with(|c| c.set(true)), packet().at(IN)),
    ];
    let mut classes: Vec<Fault> = Vec::new();
    let mut legacy = 0;
    for (class, setup, c) in cases {
        let f = frame(c, STACK);
        let refused = direct(setup, &f);
        let glue = seen(setup, &f, false);
        let arm = seen(setup, &f, true);
        NO_CPU.with(|c| c.set(false));
        assert_eq!(refused, Done::Refused(class));
        assert_eq!(arm, glue, "{class:?}: dispatch differs from the glue");
        if !classes.contains(&class) {
            classes.push(class);
        }
        legacy += u32::from(arm.0 == Out::Value(u64::MAX) && class.legacy() == u64::MAX);
    }
    println!("DISPATCH_FAULTS classes={} legacy={legacy}", classes.len());
}
