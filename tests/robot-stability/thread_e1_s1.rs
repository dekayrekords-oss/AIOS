//! Host checks for Stage E1 over the real syscall 43-46 glue.
//!
//! Copy before pin: the one `copy_from_user` of a spawn runs with no
//! scheduler guard and no address-space pin. In the kernel a copy that takes
//! a page fault does not return to the glue, so a pin held across it would
//! never be dropped. `run`, `call`, `fetch`, the adapter and the group
//! lifecycle below are the real ones; the kernel is a model that records
//! every step and fails the test if a copy runs under the lock or a pin.
//!
//! S1: the types the syscall path holds stay under fixed ceilings (also
//! compile-time asserts in the glue), and `fetch` zeroes the scratch in
//! place. The compiled stack frames are checked by the workflow, not here.
//!
//! [REAL] tests run the real code. [GUARD] tests read the real kernel
//! sources with comment lines removed.
use groups::syscall::SyscallFrame;
use groups::thread_adapter::{fetch, Caller, Fetch, Leaf, ProcessService, Scratch, Table, UserCopy};
use groups::thread_group::entry::Fault;
use groups::thread_group::Group;
use groups::thread_kernel::{
    call, run, Done, Kernel, Threads, GROUP_MAX_BYTES, SCRATCH_BYTES, THREADS_MAX_BYTES,
};
use groups::thread_proc::{group_cpu_policy, GroupCpuPolicy};
use groups::thread_v1::{self as sdk, Call, Packet};
use std::cell::{Cell, RefCell};
use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
use std::rc::Rc;

const GLUE: &str = include_str!("../../kernel/src/thread_kernel.rs");
const ADAPTER: &str = include_str!("../../kernel/src/thread_adapter.rs");

const TEXT: u64 = 0x20_000;
const CONTROL: u64 = 0x40_000;
const TLS: u64 = 0x70_000;
const IN: u64 = 0x10_0000;
const ARG: u64 = 0x5eed_0000_0001;
const MAIN: Caller = Caller { pid: 5, pid_generation: 3, tid: 9, tid_generation: 7 };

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

// ---- The model kernel ------------------------------------------------------

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Step {
    Lock,
    Unlock,
    Copy,
    Pin,
    Unpin,
    Walk,
}

/// The modelled page fault inside `copy_from_user`. In the kernel it does
/// not return to the glue; here it unwinds out of `run`.
struct PageFault;

struct Exited(i64);

#[derive(Default)]
struct State {
    held: Cell<bool>,
    pins_live: Cell<u32>,
    pinnable: Cell<bool>,
    fault_in_copy: Cell<bool>,
    /// Set when the modelled fault fires. A pin dropped after it is one the
    /// kernel would never drop: it is counted as leaked.
    faulted: Cell<bool>,
    leaked: Cell<u32>,
    /// Pins live at each copy, in order.
    at_copy: RefCell<Vec<u32>>,
    steps: RefCell<Vec<Step>>,
    identity: Cell<Option<Caller>>,
    memory: RefCell<Vec<u8>>,
    space: RefCell<Vec<(u64, Leaf)>>,
    table: RefCell<Option<Box<Threads>>>,
}

impl State {
    fn step(&self, s: Step) {
        self.steps.borrow_mut().push(s);
    }
    fn count(&self, s: Step) -> usize {
        self.steps.borrow().iter().filter(|x| **x == s).count()
    }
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
        self.state.step(Step::Unlock);
        *self.state.table.borrow_mut() = self.table.take();
    }
}

struct Pin(Rc<State>);

impl Drop for Pin {
    fn drop(&mut self) {
        let s = &self.0;
        assert!(!s.held.get(), "a pin is dropped under the scheduler lock");
        if s.faulted.get() {
            s.leaked.set(s.leaked.get() + 1);
        }
        s.pins_live.set(s.pins_live.get() - 1);
        s.step(Step::Unpin);
    }
}

impl Kernel for Model {
    type Guard = Held;
    type Pin = Pin;
    fn lock(&mut self) -> Held {
        let s = &self.0;
        assert!(!s.held.get(), "the scheduler lock is taken twice");
        s.held.set(true);
        s.step(Step::Lock);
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
        s.pins_live.set(s.pins_live.get() + 1);
        s.step(Step::Pin);
        Some(Pin(s.clone()))
    }
    fn copy(&mut self, address: u64, out: &mut [u8]) -> bool {
        let s = &self.0;
        assert!(!s.held.get(), "copy_from_user under the scheduler lock");
        assert_eq!(out.len(), 56);
        s.at_copy.borrow_mut().push(s.pins_live.get());
        s.step(Step::Copy);
        if s.fault_in_copy.get() {
            s.faulted.set(true);
            resume_unwind(Box::new(PageFault));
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
        s.step(Step::Walk);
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
        group_cpu_policy(15, 4, 15, Some(7), 0)
    }
    fn exit(&mut self, code: i64) -> ! {
        assert!(!self.0.held.get(), "exit with the scheduler lock held");
        assert_eq!(self.0.pins_live.get(), 0, "exit with the address space pinned");
        resume_unwind(Box::new(Exited(code)))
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

fn packet() -> Packet {
    Packet::new(TEXT + 7, ARG, 4097, 0, CONTROL, TLS + 128)
}

fn frame(call: Call) -> SyscallFrame {
    let [rdi, rsi, rdx, r10, r8] = call.args;
    SyscallFrame { rax: call.number, rcx: TEXT, r11: 0x202,
        rdi, rsi, rdx, r10, r8, r9: 0x7000, rbx: 13, rbp: 14, r12: 15, r13: 16, r14: 17, r15: 18 }
}

/// No guard and no pin left over.
fn settled(m: &Model) {
    assert!(!m.0.held.get());
    assert_eq!(m.0.pins_live.get(), 0);
    assert_eq!(m.0.count(Step::Lock), m.0.count(Step::Unlock));
    assert_eq!(m.0.count(Step::Pin), m.0.count(Step::Unpin));
}

fn position(steps: &[Step], s: Step) -> usize {
    steps.iter().position(|x| *x == s).unwrap_or_else(|| panic!("no {s:?} in {steps:?}"))
}

// ---- Tests ------------------------------------------------------------------

/// [REAL] The ceilings hold for the real types, on the host as in the
/// compile-time asserts the kernel build evaluates.
#[test]
fn test_e1_type_sizes_within_budget() {
    let scratch = std::mem::size_of::<Scratch>();
    let group = std::mem::size_of::<Group<ProcessService>>();
    let threads = std::mem::size_of::<Threads>();
    assert_eq!((SCRATCH_BYTES, GROUP_MAX_BYTES, THREADS_MAX_BYTES), (8192, 5120, 196_608));
    assert_eq!(scratch, SCRATCH_BYTES, "the scratch is two pages");
    assert!(group <= GROUP_MAX_BYTES, "Group<ProcessService> is {group} B");
    assert!(threads <= THREADS_MAX_BYTES, "Threads is {threads} B");
    // One entry per process slot, each holding a whole group.
    assert!(threads >= 32 * group, "Threads {threads} B < 32 groups of {group} B");
    // The same ceilings are compile-time asserts in the glue.
    let code = code_only(GLUE);
    for line in [
        "pub const SCRATCH_BYTES: usize = 8192;\n",
        "pub const GROUP_MAX_BYTES: usize = 5120;\n",
        "pub const THREADS_MAX_BYTES: usize = 196_608;\n",
        "const _: () = assert!(core::mem::size_of::<Scratch>() == SCRATCH_BYTES);\n",
        "const _: () = assert!(SCRATCH_BYTES == 2 * PAGE_BYTES);\n",
        "const _: () = assert!(core::mem::size_of::<Group<ProcessService>>() <= GROUP_MAX_BYTES);\n",
        "const _: () = assert!(core::mem::size_of::<Threads>() <= THREADS_MAX_BYTES);\n",
    ] {
        once(&code, line);
    }
    println!("STAGEE1_SIZES scratch={scratch} group_max={GROUP_MAX_BYTES} threads_max={THREADS_MAX_BYTES} group_within=1 threads_within=1 const_asserts=4");
    // Measured on this host; not a control line.
    println!("E1_MEASURED_SIZES group={group} threads={threads}");
}

/// [REAL] `run` copies before it pins. A copy that faults leaves no pin.
#[test]
fn test_e1_copy_runs_without_aspace_pin_held() {
    // An accepted spawn: G0, the copy, the pin, G1 (walks), G2, unpin.
    let mut m = model();
    assert_eq!(run(&mut m, &frame(packet().at(IN))), Done::Refused(Fault::Exhausted));
    settled(&m);
    let steps = m.0.steps.borrow().clone();
    let copy = position(&steps, Step::Copy);
    let pin = position(&steps, Step::Pin);
    let walk = position(&steps, Step::Walk);
    assert_eq!(&steps[..copy], &[Step::Lock, Step::Unlock], "only G0 before the copy");
    assert_eq!(pin, copy + 1, "the pin directly after the copy");
    assert_eq!(steps[pin + 1], Step::Lock, "then G1");
    assert!(pin < walk, "every walk is pinned");
    assert_eq!(steps.last(), Some(&Step::Unpin), "the pin goes last, with no guard");
    assert_eq!((m.0.count(Step::Copy), m.0.count(Step::Pin), m.0.count(Step::Lock)), (1, 1, 3));
    let mut spawns = 1;
    for _ in 0..3 {
        assert_eq!(call(&mut m, &frame(packet().at(IN))), u64::MAX);
        spawns += 1;
    }
    settled(&m);
    assert_eq!((m.0.count(Step::Copy), m.0.count(Step::Pin)), (spawns, spawns));

    // The copy faults: nothing was pinned, so nothing leaks; the caller's
    // group was never opened, and the next call runs normally.
    let mut f = model();
    f.0.fault_in_copy.set(true);
    let caught = catch_unwind(AssertUnwindSafe(|| run(&mut f, &frame(packet().at(IN)))));
    let payload = caught.expect_err("the modelled fault does not return");
    assert!(payload.downcast_ref::<PageFault>().is_some());
    settled(&f);
    assert_eq!(f.0.steps.borrow().as_slice(), &[Step::Lock, Step::Unlock, Step::Copy]);
    let abort_pins_live = *f.0.at_copy.borrow().last().unwrap();
    let leaked = f.0.leaked.get();
    assert_eq!((abort_pins_live, leaked), (0, 0));
    let table = f.0.table.borrow();
    assert!(table.as_ref().unwrap().group(MAIN.pid, MAIN.pid_generation).is_none());
    drop(table);
    f.0.fault_in_copy.set(false);
    f.0.faulted.set(false);
    assert_eq!(run(&mut f, &frame(packet().at(IN))), Done::Refused(Fault::Exhausted));
    settled(&f);

    // No pin: the copy has run, the walk does not, and the spawn is Denied;
    // set-TLS copies nothing and is Denied too.
    let mut u = model();
    u.0.pinnable.set(false);
    assert_eq!(run(&mut u, &frame(packet().at(IN))), Done::Refused(Fault::Denied));
    assert_eq!(run(&mut u, &frame(sdk::set_tls(TLS))), Done::Refused(Fault::Denied));
    settled(&u);
    let unpinned = (u.0.count(Step::Copy), u.0.count(Step::Pin), u.0.count(Step::Walk));
    assert_eq!(unpinned, (1, 0, 0));

    // Calls that copy nothing still take no guard or pin out of order.
    let mut o = model();
    let Done::Return(owner) = run(&mut o, &frame(sdk::current())) else { panic!() };
    assert_ne!(owner, 0);
    assert_eq!(run(&mut o, &frame(sdk::set_tls(TLS + 16))), Done::Return(0));
    let mut bad = packet().at(IN);
    bad.args[1] = 57;
    assert_eq!(run(&mut o, &frame(bad)), Done::Refused(Fault::Invalid));
    let exit = catch_unwind(AssertUnwindSafe(|| call(&mut o, &frame(sdk::exit(3)))));
    assert_eq!(exit.expect_err("a sealed exit leaves").downcast_ref::<Exited>().map(|e| e.0), Some(3));
    settled(&o);
    assert_eq!(o.0.count(Step::Copy), 0);

    let mut copies = Vec::new();
    for s in [&m, &f, &u, &o] {
        copies.extend(s.0.at_copy.borrow().iter().copied());
    }
    let copy_pins_live = copies.iter().copied().max().unwrap();
    println!(
        "STAGEE1_S1 scratch={} group_max={GROUP_MAX_BYTES} threads_max={THREADS_MAX_BYTES} copy_pins_live={copy_pins_live} abort_pins_live={abort_pins_live}",
        std::mem::size_of::<Scratch>()
    );
    println!(
        "STAGEE1_COPY_FIRST spawns={spawns} copies={} faults=1 leaked={leaked} unpinned_copies={} unpinned_pins={} unpinned_walks={}",
        copies.len(), unpinned.0, unpinned.1, unpinned.2
    );
}

struct Writer(u32);

impl UserCopy for Writer {
    fn copy(&mut self, _address: u64, out: &mut [u8]) -> bool {
        self.0 += 1;
        out.fill(0x5a);
        true
    }
}

/// [GUARD] `fetch` zeroes the scratch in place (with a run of the real
/// `fetch` on a dirty scratch). This does not claim anything about the code
/// LLVM emits; the workflow's stack check reads that.
#[test]
fn test_e1_fetch_zeroes_scratch_in_place_guard() {
    let code = code_only(ADAPTER);
    let body = between(&code, "pub fn fetch(", "\n}\n");
    in_order(body, &[
        "let Some(address) = gate(frame) else { return Fetch::Refused };",
        "scratch.as_flattened_mut().fill(0);",
        "if user.copy(address, window)",
    ]);
    assert_eq!(code.matches("*scratch = [[0;").count(), 0, "no whole-array assignment");
    assert_eq!(code.matches(".fill(0)").count(), 1);
    // The real `fetch`: every byte outside the 56-byte window is zero.
    let address = IN + 4096 - 24;
    let mut scratch: Scratch = [[0xee; 4096]; 2];
    let mut user = Writer(0);
    assert_eq!(fetch(&frame(packet().at(address)), &mut user, &mut scratch), Fetch::Copied(address));
    let flat = scratch.as_flattened();
    let at = (address % 4096) as usize;
    let dirty = flat.iter().enumerate().filter(|(i, b)| !(at..at + 56).contains(i) && **b != 0).count();
    let window = flat[at..at + 56].iter().filter(|b| **b == 0x5a).count();
    assert_eq!((user.0, dirty, window), (1, 0, 56));
    // Refused before the gate: the scratch is not touched.
    let mut kept: Scratch = [[0xee; 4096]; 2];
    let mut bad = packet().at(IN);
    bad.args[1] = 55;
    assert_eq!(fetch(&frame(bad), &mut user, &mut kept), Fetch::Refused);
    assert!(kept.as_flattened().iter().all(|b| *b == 0xee));
    assert_eq!(user.0, 1);
    println!("STAGEE1_FILL in_place=1 rhs_temporaries=0 dirty=0 window={window} refused_untouched=1");
}

/// [GUARD] In `run`: G0 ends, then the one copy, then the pin, then G1; no
/// guard between them; the copied descriptor is used only when pinned. The
/// root `thread_syscall` is never inlined (the workflow's stack check).
#[test]
fn test_e1_glue_copy_before_pin_order_guard() {
    let code = code_only(GLUE);
    let run = between(&code, "fn stage<K: Kernel>", "\npub fn call<");
    let g0_end = once(run, "K::identity(&mut g0)\n    };");
    let copy = once(run, "let copied = fetch(frame, &mut Copier(&mut *k), &mut scratch);");
    let pin = once(run, "let pin = if walks { k.pin(who.pid) } else { None };");
    let used = once(run, "let fetched = if pin.is_some() { copied } else { Fetch::Refused };");
    let g1 = once(run, "let mut g1 = k.lock();");
    let trap = once(run, "table.trap(who, frame, fetched, &scratch, &walk)");
    assert!(g0_end < copy && copy < pin && pin < used && used < g1 && g1 < trap, "G0, copy, pin, G1");
    let gap = &run[g0_end..g1];
    assert_eq!(gap.matches("k.lock()").count(), 0, "no guard between G0 and G1");
    assert_eq!(run[..copy].matches("k.pin(").count(), 0, "nothing pinned before the copy");
    for (needle, count) in [("fetch(", 1), ("k.pin(", 1), ("copied", 2)] {
        assert_eq!(run.matches(needle).count(), count, "`{needle}` in run");
        assert_eq!(gap.matches(needle).count(), count, "`{needle}` between G0 and G1");
    }
    once(
        &code,
        "    #[inline(never)]\n    pub fn thread_syscall(frame: &SyscallFrame) -> u64 {\n        call(&mut Live, frame)\n    }\n",
    );
    // Stage E6a-2 r4: the scratch lives only in `stage`, never inlined, which
    // holds G0, the copy, the pin and G1; `run` takes its result apart first
    // and holds no scratch under Phase 1.5, G2, the orphan release or the exit.
    once(&code, "#[inline(never)]\nfn stage<K: Kernel>(k: &mut K, frame: &SyscallFrame) -> Result<Staged<K>, Done> {\n");
    let stage = between(&code, "fn stage<K: Kernel>", "\npub fn run<K: Kernel>");
    let outer = between(&code, "pub fn run<K: Kernel>", "\npub fn call<");
    once(stage, "let mut scratch: Scratch = [[0; PAGE_BYTES]; 2];");
    assert_eq!(code.matches("let mut scratch").count(), 1);
    assert!(!outer.contains("scratch"), "no scratch in the frame of run");
    assert!(outer.starts_with("pub fn run<K: Kernel>(k: &mut K, frame: &SyscallFrame) -> Done {\n    \
        let Staged { who, pin, step, plan, mut evict, wake } = match stage(k, frame) {\n        Ok(staged) => staged,\n        \
        Err(done) => return done,\n    };\n"));
    assert!(stage.ends_with("    drop(g1);\n    Ok(Staged { who, pin, step, plan, evict, wake })\n}\n"));
    assert_eq!(code.matches("stage(k, frame)").count(), 1);
    assert_eq!((stage.matches("k.lock()").count(), outer.matches("k.lock()").count()), (2, 1), "G0 and G1 in stage, G2 in run");
    for later in ["prepare_stack(", "k.release_orphan_stack(", "k.wake_control_key(", "drop(pin);", "Done::Exit("] {
        assert!(!stage.contains(later) && outer.contains(later), "`{later}` runs in run, after stage returned");
    }
    println!("STAGEE1_ORDER copy_before_pin=1 locks_between=0 copies=1 pins=1 root_inline_never=1");
}
