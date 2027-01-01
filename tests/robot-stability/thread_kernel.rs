//! Host checks for the syscall 43-46 kernel glue (Stage C). The kernel is a
//! model that fails the test if the scheduler lock is taken twice, if user
//! memory is copied or a pin is dropped under it, or if a page is walked
//! outside it. The group lifecycle and the adapter are the real ones.
use groups::syscall::SyscallFrame;
use groups::thread_adapter::{Caller, Leaf, Table};
use groups::thread_group::entry::Fault;
use groups::thread_kernel::{call, run, Done, Kernel, Threads};
use groups::thread_proc::{group_cpu_policy, GroupCpuPolicy};
use groups::thread_v1::{self as sdk, Call, Packet};
use std::cell::{Cell, RefCell};
use std::rc::Rc;

const TEXT: u64 = 0x20_000;
const CONTROL: u64 = 0x40_000;
const TLS: u64 = 0x70_000;
const IN: u64 = 0x10_0000;
const ARG: u64 = 0x5eed_0000_0001;
const MAIN: Caller = Caller { pid: 5, pid_generation: 3, tid: 9, tid_generation: 7 };

thread_local! {
    static NO_CPU: Cell<bool> = const { Cell::new(false) };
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
    bump_on_copy: Cell<bool>,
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
        if s.bump_on_copy.get() {
            let c = s.identity.get().unwrap();
            s.identity.set(Some(Caller { pid_generation: c.pid_generation + 1, ..c }));
        }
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

fn packet() -> Packet { Packet::new(TEXT + 7, ARG, 4097, 0, CONTROL, TLS + 128) }

fn frame(call: Call, stack: u64) -> SyscallFrame {
    let [rdi, rsi, rdx, r10, r8] = call.args;
    SyscallFrame { rax: call.number, rcx: TEXT, r11: 0x202,
        rdi, rsi, rdx, r10, r8, r9: stack, rbx: 13, rbp: 14, r12: 15, r13: 16, r14: 17, r15: 18 }
}

/// (occupied, remaining budget, sealed) of the caller's group, if any.
/// Stage E2: the group is built by the real `make_group` (quota 1), so an
/// untouched budget has 1 left (was 10 with the model's own group).
fn shape(m: &Model, who: Caller) -> Option<(usize, u64, bool)> {
    let table = m.0.table.borrow();
    let g = table.as_ref().unwrap().group(who.pid, who.pid_generation)?;
    Some((g.occupied(), g.remaining(0), g.sealed()))
}

fn counts(m: &Model) -> (u32, u32, u32, u32) {
    let s = &m.0;
    assert!(!s.held.get());
    assert_eq!(s.pins_live.get(), 0);
    (s.locks.get(), s.copies.get(), s.pins.get(), s.walks.get())
}

#[test]
fn test_glue_spawn_commits_noframe_and_rolls_back() {
    let mut m = model();
    let f = frame(packet().at(IN), 0x7000);
    for round in 1..=3u32 {
        assert_eq!(run(&mut m, &f), Done::Refused(Fault::Exhausted));
        let (locks, copies, pins, walks) = counts(&m);
        assert_eq!((locks, copies, pins), (3 * round, round, round));
        assert!(walks >= 4 * round);
        assert_eq!(shape(&m, MAIN), Some((1, 1, false)));
    }
    assert_eq!(call(&mut m, &f), u64::MAX);
    let (locks, copies, pins, _) = counts(&m);
    println!("GLUE_NOFRAME spawns=4 rollbacks=4 locks={} copies={} pins={}", locks, copies, pins);
}

#[test]
fn test_glue_length_is_exactly_56() {
    let mut m = model();
    for len in [0, 1, 48, 55, 57, 64, 4096, (1u64 << 32) + 56, u64::MAX] {
        let mut c = packet().at(IN);
        c.args[1] = len;
        assert_eq!(run(&mut m, &frame(c, 0)), Done::Refused(Fault::Invalid));
    }
    let (_, copies, pins, walks) = counts(&m);
    assert_eq!((copies, pins, walks), (0, 0, 0));
    assert_eq!(shape(&m, MAIN), Some((1, 1, false)));
    assert_eq!(run(&mut m, &frame(packet().at(IN), 0)), Done::Refused(Fault::Exhausted));
    let (_, copies, pins, _) = counts(&m);
    assert_eq!((copies, pins), (1, 1));
}

#[test]
fn test_glue_invalid_registers_touch_nothing() {
    let mut m = model();
    for k in 2..5 {
        let mut c = packet().at(IN);
        c.args[k] = 1;
        assert_eq!(run(&mut m, &frame(c, 0)), Done::Refused(Fault::Invalid));
    }
    for ptr in [0, IN + 4, u64::MAX - 7] {
        assert_eq!(run(&mut m, &frame(packet().at(ptr), IN)), Done::Refused(Fault::Invalid));
    }
    let mut c = packet().at(IN);
    c.number = 47;
    assert_eq!(run(&mut m, &frame(c, 0)), Done::Refused(Fault::Invalid));
    let mut c = sdk::current();
    c.args[0] = 1;
    assert_eq!(run(&mut m, &frame(c, 0)), Done::Refused(Fault::Invalid));
    let (_, copies, pins, walks) = counts(&m);
    assert_eq!((copies, pins, walks), (0, 0, 0));
    assert_eq!(shape(&m, MAIN), Some((1, 1, false)));
}

#[test]
fn test_glue_caller_unknown_or_changed_is_stale() {
    let mut m = model();
    m.0.identity.set(None);
    assert_eq!(run(&mut m, &frame(packet().at(IN), 0)), Done::Refused(Fault::Stale));
    assert_eq!(counts(&m), (1, 0, 0, 0));
    assert_eq!(call(&mut m, &frame(sdk::current(), 0)), u64::MAX);
    // The scheduler names another process generation after the copy.
    m.0.identity.set(Some(MAIN));
    m.0.bump_on_copy.set(true);
    assert_eq!(run(&mut m, &frame(packet().at(IN), 0)), Done::Refused(Fault::Stale));
    let (_, copies, pins, walks) = counts(&m);
    assert_eq!((copies, pins, walks), (1, 1, 0));
    assert_eq!(shape(&m, MAIN), None);
    // After a sealed thread exit the same thread is Stale.
    let mut m = model();
    let owner = match run(&mut m, &frame(sdk::current(), 0)) {
        Done::Return(raw) => raw,
        other => panic!("{other:?}"),
    };
    assert_ne!(owner, 0);
    assert_eq!(run(&mut m, &frame(sdk::exit(1), 0)), Done::Exit(1));
    assert_eq!(run(&mut m, &frame(sdk::current(), 0)), Done::Refused(Fault::Stale));
}

#[test]
fn test_glue_pages_not_in_the_walk_are_denied() {
    let mut m = model();
    m.0.space.borrow_mut().retain(|(base, _)| *base != TEXT);
    assert_eq!(run(&mut m, &frame(packet().at(IN), 0)), Done::Refused(Fault::Denied));
    let mut m = model();
    m.0.space.borrow_mut().retain(|(base, _)| *base != IN);
    assert_eq!(run(&mut m, &frame(packet().at(IN), 0)), Done::Refused(Fault::Denied));
    // No pin: nothing is walked, and trap sees no pages. Stage E1: the spawn
    // descriptor is copied before the pin is asked for, so one copy runs.
    let mut m = model();
    m.0.pinnable.set(false);
    assert_eq!(run(&mut m, &frame(packet().at(IN), 0)), Done::Refused(Fault::Denied));
    assert_eq!(run(&mut m, &frame(sdk::set_tls(TLS), 0)), Done::Refused(Fault::Denied));
    let (_, copies, pins, walks) = counts(&m);
    assert_eq!((copies, pins, walks), (1, 0, 0));
    // A failed copy is a refusal, never a fault.
    let mut m = model();
    m.0.memory.borrow_mut().clear();
    assert_eq!(run(&mut m, &frame(packet().at(IN), 0)), Done::Refused(Fault::Denied));
    let (_, copies, pins, _) = counts(&m);
    assert_eq!((copies, pins), (1, 1));
    assert_eq!(shape(&m, MAIN), Some((1, 1, false)));
}

#[test]
fn test_glue_full_table_is_exhausted() {
    let mut m = model();
    for pid in 1..=32u16 {
        m.0.identity.set(Some(Caller { pid, ..MAIN }));
        assert!(matches!(run(&mut m, &frame(sdk::current(), 0)), Done::Return(_)));
    }
    m.0.identity.set(Some(Caller { pid: 33, ..MAIN }));
    assert_eq!(run(&mut m, &frame(sdk::current(), 0)), Done::Refused(Fault::Exhausted));
    assert_eq!(shape(&m, Caller { pid: 33, ..MAIN }), None);
    let (_, copies, pins, _) = counts(&m);
    assert_eq!((copies, pins), (0, 0));
}

#[test]
fn test_glue_group_refused_is_unavailable() {
    // Stage E4a re-pin (E2 binding, E1 parity on 44/45/46): without a CPU
    // policy only a spawn is refused; thread-self opens the budget-less group.
    let mut m = model();
    NO_CPU.with(|c| c.set(true));
    let refused = run(&mut m, &frame(packet().at(IN), 0));
    assert_eq!(refused, Done::Refused(Fault::Unavailable));
    assert_eq!(shape(&m, MAIN), None);
    let self_call = run(&mut m, &frame(sdk::current(), 0));
    NO_CPU.with(|c| c.set(false));
    assert!(matches!(self_call, Done::Return(_)));
    assert!(shape(&m, MAIN).is_some());
    assert!(matches!(run(&mut m, &frame(sdk::current(), 0)), Done::Return(_)));
}

#[test]
fn test_glue_self_and_tls_success() {
    let mut m = model();
    let Done::Return(owner) = run(&mut m, &frame(sdk::current(), 0x1234)) else { panic!() };
    assert_eq!(run(&mut m, &frame(sdk::current(), 0x5678)), Done::Return(owner));
    assert_eq!(run(&mut m, &frame(sdk::set_tls(TLS + 16), 0)), Done::Return(0));
    assert_eq!(run(&mut m, &frame(sdk::set_tls(0), 0)), Done::Return(0));
    assert_eq!(call(&mut m, &frame(sdk::set_tls(TLS + 32), 0)), 0);
    let (_, copies, pins, walks) = counts(&m);
    assert_eq!((copies, pins), (0, 3));
    assert!(walks >= 2);
    assert_eq!(shape(&m, MAIN), Some((1, 1, false)));
}

#[test]
fn test_glue_exit_releases_guard_and_pin_first() {
    let mut m = model();
    assert_eq!(run(&mut m, &frame(sdk::set_tls(TLS + 16), 0)), Done::Return(0));
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        call(&mut m, &frame(sdk::exit(-5), 0))
    }));
    let payload = caught.expect_err("a sealed thread exit leaves the process");
    assert_eq!(payload.downcast_ref::<Exited>().map(|e| e.0), Some(-5));
    assert_eq!(shape(&m, MAIN).map(|s| s.2), Some(true));
    let table = m.0.table.borrow();
    assert!(table.as_ref().unwrap().group(MAIN.pid, MAIN.pid_generation).unwrap().drained());
    drop(table);
    // Stage E5b: a thread exit with valid registers is pinned too (its
    // control word is walked under G1 when it has one): set-TLS and exit.
    let (_, copies, pins, _) = counts(&m);
    assert_eq!((copies, pins), (0, 2));
}
