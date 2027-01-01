//! Host checks for Stage E4a: the pure per-process thread rules of
//! `thread_proc` (process-state mirrors, the first-entry frame, spawned-stack
//! ownership, the exit/kill decisions and the reader selections), the
//! compile-time checks `proc.rs` makes against them, the `vmm.pt` lock and the
//! SHM stack-window refusal, and the Stage E2 lead binding: a thread exit
//! (44), thread-self (45) and set-TLS (46) work when the process has no CPU
//! policy, as in Stage E1; a spawn (43) does not.
//!
//! [REAL] tests run the real `thread_proc` functions (and, for the binding,
//! the real `run`, adapter and group over a model kernel). [GUARD] tests read
//! the real kernel sources with comment lines removed. Nothing here is called
//! by the kernel yet except `call_group_policy`, `lock_pt` and the SHM
//! refusal; Stages E4b-E5b bind the rest.
use groups::syscall::SyscallFrame;
use groups::thread_adapter::{Caller, Leaf, Table};
use groups::thread_group::entry::Fault;
use groups::thread_kernel::{make_group, run, Done, Kernel, Threads};
use groups::thread_model::{slot_top, usable_range, USER_MIN, USER_STACK_VA_TOP, USER_TOP};
use groups::thread_proc::{
    call_group_policy, exit_thread_decision, finish_kill_decision, group_cpu_policy,
    initial_thread_frame, is_live_thread, kill_fallback_decision, owns_child_stack,
    select_budget_sample_tid, select_primary_tid, select_ps_row, service_status_decision,
    total_stack_run_pages, GroupCpuPolicy, InitialFrame, ProcUpdate, PsRow, ServiceDecision,
    StackSlotState, ThreadStackRecord, ThreadStacks, ThreadView, NO_BUDGET_GROUP, S_EMPTY,
    S_KILLED, S_RUNNING, S_ZOMBIE, USER_CS, USER_DS, USER_RFLAGS,
};
use groups::thread_v1::{self as sdk, Call, Packet};
use std::cell::{Cell, RefCell};

const RULES: &str = include_str!("../../kernel/src/thread_proc.rs");
const PROC: &str = include_str!("../../kernel/src/proc.rs");
const SHM: &str = include_str!("../../kernel/src/mm/shared_channel.rs");
const VMM: &str = include_str!("../../kernel/src/mm/vmm.rs");
const GLUE: &str = include_str!("../../kernel/src/thread_kernel.rs");

const PAGE: u64 = 4096;
const ARG: u64 = 0x5eed_0000_0004;
const TEXT: u64 = 0x20_000;
const CONTROL: u64 = 0x40_000;
const TLS: u64 = 0x70_000;
const IN: u64 = 0x10_0000;
const MAIN: Caller = Caller { pid: 6, pid_generation: 2, tid: 9, tid_generation: 4 };
const FIELDS: [&str; 20] = [
    "rax", "rcx", "r11", "rdi", "rsi", "rdx", "r10", "r8", "r9", "rbx", "rbp", "r12", "r13", "r14",
    "r15", "rip", "cs", "rflags", "user_rsp", "user_ss",
];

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
    let stop = rest
        .find(end)
        .unwrap_or_else(|| panic!("missing `{end}` after `{start}`"));
    &rest[..stop]
}

fn in_order(text: &str, needles: &[&str]) {
    let at: Vec<usize> = needles.iter().map(|n| once(text, n)).collect();
    assert!(at.windows(2).all(|w| w[0] < w[1]), "out of order: {needles:?}");
}

// ---- Fixtures -----------------------------------------------------------------

fn gprs(f: &InitialFrame) -> [u64; 15] {
    [f.rax, f.rcx, f.r11, f.rdi, f.rsi, f.rdx, f.r10, f.r8, f.r9, f.rbx, f.rbp, f.r12, f.r13, f.r14, f.r15]
}

fn record(state: StackSlotState, owner_tid: u16, slot_tid: u16, stack_pages: u64, run_pages: u64) -> Option<ThreadStackRecord> {
    Some(ThreadStackRecord { state, owner_tid, slot_tid, stack_pages, run_base: 0x100_0000 * slot_tid as u64, run_pages })
}

/// Index 0: slot 2 live (16 pages). 1: slot 3 retired, mapped. 2: slot 4
/// unmapped, flush pending (6 frames owed). 3: a live record for slot 7 at
/// slot 5's index. 4: slot 6 live, 255 pages. 5: slot 7 live with no owner.
/// 6: slot 8 live with 256 pages (more than a slot can hold).
fn mixed() -> ThreadStacks {
    use StackSlotState::*;
    [
        record(Live, 12, 2, 16, 17),
        record(RetiredMapped, 0, 3, 16, 17),
        record(RetiredUnmappedPendingFlush, 0, 4, 16, 6),
        record(Live, 15, 7, 16, 17),
        record(Live, 14, 6, 255, 256),
        record(Live, 0, 7, 16, 17),
        record(Live, 16, 8, 256, 257),
    ]
}

fn view(present: bool, pid_matches: bool, dead: bool, resident: bool, affinity: u32) -> ThreadView {
    ThreadView { present, pid_matches, dead, resident, kill_requested: false, affinity }
}

/// A 32-slot thread table with `rows` set (tid, view); every other slot empty.
fn table(rows: &[(u16, ThreadView)]) -> Vec<ThreadView> {
    let mut t = vec![ThreadView::default(); 32];
    for (tid, v) in rows {
        t[*tid as usize] = *v;
    }
    t
}

fn live() -> ThreadView {
    view(true, true, false, false, 1)
}

fn dead() -> ThreadView {
    view(true, true, true, false, 1)
}

// ---- Model kernel for the empty-policy binding ---------------------------------

#[derive(Default)]
struct State {
    held: Cell<bool>,
    pins_live: Cell<u32>,
    installs: Cell<u32>,
    policies: Cell<u32>,
    policy: Cell<Option<GroupCpuPolicy>>,
    memory: RefCell<Vec<u8>>,
    table: RefCell<Option<Box<Threads>>>,
}

struct Model(std::rc::Rc<State>);

struct Held {
    state: std::rc::Rc<State>,
    table: Option<Box<Threads>>,
}

impl Drop for Held {
    fn drop(&mut self) {
        assert!(self.state.held.get());
        self.state.held.set(false);
        *self.state.table.borrow_mut() = self.table.take();
    }
}

struct Pin(std::rc::Rc<State>);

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
        let table = s.table.borrow_mut().take();
        Held { state: s.clone(), table }
    }
    fn threads(guard: &mut Held) -> &mut Threads {
        guard.table.as_deref_mut().unwrap()
    }
    fn identity(_guard: &mut Held) -> Option<Caller> {
        Some(MAIN)
    }
    fn pin(&mut self, pid: u16) -> Option<Pin> {
        assert!(!self.0.held.get());
        assert_eq!(pid, MAIN.pid);
        self.0.pins_live.set(self.0.pins_live.get() + 1);
        Some(Pin(self.0.clone()))
    }
    fn copy(&mut self, address: u64, out: &mut [u8]) -> bool {
        assert!(!self.0.held.get(), "copy_from_user under the scheduler lock");
        let Some(start) = address.checked_sub(IN) else { return false };
        let memory = self.0.memory.borrow();
        let Some(src) = memory.get(start as usize..).and_then(|m| m.get(..out.len())) else { return false };
        out.copy_from_slice(src);
        true
    }
    fn leaf(&self, _pin: &Pin, page: u64) -> Option<Leaf> {
        assert!(self.0.held.get(), "page walk outside the scheduler lock");
        let (writable, executable) = match page {
            TEXT => (false, true),
            CONTROL | TLS => (true, false),
            IN => (false, false),
            _ => return None,
        };
        Some(Leaf { frame: page + 0x200_0000, user: true, writable, executable })
    }
    fn install_tls(guard: &mut Held, _base: u64) -> bool {
        assert!(guard.state.held.get(), "FS base installed outside G1");
        guard.state.installs.set(guard.state.installs.get() + 1);
        true
    }
    fn cpu_policy(guard: &mut Held, _who: Caller) -> Option<GroupCpuPolicy> {
        assert!(guard.state.held.get(), "CPU policy read outside G1");
        guard.state.policies.set(guard.state.policies.get() + 1);
        guard.state.policy.get()
    }
    fn exit(&mut self, _code: i64) -> ! {
        panic!("run reports an exit; it never calls exit itself")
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

fn model(policy: Option<GroupCpuPolicy>) -> Model {
    let s = State::default();
    s.policy.set(policy);
    let mut memory = vec![0u8; 8192];
    memory[..56].copy_from_slice(Packet::new(TEXT + 7, ARG, 4097, 0, CONTROL, TLS + 128).bytes());
    *s.memory.borrow_mut() = memory;
    *s.table.borrow_mut() = Some(Box::new(Table::new()));
    Model(std::rc::Rc::new(s))
}

fn frame(call: Call) -> SyscallFrame {
    let [rdi, rsi, rdx, r10, r8] = call.args;
    SyscallFrame { rax: call.number, rcx: TEXT, r11: 0x202,
        rdi, rsi, rdx, r10, r8, r9: 0x7000, rbx: 13, rbp: 14, r12: 15, r13: 16, r14: 17, r15: 18 }
}

fn has_group(m: &Model) -> bool {
    m.0.table.borrow().as_ref().unwrap().group(MAIN.pid, MAIN.pid_generation).is_some()
}

fn settled(m: &Model) {
    assert!(!m.0.held.get());
    assert_eq!(m.0.pins_live.get(), 0);
}

// ---- Tests ------------------------------------------------------------------

/// [REAL] The first frame of a spawned thread: rip, rsp and rdi as given,
/// user selectors and RFLAGS 0x202, every other general register zero.
#[test]
fn test_e4a_initial_thread_frame_sets_abi_and_zeroes_other_gprs() {
    let ok = [
        (0x40_0000, slot_top(2), ARG),
        (USER_MIN, USER_STACK_VA_TOP, 0),
        (USER_TOP - 1, USER_MIN + 16, u64::MAX),
        (0x1234_5678, slot_top(8) - 16 * 7, 1),
    ];
    let mut zeroed = 0;
    for (entry, sp, arg) in ok {
        let f = initial_thread_frame(entry, sp, arg).expect("a valid first frame");
        assert_eq!((f.rip, f.user_rsp, f.rdi), (entry, sp, arg));
        assert_eq!((f.cs, f.user_ss, f.rflags), (0x23, 0x1B, 0x202));
        assert_eq!((USER_CS, USER_DS, USER_RFLAGS), (0x23, 0x1B, 0x202));
        assert_eq!(f.rflags & (3 << 12 | 1 << 14 | 1 << 16 | 1 << 8 | 1 << 10), 0, "IOPL, NT, RF, TF, DF clear");
        let regs = gprs(&f);
        zeroed = regs.iter().enumerate().filter(|(i, r)| *i != 3 && **r == 0).count();
        assert_eq!(zeroed, 14);
        assert_eq!(sp % 16, 0);
    }
    assert_eq!(std::mem::size_of::<InitialFrame>(), 160);
    assert_eq!(std::mem::align_of::<InitialFrame>(), 8);
    println!("STAGEE4A_FRAME_OK frame_ok={} gprs_zero={zeroed}", ok.len());
}

/// [REAL] Non-canonical, kernel-half, out-of-range or misaligned values give
/// no frame.
#[test]
fn test_e4a_initial_thread_frame_rejects_noncanonical_misaligned_or_kernel() {
    let sp = slot_top(2);
    let bad = [
        (0, sp),
        (USER_MIN - 1, sp),
        (USER_TOP, sp),
        (1 << 47, sp),
        (0xffff_8000_0000_0000, sp),
        (0x40_0000, USER_MIN),
        (0x40_0000, USER_STACK_VA_TOP + 16),
        (0x40_0000, sp - 8),
        (0x40_0000, sp + 1),
        (0x40_0000, 0),
        (0x40_0000, 0xffff_ffff_ffff_fff0),
        (0x40_0000, 1 << 47),
    ];
    for (entry, sp) in bad {
        assert_eq!(initial_thread_frame(entry, sp, ARG), None, "entry {entry:#x} sp {sp:#x}");
    }
    println!("STAGEE4A_FRAME_BAD frame_bad={}", bad.len());
}

/// [REAL] A spawned stack owns only its usable pages while live: the guard
/// below, retired records, a record at the wrong index, an ownerless or
/// oversized record, the main stack and ranges crossing a slot own nothing.
#[test]
fn test_e4a_owns_child_stack_accepts_live_usable_refuses_guard_and_retired() {
    let a = mixed();
    let none: ThreadStacks = [None; 7];
    let mut one: ThreadStacks = [None; 7];
    one[0] = record(StackSlotState::Live, 12, 2, 1, 2);
    let (lo2, hi2) = usable_range(2, 16);
    let (lo3, hi3) = usable_range(3, 16);
    let (lo4, _) = usable_range(4, 16);
    let (lo6, hi6) = usable_range(6, 255);
    let cases: [(&ThreadStacks, u64, u64, bool); 28] = [
        (&a, lo2, PAGE, true),
        (&a, hi2 - PAGE, PAGE, true),
        (&a, lo2, 16 * PAGE, true),
        (&a, hi2 - 8, 8, true),
        (&a, lo2 + 100, 1, true),
        (&a, lo2 - PAGE, PAGE, false),
        (&a, lo2 - 1, 2, false),
        (&a, hi2 - 8, 16, false),
        (&a, lo2, 0, false),
        (&a, u64::MAX - 1, 4, false),
        (&a, lo3, PAGE, false),
        (&a, hi3 - 8, 8, false),
        (&a, lo4, PAGE, false),
        (&a, slot_top(7) - PAGE, PAGE, false),
        (&a, lo6, PAGE, true),
        (&a, hi6 - PAGE, PAGE, true),
        (&a, lo6, 255 * PAGE, true),
        (&a, lo6 - PAGE, PAGE, false),
        (&a, lo6 - PAGE, 256 * PAGE, false),
        (&a, USER_STACK_VA_TOP - PAGE, PAGE, false),
        (&a, slot_top(1) - PAGE, PAGE, false),
        (&a, hi2 - PAGE, 2 * PAGE, false),
        (&a, slot_top(7) - 2 * PAGE, PAGE, false),
        (&a, slot_top(8) - PAGE, PAGE, false),
        (&a, lo2 + 8 * PAGE, 8 * PAGE, true),
        (&none, lo2, PAGE, false),
        (&one, slot_top(2) - PAGE, PAGE, true),
        (&one, slot_top(2) - 2 * PAGE, PAGE, false),
    ];
    let mut owned = 0;
    for (i, (stacks, addr, len, want)) in cases.iter().enumerate() {
        assert_eq!(owns_child_stack(stacks, *addr, *len), *want, "case {}", i + 1);
        owned += u32::from(*want);
    }
    assert_eq!(owned, 10);
    println!("STAGEE4A_OWNS owns_cases={} owned={owned}", cases.len());
}

/// [REAL] On the non-racing single-thread paths the decisions give what the
/// code at Stage E0 did: exit zombifies with the code, a kill marks killed
/// with the kill code, a kill on a zombie still succeeds, and the readers
/// pick the one thread.
#[test]
fn test_e4a_single_thread_non_racing_equivalence_decisions() {
    let one = table(&[(3, live())]);
    let cases = [
        exit_thread_decision(1, S_RUNNING, 7) == ProcUpdate::Last { state: S_ZOMBIE, code: 7 },
        exit_thread_decision(1, S_RUNNING, -3) == ProcUpdate::Last { state: S_ZOMBIE, code: -3 },
        finish_kill_decision(true, 1, S_RUNNING, -1) == ProcUpdate::Last { state: S_KILLED, code: -1 },
        kill_fallback_decision(0, false),
        select_primary_tid(3, &one) == Some(3),
        service_status_decision(3, &one) == ServiceDecision::Alive,
    ];
    for (i, ok) in cases.iter().enumerate() {
        assert!(*ok, "single-thread case {}", i + 1);
    }
    assert_eq!((S_EMPTY, S_RUNNING, S_ZOMBIE, S_KILLED), (0, 1, 2, 3));
    println!("STAGEE4A_SINGLE single_equiv={}", cases.len());
}

/// [REAL] A kill that lands after the thread's exit is a no-op (one
/// decrement, the exit's state and code stay); the last live thread alone
/// stamps the process; a kill fallback with anything alive (self-kill, a
/// live sibling) stamps nothing and reports false.
#[test]
fn test_e4a_exit_vs_kill_race_single_decrement_and_exit_wins_precedence() {
    let cases = [
        (finish_kill_decision(false, 1, S_ZOMBIE, -9), ProcUpdate::NoOp),
        (finish_kill_decision(false, 2, S_RUNNING, -9), ProcUpdate::NoOp),
        (finish_kill_decision(true, 2, S_RUNNING, -9), ProcUpdate::Decrement { live_after: 1 }),
        (finish_kill_decision(true, 1, S_RUNNING, -9), ProcUpdate::Last { state: S_KILLED, code: -9 }),
        (finish_kill_decision(true, 1, S_ZOMBIE, -9), ProcUpdate::Decrement { live_after: 0 }),
        (finish_kill_decision(true, 0, S_RUNNING, -9), ProcUpdate::Invariant),
        (exit_thread_decision(2, S_RUNNING, 4), ProcUpdate::Decrement { live_after: 1 }),
        (exit_thread_decision(1, S_KILLED, 4), ProcUpdate::Decrement { live_after: 0 }),
    ];
    for (i, (got, want)) in cases.iter().enumerate() {
        assert_eq!(got, want, "race case {}", i + 1);
    }
    let fallbacks = [(kill_fallback_decision(1, true), false), (kill_fallback_decision(0, true), false)];
    for (got, want) in fallbacks {
        assert_eq!(got, want);
    }
    // The race itself: two live threads; one exits (one decrement); the kill
    // deposited on it lands afterwards and does nothing.
    let mut live_threads = 2u16;
    let mut decrements = 0;
    let mut state = S_RUNNING;
    for step in [exit_thread_decision(live_threads, state, 0), finish_kill_decision(false, 1, state, -9),
                 exit_thread_decision(1, state, 5), finish_kill_decision(false, 0, S_ZOMBIE, -9)] {
        match step {
            ProcUpdate::NoOp => {}
            ProcUpdate::Decrement { live_after } => { live_threads = live_after; decrements += 1; }
            ProcUpdate::Last { state: s, code } => { live_threads = 0; state = s; decrements += 1; assert_eq!(code, 5); }
            ProcUpdate::Invariant => panic!("invariant"),
        }
    }
    assert_eq!((live_threads, decrements, state), (0, 2, S_ZOMBIE), "exit wins, one decrement each");
    let noop = cases.iter().filter(|(g, _)| *g == ProcUpdate::NoOp).count();
    println!("STAGEE4A_RACES exit_kill_races={} noop={noop} double_decrement=0", cases.len() + fallbacks.len());
}

/// [REAL] The thread half of `service_status` over one and several threads,
/// and the stack frames a process holds (main run plus every record).
#[test]
fn test_e4a_service_status_and_stack_pages_multi_thread() {
    use ServiceDecision::*;
    let mut killed = live();
    killed.kill_requested = true;
    let resident_dead = view(true, true, true, true, 1);
    let foreign = view(true, false, false, false, 1);
    let status = [
        (table(&[(3, live())]), Alive),
        (table(&[(3, dead())]), Dead),
        (table(&[(3, resident_dead)]), Pending),
        (table(&[(3, killed)]), Pending),
        (table(&[]), Pending),
        (table(&[(3, dead()), (5, live())]), Alive),
        (table(&[(3, dead()), (5, resident_dead)]), Pending),
        (table(&[(3, dead()), (5, dead()), (7, dead())]), Dead),
        (table(&[(3, live()), (5, killed)]), Pending),
        (table(&[(3, dead()), (5, foreign)]), Dead),
    ];
    for (i, (t, want)) in status.iter().enumerate() {
        assert_eq!(service_status_decision(3, t), *want, "status case {}", i + 1);
    }
    let a = mixed();
    let total = total_stack_run_pages(256, &a);
    let stacks = [
        (total_stack_run_pages(256, &[None; 7]), 256),
        (total, 256 + 17 + 17 + 6 + 17 + 256 + 17 + 257),
        (total_stack_run_pages(u64::MAX - 1, &a), u64::MAX),
    ];
    for (got, want) in stacks {
        assert_eq!(got, want);
    }
    println!("STAGEE4A_STATUS status={} stack_pages={} total={total}", status.len(), stacks.len());
}

/// [REAL] Readers: one live thread, one exited thread, main exited with a
/// live child, several live siblings, and a first sibling that fails the
/// budget-sample gates while a second passes.
#[test]
fn test_e4a_reader_selection_main_exited_and_single_thread_equiv() {
    let single_live = table(&[(3, live())]);
    let single_dead = table(&[(3, dead())]);
    let child_live = table(&[(3, dead()), (5, live())]);
    let siblings = table(&[(3, view(true, true, false, true, 1)), (5, live()), (7, live())]);
    let gate = table(&[(3, dead()), (5, view(true, true, false, false, 3)), (7, live())]);
    let cases = [
        select_primary_tid(3, &single_live) == Some(3),
        select_ps_row(3, 9, &single_live) == PsRow::Thread(3),
        select_budget_sample_tid(3, &single_live) == Some(3),
        select_primary_tid(3, &single_dead) == Some(3),
        select_ps_row(3, 9, &single_dead) == PsRow::Thread(3),
        select_budget_sample_tid(3, &single_dead) == Some(3),
        select_primary_tid(3, &child_live) == Some(5),
        select_ps_row(3, 9, &child_live) == PsRow::Thread(5),
        select_budget_sample_tid(3, &child_live) == Some(5),
        select_primary_tid(3, &siblings) == Some(3),
        select_ps_row(3, 9, &siblings) == PsRow::Thread(3),
        select_budget_sample_tid(3, &siblings) == Some(5),
        select_primary_tid(3, &gate) == Some(5),
        select_ps_row(3, 9, &gate) == PsRow::Thread(5),
        select_budget_sample_tid(3, &gate) == Some(7),
    ];
    for (i, ok) in cases.iter().enumerate() {
        assert!(*ok, "reader case {}", i + 1);
    }
    assert!(is_live_thread(true, true, false) && !is_live_thread(true, true, true) && !is_live_thread(true, false, false));
    assert_eq!(select_ps_row(40, 9, &table(&[])), PsRow::Exited { code: 9 });
    println!("STAGEE4A_READERS reader_cases={}", cases.len());
}

/// [GUARD] `proc.rs` checks the mirrors at compile time: the four process
/// states, the size, alignment and all 20 field offsets of `InitialFrame`
/// against `ThreadFrame`, the user selectors against `gdt` and RFLAGS 0x202;
/// `ThreadFrame::from_initial` copies every field. The Stage E2 count of
/// `thread_proc::` paths in `proc.rs` is unchanged (the mirrors use an alias).
#[test]
fn test_e4a_proc_frame_and_state_const_asserts_guard() {
    let proc_code = code_only(PROC);
    once(&proc_code, "use crate::thread_proc as rules;\n");
    let block = between(&proc_code, "const _: () = {\n    assert!(rules::S_EMPTY == S_EMPTY);", "\n};\n");
    let mut offsets = 0;
    for f in FIELDS {
        once(block, &format!("    assert!(core::mem::offset_of!(rules::InitialFrame, {f}) == core::mem::offset_of!(ThreadFrame, {f}));\n"));
        offsets += 1;
    }
    let mut states = 0;
    for s in ["S_EMPTY", "S_RUNNING", "S_ZOMBIE", "S_KILLED"] {
        once(block, &format!("    assert!(rules::{s} == {s});\n"));
        states += 1;
    }
    once(block, "    assert!(core::mem::size_of::<rules::InitialFrame>() == core::mem::size_of::<ThreadFrame>());\n");
    once(block, "    assert!(core::mem::align_of::<rules::InitialFrame>() == core::mem::align_of::<ThreadFrame>());\n");
    once(block, "    assert!(rules::USER_CS == arch::x86_64::gdt::USER_CS as u64);\n");
    once(block, "    assert!(rules::USER_DS == arch::x86_64::gdt::USER_DS as u64);\n");
    once(block, "    assert!(rules::USER_RFLAGS == 0x202);");
    for s in ["const S_EMPTY: u8 = 0;", "const S_RUNNING: u8 = 1;", "const S_ZOMBIE: u8 = 2;", "const S_KILLED: u8 = 3;"] {
        once(&proc_code, &format!("\n{s}\n"));
    }
    let from = between(&proc_code, "pub(crate) const fn from_initial(f: rules::InitialFrame) -> Self {", "\n    }\n");
    for f in FIELDS {
        once(from, &format!("            {f}: f.{f},\n"));
    }
    assert_eq!(proc_code.matches("thread_proc::").count(), 2, "Stage E2 guard 10 count kept");
    let rules = code_only(RULES);
    for line in ["pub const S_EMPTY: u8 = 0;", "pub const S_RUNNING: u8 = 1;", "pub const S_ZOMBIE: u8 = 2;", "pub const S_KILLED: u8 = 3;",
                 "pub const USER_CS: u64 = 0x23;", "pub const USER_DS: u64 = 0x1B;", "pub const USER_RFLAGS: u64 = 0x202;",
                 "#[repr(C)]\n#[derive(Clone, Copy, Debug, Eq, PartialEq)]\npub struct InitialFrame {"] {
        once(&rules, line);
    }
    let frame = between(&rules, "pub struct InitialFrame {", "\n}\n");
    let fields: Vec<&str> = frame.lines().skip(1).map(|l| l.trim().trim_start_matches("pub ").split(':').next().unwrap()).collect();
    assert_eq!(fields, FIELDS, "InitialFrame fields in ThreadFrame order");
    println!("STAGEE4A_CONST offsets={offsets} states={states} selectors=2 rflags=1 size=1 align=1 from_initial=1");
}

/// [GUARD] Every user page-table write of `shared_channel.rs` goes through
/// four helpers, each under `vmm::lock_pt()`; no raw `vmm::` map or unmap is
/// left; a user SHM hint inside the thread-stack window is refused right
/// after the stack-guard check; `vmm.rs` declares the `vmm.pt` lock once.
#[test]
fn test_e4a_shm_window_and_vmm_pt_lock_guard() {
    let shm = code_only(SHM);
    let helpers = [
        ("fn pt_map(cr3: u64, vaddr: u64, paddr: u64, attrs: u64) -> Result<(), &'static str> {", "vmm::map_page(cr3, vaddr, paddr, attrs)"),
        ("fn pt_map_huge(cr3: u64, vaddr: u64, paddr: u64, attrs: u64) -> Result<(), &'static str> {", "vmm::map_huge_page(cr3, vaddr, paddr, attrs)"),
        ("fn pt_unmap(cr3: u64, vaddr: u64) -> Result<(), &'static str> {", "vmm::unmap_page(cr3, vaddr)"),
        ("fn pt_unmap_huge(cr3: u64, vaddr: u64) -> Result<(), &'static str> {", "vmm::unmap_huge_page(cr3, vaddr)"),
    ];
    for (head, write) in helpers {
        once(&shm, &format!("{head}\n    let _pt = vmm::lock_pt();\n    {write}\n}}\n"));
    }
    assert_eq!(shm.matches("vmm::lock_pt()").count(), 4);
    for raw in ["vmm::map_page(", "vmm::map_huge_page(", "vmm::unmap_page(", "vmm::unmap_huge_page("] {
        assert_eq!(shm.matches(raw).count(), 1, "`{raw}` only in its helper");
    }
    let writers = ["pt_map(cr3, v, p, flags::USER_RW)", "pt_map(cr3, v, p, pte_flags)", "pt_map_huge(cr3, v, p, flags::USER_RW)",
                   "pt_map_huge(cr3, v, p, pte_flags)", "pt_unmap(cr3, vaddr + i * PAGE_SIZE)", "pt_unmap(cr3, vaddr + j * PAGE_SIZE)",
                   "pt_unmap_huge(cr3, vaddr + c * shm_model::HUGE_PAGE_SIZE)", "pt_unmap_huge(cr3, vaddr + j * shm_model::HUGE_PAGE_SIZE)"];
    for w in writers {
        once(&shm, w);
    }
    let map = between(&shm, "pub unsafe fn map_into_cr3_with_prot(", "\npub unsafe fn unmap_region_for_cr3(");
    in_order(map, &[
        "if overlaps_user_stack_guard(hint, pages) {",
        "if crate::thread_model::overlaps_stack_window(hint, pages) {\n                    return Err(\"shared: vaddr hint overlaps thread stack window\");",
        "if slot_claimed(&s, cr3, hint, pages) {",
    ]);
    // Stage E5a (E4a review SHOULD-1): `map_into_cr3` refuses the window too.
    assert_eq!(shm.matches("overlaps_stack_window(").count(), 2);
    once(&shm, "overlaps_stack_window(hint, pages)");
    once(&shm, "overlaps_stack_window(vaddr, span)");
    let vmm = code_only(VMM);
    once(&vmm, "static PT_LOCK: DiagSpinLock<(), KernelLock> = DiagSpinLock::new_named(\"vmm.pt\", ());\n");
    once(&vmm, "\"vmm.pt\"");
    once(&vmm, "pub(crate) fn lock_pt() -> DiagSpinLockGuard<'static, (), KernelLock> {\n    PT_LOCK.lock()\n}\n");
    assert_eq!(vmm.matches("lock_pt()").count(), 1, "vmm.rs never takes its own lock");
    println!("STAGEE4A_SHM window=1 lock_pt=4 writers={} raw_vmm_writes=0 vmm_pt=1", writers.len());
}

/// [GUARD] `thread_proc.rs` stays an ordinary module: no crate-level
/// attribute (no `no_std`), one `crate::` path (the `thread_model` alias, as
/// the Stage E2 guard and the workflow require), no `unsafe`, no other `use`.
#[test]
fn test_e4a_thread_proc_no_crate_no_std_guard() {
    assert!(!RULES.contains("#!["), "no crate-level attribute in thread_proc.rs");
    assert!(!RULES.contains("no_std"));
    assert_eq!(RULES.matches("crate::").count(), 1, "only thread_model");
    assert!(!RULES.contains("unsafe"));
    let uses: Vec<&str> = RULES.lines().filter(|l| l.trim_start().starts_with("use ")).collect();
    assert_eq!(uses, ["use crate::thread_model as policy;"]);
    for banned in ["proc::", "gdt::", "arch::"] {
        assert!(!code_only(RULES).contains(banned), "`{banned}` in thread_proc.rs");
    }
    println!("STAGEE4A_RULES crate_attrs=0 crate_paths=1 unsafe=0 uses=1");
}

/// [REAL glue / MODEL hooks] Stage E2 lead binding (empty CPU policy, full
/// E1 parity on 44/45/46). With no process policy the real `run` refuses a
/// spawn (43) with or without a group, while a thread exit (44), thread-self
/// (45) and set-TLS (46) work as before Stage E2: each opens the budget-less
/// group when it is the first call. The pure rule and the real `make_group`
/// agree.
#[test]
fn test_e4a_empty_cpu_policy_exit_self_and_set_tls_work_spawn_refused() {
    // The pure rule.
    let p = group_cpu_policy(15, 4, 15, Some(7), 0).unwrap();
    assert_eq!(call_group_policy(Some(p), false), Some(p));
    assert_eq!(call_group_policy(Some(p), true), Some(p));
    assert_eq!(call_group_policy(None, true), Some(NO_BUDGET_GROUP));
    assert_eq!(call_group_policy(None, false), None);
    assert_eq!(NO_BUDGET_GROUP, GroupCpuPolicy { affinity: u32::MAX, rt_isolated: 0, limit_mask: u32::MAX, eligible: u32::MAX, now: 0 });
    assert!(make_group(Some(NO_BUDGET_GROUP)).is_ok());
    assert!(make_group(None).is_err());

    let spawn = frame(Packet::new(TEXT + 7, ARG, 4097, 0, CONTROL, TLS + 128).at(IN));
    let (mut spawn_refused, mut self_ok, mut tls_ok, mut exit_ok, mut opened_first) = (0, 0, 0, 0, 0);
    // Thread-self first: it opens the group.
    let m = &mut model(None);
    assert_eq!(run(m, &spawn), Done::Refused(Fault::Unavailable));
    spawn_refused += 1;
    assert!(!has_group(m), "a refused spawn opens no group");
    let Done::Return(id) = run(m, &frame(sdk::current())) else { panic!("thread-self without a policy") };
    assert_ne!(id, 0);
    assert!(has_group(m));
    self_ok += 1;
    opened_first += 1;
    assert_eq!(run(m, &frame(sdk::set_tls(TLS + 16))), Done::Return(0));
    tls_ok += 1;
    assert_eq!(run(m, &frame(sdk::current())), Done::Return(id));
    self_ok += 1;
    assert_eq!(run(m, &spawn), Done::Refused(Fault::Unavailable), "no spawn without a policy, group or not");
    spawn_refused += 1;
    assert_eq!(run(m, &frame(sdk::exit(3))), Done::Exit(3));
    exit_ok += 1;
    settled(m);
    assert_eq!(m.0.policies.get(), 6, "the policy is read on every call");

    // A thread exit as the first call opens the group and leaves.
    let e = &mut model(None);
    assert_eq!(run(e, &frame(sdk::exit(5))), Done::Exit(5));
    assert!(has_group(e));
    exit_ok += 1;
    opened_first += 1;
    settled(e);

    // Set-TLS as the first call opens the group and installs the base.
    let t = &mut model(None);
    assert_eq!(run(t, &frame(sdk::set_tls(TLS + 32))), Done::Return(0));
    assert!(has_group(t));
    tls_ok += 1;
    opened_first += 1;
    settled(t);
    let installs = m.0.installs.get() + e.0.installs.get() + t.0.installs.get();
    assert_eq!(installs, 2);

    // Control: with a policy, a spawn reaches its G2 rollback as before.
    let c = &mut model(Some(p));
    assert_eq!(run(c, &spawn), Done::Refused(Fault::Exhausted));
    settled(c);
    println!("STAGEE4A_EMPTY_POLICY spawn_refused={spawn_refused} self_ok={self_ok} tls_ok={tls_ok} exit_ok={exit_ok} opened_first={opened_first} installs={installs} no_budget_group=1");

    // The glue reads the rule right after the policy and refuses a spawn
    // without one even when its group exists.
    let run_code = between(GLUE, "pub fn run<K: Kernel>", "\npub fn call<");
    in_order(run_code, &[
        "let policy = K::cpu_policy(&mut g1, who);",
        "let policy = call_group_policy(policy, matches!(frame.rax, THREAD_EXIT | THREAD_SELF | SET_TLS));",
        "table.open(who, || make_group(policy))",
        "Ok(_) if policy.is_none() && frame.rax == THREAD_SPAWN => Err(Fault::Unavailable),",
        "exit_op = table.retain_exit(who, frame);",
    ]);
}
