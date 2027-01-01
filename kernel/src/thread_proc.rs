//! Pure per-process rules for user threads, kept out of `proc` so the host
//! suites compile and run them. Stage E2 added the CPU policy a process's
//! thread group is created with (OQ2); Stage E4a adds the process-state
//! mirrors, the first-entry frame, the spawned-stack records and the pure
//! exit, kill and reader decisions (below). Like `thread_model`, this is
//! an ordinary module of the kernel crate: it reads no kernel state and takes
//! no lock; `proc` gathers the inputs under the scheduler guard.
use crate::thread_model as policy;

/// The values a thread group is created from. `limit_mask` is never zero.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GroupCpuPolicy {
    /// The CPUs a member may run on: the parent's, without isolated RT CPUs.
    pub affinity: u32,
    /// CPUs reserved for RT threads when the group is created.
    pub rt_isolated: u32,
    /// The group's budget mask: the process budget's mask, else every
    /// eligible CPU.
    pub limit_mask: u32,
    /// Ordinary CPUs that take work.
    pub eligible: u32,
    /// The budget clock.
    pub now: u64,
}

/// OQ2. No second live budget: the group takes its mask from the process.
/// The affinity is the child rule of `thread_model` (an RT parent pinned to
/// an isolated CPU falls back to every non-isolated CPU) limited to
/// `eligible`. `None` when no CPU would be left: a zero budget mask is
/// refused here and never reaches `Limit::new`, which would widen 0 to every
/// eligible CPU.
pub fn group_cpu_policy(parent_affinity: u32, rt_isolated: u32, eligible: u32,
                        budget_mask: Option<u32>, now: u64) -> Option<GroupCpuPolicy> {
    let affinity = policy::child_affinity(parent_affinity, rt_isolated) & eligible;
    let limit_mask = budget_mask.map_or(eligible, |m| m & eligible);
    if limit_mask == 0 || affinity & !rt_isolated & limit_mask == 0 {
        return None;
    }
    Some(GroupCpuPolicy { affinity, rt_isolated, limit_mask, eligible, now })
}

/// The group a process opens when it has no CPU policy (`group_cpu_policy`
/// gave `None`): every CPU, nothing reserved, the full share. The same group
/// the glue opened for every process before Stage E2. It carries no budget
/// that anything charges while every spawn rolls back.
pub const NO_BUDGET_GROUP: GroupCpuPolicy = GroupCpuPolicy {
    affinity: u32::MAX,
    rt_isolated: 0,
    limit_mask: u32::MAX,
    eligible: u32::MAX,
    now: 0,
};

/// The policy one 43-46 call opens its group with (Stage E2 lead binding,
/// carried out in Stage E4a). A process policy is used as is. Without one, a
/// thread exit, thread-self or set-TLS (`not_spawn`) still opens
/// [`NO_BUDGET_GROUP`], so those calls work as they did before Stage E2; a
/// spawn gets `None` and is refused (no CPU).
pub fn call_group_policy(policy: Option<GroupCpuPolicy>, not_spawn: bool) -> Option<GroupCpuPolicy> {
    match policy {
        Some(p) => Some(p),
        None if not_spawn => Some(NO_BUDGET_GROUP),
        None => None,
    }
}

// ---- Stage E4a: process-state mirrors, the first-entry frame, child stacks ----
//
// Nothing below is called by the kernel yet: Stage E4b binds the readers and
// Stage E4c1/E4c2 the exit and kill paths. Every value that duplicates a
// kernel definition is checked for equality at compile time in `proc.rs`.

/// `Proc.state` values, mirrored from `proc.rs` (equality asserted there).
pub const S_EMPTY: u8 = 0;
/// The process has at least one thread that has not finished.
pub const S_RUNNING: u8 = 1;
/// The process exited (`SYS_EXIT`, a fault, or its last thread's exit).
pub const S_ZOMBIE: u8 = 2;
/// The process was killed.
pub const S_KILLED: u8 = 3;

/// Ring-3 code selector (`gdt::USER_CS`, asserted in `proc.rs`).
pub const USER_CS: u64 = 0x23;
/// Ring-3 data/stack selector (`gdt::USER_DS`, asserted in `proc.rs`).
pub const USER_DS: u64 = 0x1B;
/// RFLAGS of a fresh user thread: IF plus the reserved bit 1; IOPL, NT, RF,
/// TF and DF clear. The resume path does not mask RFLAGS, so the value is
/// fixed here (the same constant as the first-entry path in `arch`).
pub const USER_RFLAGS: u64 = 0x202;

/// True for a lower-half canonical address (bits 47..63 clear).
pub fn canonical_user(addr: u64) -> bool {
    addr >> 47 == 0
}

/// The register image a spawned thread first enters Ring 3 with. Same field
/// order and layout as `proc::ThreadFrame` (asserted field by field in
/// `proc.rs`), so `ThreadFrame::from_initial` is a plain copy.
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InitialFrame {
    pub rax: u64,
    pub rcx: u64,
    pub r11: u64,
    pub rdi: u64,
    pub rsi: u64,
    pub rdx: u64,
    pub r10: u64,
    pub r8: u64,
    pub r9: u64,
    pub rbx: u64,
    pub rbp: u64,
    pub r12: u64,
    pub r13: u64,
    pub r14: u64,
    pub r15: u64,
    pub rip: u64,
    pub cs: u64,
    pub rflags: u64,
    pub user_rsp: u64,
    pub user_ss: u64,
}

const _: () = assert!(core::mem::size_of::<InitialFrame>() == 160);
const _: () = assert!(core::mem::align_of::<InitialFrame>() == 8);

/// The first frame of a spawned thread: `rip = entry`, `rsp = sp`,
/// `rdi = arg`, every other general register zero, user selectors and
/// [`USER_RFLAGS`]. `None` unless `entry` is a canonical user address in
/// `[USER_MIN, USER_TOP)` and `sp` a 16-byte-aligned canonical address in
/// `(USER_MIN, USER_STACK_VA_TOP]` (no return address is pushed).
pub fn initial_thread_frame(entry: u64, sp: u64, arg: u64) -> Option<InitialFrame> {
    if !canonical_user(entry) || !canonical_user(sp) || entry < policy::USER_MIN || entry >= policy::USER_TOP
        || sp <= policy::USER_MIN || sp > policy::USER_STACK_VA_TOP || sp % 16 != 0 {
        return None;
    }
    Some(InitialFrame {
        rax: 0, rcx: 0, r11: 0, rdi: arg, rsi: 0, rdx: 0, r10: 0, r8: 0, r9: 0,
        rbx: 0, rbp: 0, r12: 0, r13: 0, r14: 0, r15: 0,
        rip: entry, cs: USER_CS, rflags: USER_RFLAGS, user_rsp: sp, user_ss: USER_DS,
    })
}

/// Who holds a spawned-stack record.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StackSlotState {
    /// Mapped and in use by the live thread `owner_tid`.
    Live,
    /// Mapped, zeroed for reuse, owned by no thread (`owner_tid == 0`).
    RetiredMapped,
    /// Unmapped; the frames wait for a completed shootdown before they are
    /// freed (`owner_tid == 0`).
    RetiredUnmappedPendingFlush,
}

/// One entry of a process's spawned-stack array (index `slot_tid - 2`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ThreadStackRecord {
    pub state: StackSlotState,
    /// Kernel tid of the owning thread; 0 unless `Live`.
    pub owner_tid: u16,
    /// Group slot (`2..=8`) whose VA slot the stack occupies.
    pub slot_tid: u16,
    /// Usable pages (the guard page below them is never mapped).
    pub stack_pages: u64,
    /// First frame of the physical run the record holds.
    pub run_base: u64,
    /// Frames the record holds: `1 + stack_pages` while mapped; after a
    /// partial unmap whose shootdown did not complete, only those still owed.
    pub run_pages: u64,
}

/// Group slots a spawned thread's stack can occupy (slot 1 is the main thread).
pub const CHILD_SLOT_MIN: u16 = 2;
/// Highest spawned-thread group slot.
pub const CHILD_SLOT_MAX: u16 = CHILD_SLOT_MIN + policy::MAX_SPAWNED_STACKS as u16 - 1;

/// Spawned-stack array of one process.
pub type ThreadStacks = [Option<ThreadStackRecord>; policy::MAX_SPAWNED_STACKS];

/// True when `[addr, addr + len)` lies wholly inside the usable range of one
/// `Live` record. Guard pages, retired records, a record at the wrong index
/// and malformed records own nothing; `len == 0` and an overflowing range
/// fail closed.
pub fn owns_child_stack(stacks: &ThreadStacks, addr: u64, len: u64) -> bool {
    let Some(end) = addr.checked_add(len) else { return false };
    if len == 0 {
        return false;
    }
    stacks.iter().enumerate().any(|(i, r)| match r {
        Some(r) if r.state == StackSlotState::Live && r.owner_tid != 0
            && r.slot_tid as usize == i + CHILD_SLOT_MIN as usize
            && (1..=policy::MAX_THREAD_STACK_PAGES).contains(&r.stack_pages) => {
            let (lo, hi) = policy::usable_range(r.slot_tid, r.stack_pages);
            addr >= lo && end <= hi
        }
        _ => false,
    })
}

/// Frames a process holds for stacks: the main run plus every record, live
/// or retired (retired frames are still the process's until reclaimed).
pub fn total_stack_run_pages(main_run_pages: u64, stacks: &ThreadStacks) -> u64 {
    stacks.iter().flatten().fold(main_run_pages, |n, r| n.saturating_add(r.run_pages))
}

/// What one thread's departure does to its process.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProcUpdate {
    /// Nothing: the thread had already left (exit wins over a late kill).
    NoOp,
    /// One fewer live thread; the process state is not touched.
    Decrement { live_after: u16 },
    /// The last live thread of a running process left: `live_threads`
    /// becomes 0, the process takes `state` and `code`, and the group is
    /// sealed in the same scheduler-guard section.
    Last { state: u8, code: i64 },
    /// A live thread left while `live_threads` was already 0: report it and
    /// change nothing.
    Invariant,
}

fn depart(live_threads: u16, proc_state: u8, state: u8, code: i64) -> ProcUpdate {
    match live_threads {
        0 => ProcUpdate::Invariant,
        1 if proc_state == S_RUNNING => ProcUpdate::Last { state, code },
        n => ProcUpdate::Decrement { live_after: n - 1 },
    }
}

/// `exit_thread_current`: one decrement; the last live thread of a running
/// process zombifies it with `code`. An already zombie or killed process is
/// never re-stamped.
pub fn exit_thread_decision(live_threads: u16, proc_state: u8, code: i64) -> ProcUpdate {
    depart(live_threads, proc_state, S_ZOMBIE, code)
}

/// `finish_thread` applying a deposited kill. `was_alive` is read before the
/// kill is applied: a thread that already exited (`was_alive == false`) is a
/// no-op, so a kill racing an exit can neither decrement twice nor flip the
/// exit's `S_ZOMBIE`/code to `S_KILLED`.
pub fn finish_kill_decision(was_alive: bool, live_threads: u16, proc_state: u8, kill_code: i64) -> ProcUpdate {
    if !was_alive {
        return ProcUpdate::NoOp;
    }
    depart(live_threads, proc_state, S_KILLED, kill_code)
}

/// `kill(pid)` after `terminate` refused: stamp `S_KILLED`/-1 and report
/// success only when nothing of the process is alive (a zombie). With a live
/// thread (self-kill, or a sibling) nothing is stamped and `kill` is false.
pub fn kill_fallback_decision(live_threads: u16, any_non_dead: bool) -> bool {
    live_threads == 0 && !any_non_dead
}

/// The facts a reader needs about one thread-table slot, for one pid.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ThreadView {
    pub present: bool,
    /// The slot's `pid` is the process asked about.
    pub pid_matches: bool,
    /// `Terminated` or `Faulted`.
    pub dead: bool,
    /// `run_cpu != NO_CPU`.
    pub resident: bool,
    pub kill_requested: bool,
    pub affinity: u32,
}

/// A slot holds a live thread of the process: present, the right pid, not
/// terminated or faulted (a main thread that exited thread-only is excluded
/// although its slot stays present until reap).
pub fn is_live_thread(present: bool, pid_matches: bool, is_dead: bool) -> bool {
    present && pid_matches && !is_dead
}

fn live(v: &ThreadView) -> bool {
    is_live_thread(v.present, v.pid_matches, v.dead)
}

fn first_live(main_tid: u16, threads: &[ThreadView]) -> Option<u16> {
    if threads.get(main_tid as usize).is_some_and(live) {
        return Some(main_tid);
    }
    (1..threads.len()).find(|&i| live(&threads[i])).map(|i| i as u16)
}

/// `thread_of`: the live main thread, else the lowest-indexed live thread
/// (slot 0 is idle and never chosen), else the main slot when non-zero, as a
/// single-threaded zombie reports it.
pub fn select_primary_tid(main_tid: u16, threads: &[ThreadView]) -> Option<u16> {
    first_live(main_tid, threads).or(if main_tid != 0 { Some(main_tid) } else { None })
}

/// One `ps` row.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PsRow {
    /// Print this thread's state, exit code and counters.
    Thread(u16),
    /// No thread slot to read: `terminated`, the process exit code, zeros.
    Exited { code: i64 },
    /// Stage E4b: every thread of a process that spawned threads is dead.
    /// Print this (main) slot's state and counters with the process exit
    /// code, which the last thread to leave set.
    LastExit { tid: u16, code: i64 },
}

/// `ps`: the live main thread, else the lowest-indexed live thread; with
/// every thread dead, the main slot, so a single-threaded process prints
/// exactly what it printed before. Only a main slot outside the table prints
/// the process exit code.
pub fn select_ps_row(main_tid: u16, proc_exit_code: i64, threads: &[ThreadView]) -> PsRow {
    let tid = first_live(main_tid, threads).unwrap_or(main_tid);
    if (tid as usize) < threads.len() {
        PsRow::Thread(tid)
    } else {
        PsRow::Exited { code: proc_exit_code }
    }
}

/// `ps` (Stage E4b): [`select_ps_row`], except that when the process has
/// spawned threads (`spawned`: it still holds a spawned-stack record) and no
/// thread is live, the row carries the process exit code. The main thread
/// may have left first with its own code A while a sibling left last with
/// B; the process exited with B. A process that never spawned gets exactly
/// [`select_ps_row`], so single-threaded `ps` output does not change.
pub fn select_ps_row_with_exit(main_tid: u16, proc_exit_code: i64, spawned: bool, threads: &[ThreadView]) -> PsRow {
    match select_ps_row(main_tid, proc_exit_code, threads) {
        PsRow::Thread(tid) if spawned && first_live(main_tid, threads).is_none() => {
            PsRow::LastExit { tid, code: proc_exit_code }
        }
        row => row,
    }
}

fn sampleable(v: &ThreadView) -> bool {
    !v.resident && v.affinity == 1
}

/// `budget_sample`: the live main thread if it passes every per-thread gate
/// (off-CPU, affinity exactly CPU 0), else the first live thread that does;
/// when no thread is live, the main slot under the same gates (a finished
/// single-threaded worker is still sampled).
pub fn select_budget_sample_tid(main_tid: u16, threads: &[ThreadView]) -> Option<u16> {
    let main = threads.get(main_tid as usize);
    if main.is_some_and(|v| live(v) && sampleable(v)) {
        return Some(main_tid);
    }
    if let Some(i) = (1..threads.len()).find(|&i| live(&threads[i]) && sampleable(&threads[i])) {
        return Some(i as u16);
    }
    if first_live(main_tid, threads).is_none()
        && main.is_some_and(|v| v.present && v.pid_matches && sampleable(v)) {
        return Some(main_tid);
    }
    None
}

/// The thread half of `service_status` (the process checks stay in `proc`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ServiceDecision {
    Pending,
    Alive,
    Dead,
}

/// Pending while the main slot is not this process's, or a kill is still
/// deposited on any of its threads; Alive while any thread is live; Pending
/// while a dead thread is still resident; else Dead. With one thread this
/// is the single-thread rule unchanged.
pub fn service_status_decision(main_tid: u16, threads: &[ThreadView]) -> ServiceDecision {
    let Some(main) = threads.get(main_tid as usize) else { return ServiceDecision::Pending };
    if !main.present || !main.pid_matches {
        return ServiceDecision::Pending;
    }
    let own = || threads.iter().filter(|v| v.present && v.pid_matches);
    if own().any(|v| v.kill_requested) {
        ServiceDecision::Pending
    } else if own().any(|v| !v.dead) {
        ServiceDecision::Alive
    } else if own().any(|v| v.resident) {
        ServiceDecision::Pending
    } else {
        ServiceDecision::Dead
    }
}

// ---- Stage E6a: the bounded waits of the teardown, as pure decisions ----
//
// `proc` keeps the loops, the lock and the clock; each poll of a wait is
// decided here from what it read under the scheduler guard.

/// One poll of a bounded wait.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WaitPoll {
    /// The condition holds: the wait ends with success.
    Done,
    /// Not yet, and the deadline has not passed: poll again.
    Continue,
    /// The deadline passed first: the wait gives up.
    TimedOut,
}

/// `thread_gone_locked`: the thread that held the slot at `target_gen` is
/// dead, or has left the slot (cleared, or reused at another generation).
pub fn thread_gone_decision(present: bool, slot_gen: u32, target_gen: u32, is_dead: bool) -> bool {
    !present || slot_gen != target_gen || is_dead
}

/// `wait_not_resident`: the thread that held the slot at `target_gen` is on
/// no CPU, or has left the slot. A slot reused by a newer thread is not the
/// thread the wait was for.
pub fn thread_not_resident_decision(present: bool, slot_gen: u32, target_gen: u32, resident: bool) -> bool {
    !present || slot_gen != target_gen || !resident
}

/// One poll: the condition is checked before the clock, so a condition met
/// at the deadline still ends the wait with success.
pub fn spin_wait_poll(condition_met: bool, now: u64, deadline: u64) -> WaitPoll {
    if condition_met {
        WaitPoll::Done
    } else if now >= deadline {
        WaitPoll::TimedOut
    } else {
        WaitPoll::Continue
    }
}

/// `drive_until_all_dead`: the lowest-indexed live thread of the process
/// (slot 0 is idle and never chosen), with the generation its slot holds,
/// so the wait for it ends if the slot is reused. `None`: no thread is live.
pub fn next_live_thread_target(threads: &[(ThreadView, u32)]) -> Option<(u16, u32)> {
    (1..threads.len()).find(|&s| live(&threads[s].0)).map(|s| (s as u16, threads[s].1))
}
