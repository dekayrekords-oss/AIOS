//! Host checks for Stage E4b: the multi-thread data fields of `Proc` and
//! `Thread`, and the readers of `proc.rs` bound to the pure `thread_proc`
//! rules (`owns_range`, `resource_counts`, `service_status`, `set_affinity`,
//! `set_resident_hold`, `thread_of`, `ps`, `budget_sample`). The teardown
//! functions (`exit_current`, `terminate_checked`, `kill`, `finish_thread`,
//! `join`, `reap_checked`) were byte-identical to Stage E0 through Stage
//! E4c1; Stage E4c2 rewrites them and test 3 now pins the rewritten bytes.
//!
//! `proc.rs` cannot build on the host. [GUARD] tests read its source (comment
//! lines removed, except the teardown hashes, which cover the raw bytes).
//! [MODEL -> GUARD] tests run a model of each reader over the real
//! `thread_proc` rules; the guard pins the real reader to the same steps.
//! Every model also runs the reader as it was before Stage E4b and checks
//! that a single-threaded process gets the same answer. [REAL] runs the
//! `thread_proc` rule alone (the `ps` exit code after the main thread left
//! first, a binding from the Stage E4a reviews).
use groups::thread_model::{guard_range, usable_range, PAGE_SIZE, USER_STACK_VA_TOP};
use groups::thread_proc::{
    exit_thread_decision, owns_child_stack, select_budget_sample_tid, select_primary_tid, select_ps_row,
    select_ps_row_with_exit, service_status_decision, PsRow, ServiceDecision, StackSlotState, ThreadStackRecord,
    ThreadStacks, ThreadView, ProcUpdate, S_RUNNING, S_ZOMBIE,
};

const PROC: &str = include_str!("../../kernel/src/proc.rs");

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

// ---- Model of the kernel tables (only what the readers read) ---------------

const NO_CPU: u16 = u16::MAX;
const MAX_THREADS: usize = 32;
const MAX_PROCS: usize = 32;
const PAGE: u64 = PAGE_SIZE;

#[derive(Clone, Copy)]
struct ModelThread {
    present: bool,
    pid: u16,
    dead: bool,
    run_cpu: u16,
    kill_requested: bool,
    affinity: u32,
    exit_code: i64,
}

const FREE: ModelThread = ModelThread {
    present: false, pid: 0, dead: true, run_cpu: NO_CPU, kill_requested: false, affinity: u32::MAX, exit_code: 0,
};

fn live(pid: u16, affinity: u32, run_cpu: u16) -> ModelThread {
    ModelThread { present: true, pid, dead: false, run_cpu, kill_requested: false, affinity, exit_code: 0 }
}

fn exited(pid: u16, code: i64, run_cpu: u16) -> ModelThread {
    ModelThread { present: true, pid, dead: true, run_cpu, kill_requested: false, affinity: 1, exit_code: code }
}

#[derive(Clone, Copy)]
struct ModelProc {
    present: bool,
    pid: u16,
    thread: u16,
    exit_code: i64,
    generation: u32,
    reaping: bool,
    retained: bool,
    /// Holds a spawned-stack record (`p.thread_stacks` not all `None`).
    spawned: bool,
}

/// `proc::thread_views`.
fn views(ts: &[ModelThread; MAX_THREADS], pid: u16) -> [ThreadView; MAX_THREADS] {
    let mut out = [ThreadView::default(); MAX_THREADS];
    for (slot, t) in out.iter_mut().zip(ts.iter()) {
        *slot = ThreadView {
            present: t.present,
            pid_matches: t.pid == pid,
            dead: t.dead,
            resident: t.run_cpu != NO_CPU,
            kill_requested: t.kill_requested,
            affinity: t.affinity,
        };
    }
    out
}

/// `proc::thread_of` (Stage E4b).
fn thread_of(p: &ModelProc, ts: &[ModelThread; MAX_THREADS]) -> Option<u16> {
    if !p.present || p.thread == 0 {
        return None;
    }
    select_primary_tid(p.thread, &views(ts, p.pid))
}

/// `proc::thread_of` before Stage E4b.
fn thread_of_before(p: &ModelProc) -> Option<u16> {
    if p.present && p.thread != 0 { Some(p.thread) } else { None }
}

/// The row `proc::ps` prints for one process: (tid, dead, exit code).
fn ps_row(p: &ModelProc, ts: &[ModelThread; MAX_THREADS]) -> (u16, bool, i64) {
    match select_ps_row_with_exit(p.thread, p.exit_code, p.spawned, &views(ts, p.pid)) {
        PsRow::Thread(tid) => (tid, ts[tid as usize].dead, ts[tid as usize].exit_code),
        PsRow::LastExit { tid, code } => (tid, ts[tid as usize].dead, code),
        PsRow::Exited { code } => (p.thread, true, code),
    }
}

fn ps_row_before(p: &ModelProc, ts: &[ModelThread; MAX_THREADS]) -> (u16, bool, i64) {
    if (p.thread as usize) < MAX_THREADS {
        let t = &ts[p.thread as usize];
        (p.thread, t.dead, t.exit_code)
    } else {
        (p.thread, true, p.exit_code)
    }
}

fn sample_gate_fails(t: &ModelThread, pid: u16) -> bool {
    !t.present || t.pid != pid || t.run_cpu != NO_CPU || t.affinity != 1
}

/// The thread `proc::budget_sample` reads (Stage E4b).
fn budget_sample(p: &ModelProc, ts: &[ModelThread; MAX_THREADS]) -> Option<u16> {
    let tid = select_budget_sample_tid(p.thread, &views(ts, p.pid))?;
    let t = ts.get(tid as usize)?;
    if sample_gate_fails(t, p.pid) {
        return None;
    }
    Some(tid)
}

fn budget_sample_before(p: &ModelProc, ts: &[ModelThread; MAX_THREADS]) -> Option<u16> {
    let t = ts.get(p.thread as usize)?;
    if sample_gate_fails(t, p.pid) {
        return None;
    }
    Some(p.thread)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Status {
    Pending,
    Alive,
    Dead,
    Retired,
}

/// The process half of `proc::service_status`, unchanged by Stage E4b.
fn status_process_half(key: u64, p: &ModelProc) -> Option<Status> {
    let pid = key as u16;
    let generation = (key >> 32) as u32;
    if pid == 0 || pid as usize >= MAX_PROCS || generation == 0 || key & 0xffff_0000 != 0 {
        return Some(Status::Pending);
    }
    if p.generation != generation {
        return Some(if p.generation > generation { Status::Retired } else { Status::Pending });
    }
    if p.reaping || p.retained {
        return Some(Status::Pending);
    }
    if !p.present {
        return Some(Status::Retired);
    }
    None
}

/// `proc::service_status` (Stage E4b).
fn service_status(key: u64, p: &ModelProc, ts: &[ModelThread; MAX_THREADS]) -> Status {
    if let Some(s) = status_process_half(key, p) {
        return s;
    }
    match service_status_decision(p.thread, &views(ts, key as u16)) {
        ServiceDecision::Pending => Status::Pending,
        ServiceDecision::Alive => Status::Alive,
        ServiceDecision::Dead => Status::Dead,
    }
}

fn service_status_before(key: u64, p: &ModelProc, ts: &[ModelThread; MAX_THREADS]) -> Status {
    if let Some(s) = status_process_half(key, p) {
        return s;
    }
    let pid = key as u16;
    let Some(t) = ts.get(p.thread as usize) else { return Status::Pending };
    if !t.present || t.pid != pid || t.kill_requested {
        Status::Pending
    } else if !t.dead {
        Status::Alive
    } else if t.run_cpu != NO_CPU {
        Status::Pending
    } else {
        Status::Dead
    }
}

/// What `proc::owns_range` reads of one process.
struct OwnsProc {
    present: bool,
    regions: Vec<(u64, u64)>,
    stack: (u64, u64),
    stacks: ThreadStacks,
    shm: Vec<(u64, u64)>,
}

fn inside(addr: u64, end: u64, base: u64, pages: u64) -> bool {
    addr >= base && end <= base + pages * PAGE
}

/// `proc::owns_range`: regions, the main stack, (Stage E4b) a live spawned
/// stack, then SHM. `children == false` is the reader before Stage E4b.
fn owns_range(p: &OwnsProc, addr: u64, len: u64, children: bool) -> bool {
    if len == 0 {
        return false;
    }
    let Some(end) = addr.checked_add(len) else { return false };
    if !p.present {
        return false;
    }
    if p.regions.iter().any(|&(base, pages)| inside(addr, end, base, pages)) {
        return true;
    }
    if inside(addr, end, p.stack.0, p.stack.1) {
        return true;
    }
    if children && owns_child_stack(&p.stacks, addr, len) {
        return true;
    }
    p.shm.iter().any(|&(base, pages)| inside(addr, end, base, pages))
}

// ---- Tests ------------------------------------------------------------------

/// [GUARD] B-SHOULD-5. `Proc` gains `live_threads` and `thread_stacks`,
/// `Thread` gains `exit_group_op` and `exit_group_id`. They are initialized
/// only where a slot is created: `Thread::empty`, `proc::init` (the
/// `Proc` slots) and `spawn_profile`. Stage E4c2: the teardown paths use
/// them, so none keeps `#[allow(dead_code)]`, and `reap_checked` reads the
/// stack records and resets `thread_stacks` and `live_threads`.
#[test]
fn test_e4b_proc_fields_and_spawn_inits_guard() {
    let code = code_only(PROC);
    let procs = between(&code, "pub struct Proc {\n", "\n}\n");
    once(procs, "    thread: u16,\n    live_threads: u16,\n    thread_stacks: rules::ThreadStacks,\n");
    let thread = between(&code, "struct Thread {\n", "\n}\n");
    once(thread, "    exit_group_op: Option<crate::thread_group::Op>,\n    exit_group_id: Option<crate::thread_group::Id>,");
    assert!(!procs.contains("#[allow(dead_code)]\n    live_threads") && !thread.contains("#[allow(dead_code)]\n    exit_group_"));
    once(&code, "const NO_THREAD_STACKS: rules::ThreadStacks = [None; 7];\n");
    let empty = between(&code, "impl Thread {\n", "\n}\n");
    once(empty, "            resident_hold_cpu: NO_CPU,\n            exit_group_op: None,\n            exit_group_id: None,\n");
    let init = between(&code, "pub fn init() {\n", "\n}\n");
    once(init, "                    thread: 0,\n                    live_threads: 0,\n                    thread_stacks: NO_THREAD_STACKS,\n");
    // Stage E4c1: the thread half of the spawn init is factored into
    // `init_thread_slot_locked`, which `spawn_profile` calls before the
    // process half.
    let slot = between(&code, "fn init_thread_slot_locked(", "\n}\n");
    once(slot, "    t.kill_code = 0;\n    t.exit_group_op = None;\n    t.exit_group_id = None;");
    let spawn = between(&code, "fn spawn_profile(\n", "\n}\n");
    in_order(spawn, &[
        "        init_thread_slot_locked(&mut threads(&mut sg)[tid as usize], tid, pid, name, cr3, entry);\n",
        "        p.thread = tid;\n        p.live_threads = 1;\n        p.thread_stacks = NO_THREAD_STACKS;\n",
    ]);
    // Every mention: the declaration and the inits above, and for
    // `thread_stacks` the three readers that use it (owns_range,
    // resource_counts, ps). Stage E4c1: `exit_thread_current` reads
    // `live_threads` once and writes it in two arms (3 -> 6). Stage E4c2:
    // the teardown rewrites (live_threads 6 -> 18, thread_stacks 6 -> 11,
    // exit_group_op/id 3 -> 4 each, NO_THREAD_STACKS 3 -> 4). Stage E5a:
    // the spawn's take and hand-back (`take_retired_stack_locked` reads and
    // clears, `put_retired_stack_locked` checks and fills: thread_stacks
    // 11 -> 15). Stage E5b: the live spawn installs the `Live` record and
    // counts the child (thread_stacks 15 -> 17, live_threads 18 -> 20), and
    // the thread exit stashes its operation and member (4 -> 5 each).
    // Stage E5b-r2: the spawn checks the child's record index is empty
    // (thread_stacks 17 -> 18), and a killed sibling hands back any stash
    // (exit_group_op/id 5 -> 6 each). Stage E6a: the spawn's eviction
    // (`take_evict_stacks_locked`) sums, scans, reads and clears the other
    // slots' records (thread_stacks 18 -> 22).
    for (name, count) in [("live_threads", 20), ("thread_stacks", 22), ("exit_group_op", 6), ("exit_group_id", 6), ("NO_THREAD_STACKS", 4)] {
        assert_eq!(code.matches(name).count(), count, "`{name}`");
    }
    let reap = between(PROC, "\nfn reap_checked(pid: u16, owner: Option<u64>) -> Option<i64> {", "\n}\n");
    let mut reap_edits = 0;
    for name in ["live_threads", "thread_stacks", "exit_group_op", "exit_group_id", "NO_THREAD_STACKS"] {
        reap_edits += reap.matches(name).count();
    }
    // Stage E4c2: the stack-record snapshot, the reset of thread_stacks to
    // NO_THREAD_STACKS and of live_threads (0 -> 4).
    assert_eq!(reap_edits, 4, "reap_checked reads the records and resets the fields (Stage E4c2)");
    once(reap, "            p.thread_stacks = NO_THREAD_STACKS;\n            p.live_threads = 0;\n");
    // Review note on Stage E4a: the fresh-thread RFLAGS are also checked
    // against both sanitize masks, next to the literal check Stage E4a pins.
    let consts = between(&code, "const _: () = {\n    assert!(rules::S_EMPTY == S_EMPTY);", "\n};\n");
    in_order(consts, &[
        "    assert!(rules::USER_RFLAGS == 0x202);\n",
        "    assert!((rules::USER_RFLAGS & RFLAGS_SANITIZE_MASK) == rules::USER_RFLAGS);\n",
        "    assert!((rules::USER_RFLAGS & sched_model::RFLAGS_SANITIZE_MASK) == rules::USER_RFLAGS);",
    ]);
    println!("STAGEE4B_FIELDS proc_fields=2 thread_fields=2 inits=3 reap_edits={reap_edits} rflags_masks=2");
}

/// [GUARD] Each reader is bound to `thread_proc` through the `rules` alias:
/// `owns_range` asks `owns_child_stack` (out of line) between the main stack
/// and SHM; `resource_counts` sums `total_stack_run_pages`;
/// `service_status`, `thread_of`, `ps` and `budget_sample` decide over
/// `thread_views`; `set_affinity` and `set_resident_hold` loop over every
/// thread of the process. `stack_of` and `stack_run_of` stay main-stack
/// accessors.
#[test]
fn test_e4b_owns_range_and_readers_bound_to_thread_proc_guard() {
    let code = code_only(PROC);
    let mut readers = 0;
    let owns = between(&code, "pub fn owns_range(pid: u16, addr: u64, len: u64) -> bool {", "\n}\n");
    in_order(owns, &[
        "if !p.present {",
        "for &(vaddr, _phys, pages) in &p.regions {",
        "crate::mm::audit::stack_owns(",
        "if child_stack_owns(&p.thread_stacks, addr, len) {\n            return true;\n        }",
        "let phys = PML4_PHYS[pid as usize]",
        "crate::mm::shared_channel::cr3_owns_range(cr3, addr, len)",
    ]);
    once(&code, "#[inline(never)]\nfn child_stack_owns(stacks: &rules::ThreadStacks, addr: u64, len: u64) -> bool {\n    rules::owns_child_stack(stacks, addr, len)\n}\n");
    assert_eq!(code.matches("child_stack_owns(").count(), 2, "the helper and owns_range");
    readers += 1;
    let counts = between(&code, "pub fn resource_counts() -> ResourceCounts {", "\n}\n");
    once(counts, "stack_pages = stack_pages.saturating_add(rules::total_stack_run_pages(p.stack_run_pages, &p.thread_stacks));");
    assert!(!counts.contains("saturating_add(p.stack_run_pages)"));
    readers += 1;
    let status = between(&code, "pub(crate) fn service_status(key: u64) -> crate::svcmgr_model::ServiceStatus {", "\n}\n");
    in_order(status, &[
        "if p.reaping || p.retained {",
        "if !p.present {\n        return Retired;\n    }",
        "let main_tid = p.thread;",
        "let views = thread_views(&mut sg, pid);",
        "match rules::service_status_decision(main_tid, &views) {",
        "rules::ServiceDecision::Pending => Pending,",
        "rules::ServiceDecision::Alive => Alive,",
        "rules::ServiceDecision::Dead => Dead,",
    ]);
    assert!(!status.contains("t.kill_requested"));
    readers += 1;
    let affinity = between(&code, "pub fn set_affinity(pid: u16, mask: u32) -> bool {", "\n}\n");
    in_order(affinity, &[
        "if main_tid == 0 || main_tid as usize >= MAX_THREADS {",
        "for tid in 1..MAX_THREADS as u16 {",
        "if !t.present || t.pid != pid || t.state.is_dead() {\n                    continue;",
        "t.affinity = mask;",
        "updated = true;",
        "if was_resident == NO_CPU && runq_take(&mut sg, tid) {\n                runq_push(&mut sg, tid);",
        "percpu::cpu_slot(was_resident as usize).request_reschedule();",
        "if !updated {\n            return false;",
        "crate::arch::x86_64::smp::reschedule(cpu as usize);",
    ]);
    readers += 1;
    let hold = between(&code, "pub fn set_resident_hold(pid: u16, cpu: Option<usize>) -> bool {", "\n}\n");
    in_order(hold, &[
        "let hold = match cpu {",
        "Some(_) => return false,",
        "for t in threads(&mut sg).iter_mut().skip(1) {",
        "if t.present && t.pid == pid {\n            t.resident_hold_cpu = hold;\n            found = true;",
        "\n    found",
    ]);
    assert!(!hold.contains("return true;"));
    readers += 1;
    let of = between(&code, "pub fn thread_of(pid: u16) -> Option<u16> {", "\n}\n");
    in_order(of, &[
        "if !p.present || p.thread == 0 {\n        return None;",
        "let main_tid = p.thread;",
        "let views = thread_views(&mut sg, pid);",
        "rules::select_primary_tid(main_tid, &views)",
    ]);
    readers += 1;
    let ps = between(&code, "pub fn ps() {", "\n}\n");
    in_order(ps, &[
        "Some((p.pid, p.thread, p.name, p.exit_code, p.thread_stacks.iter().any(Option::is_some)))",
        "let Some((pid, main_tid, name, exit_code, spawned)) = row else {",
        "let views = thread_views(&mut sg, pid);",
        "match rules::select_ps_row_with_exit(main_tid, exit_code, spawned, &views) {",
        "rules::PsRow::Thread(tid) => {",
        "(tid, t.state, t.ticks, t.sched_count, t.yields, t.exit_code)",
        "rules::PsRow::LastExit { tid, code } => {",
        "(tid, t.state, t.ticks, t.sched_count, t.yields, code)",
        "rules::PsRow::Exited { code } => (main_tid, ThreadState::Terminated, 0, 0, 0, code),",
    ]);
    readers += 1;
    let sample = between(&code, "pub(crate) fn budget_sample(key: u64) -> Option<BudgetSample> {", "\n}\n");
    in_order(sample, &[
        "if p.reaping { return None; }",
        "let main_tid = p.thread;",
        "let views = thread_views(&mut sg, pid);",
        "let tid = rules::select_budget_sample_tid(main_tid, &views)? as usize;",
        "if !t.present || t.pid != pid || t.run_cpu != NO_CPU || t.affinity != 1 {",
    ]);
    readers += 1;
    for body in [status, affinity, of, ps, sample] {
        assert!(!body.contains("p.thread as usize"), "no reader indexes the main slot directly");
    }
    let view = between(&code, "fn thread_views(sg: &mut SchedGuard, pid: u16) -> [rules::ThreadView; MAX_THREADS] {", "\n}\n");
    in_order(view, &[
        "present: t.present,",
        "pid_matches: t.pid == pid,",
        "dead: t.state.is_dead(),",
        "resident: t.run_cpu != NO_CPU,",
        "kill_requested: t.kill_requested,",
        "affinity: t.affinity,",
    ]);
    let view_sites = code.matches("thread_views(&mut sg, pid)").count();
    assert_eq!(view_sites, 4, "service_status, budget_sample, ps, thread_of");
    assert_eq!(code.matches("fn thread_views(").count(), 1);
    // Main-stack accessors are kept (their only caller is a hostile-memory
    // check, deferred to the guest stage).
    let stack_of = between(&code, "pub fn stack_of(pid: u16) -> Option<(u64, u64)> {", "\n}\n");
    once(stack_of, "Some((p.stack_base, p.stack_pages))");
    let run_of = between(&code, "pub fn stack_run_of(pid: u16) -> Option<(u64, u64)> {", "\n}\n");
    once(run_of, "Some((p.stack_run_base, p.stack_run_pages))");
    assert_eq!(code.matches("thread_proc::").count(), 2, "Stage E2/E4a count kept: readers use `rules::`");
    println!("STAGEE4B_BOUND readers={readers} view_sites={view_sites} owns_helper=1 main_stack_accessors=2");
}

/// [GUARD] The teardown functions are byte-identical to their Stage E4c2
/// rewrite (they were the Stage E0 63a032a2 bytes through Stage E4c1), with
/// the Stage E5b re-pin of `terminate_checked` (slot+generation waits, a
/// killed member unbound) and `reap_checked` (slot+generation waits): each
/// body, from its signature to the first closing brace in column 0, raw
/// (comments included), hashes to the value it has at Stage E5b. A later
/// edit to any of them must re-pin here.
#[test]
fn test_e4b_teardown_functions_unchanged_hash_guard() {
    assert_eq!(
        sha256_hex(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        "sha256 self-check"
    );
    let bodies = [
        ("\npub fn exit_current(code: i64) -> ! {", "4ce2ef97582598bfa6ac5a041e7dcc6b227a4da0ed91df03834fa186fbe04072"),
        ("\nfn terminate_checked(pid: u16, code: i64, owner: Option<u64>, local_budget: bool) -> bool {",
         "3a8f80f7eac634055677e985d865634aa958ae81b1a8891275ebe7f295950ad5"),
        ("\npub fn kill(pid: u16) -> bool {", "a36ef626eccf2a028d9baff895532c142ab2efd74736b1358bf97aedfaca3348"),
        ("\nfn finish_thread(tid: u16) {", "82e5084e6556318919b5aab08f1bd109ed4e7fd0df42a19da3527fa005af1269"),
        ("\npub fn join(pid: u16) -> Option<i64> {", "48e70f926ec018392bb55a43793fda5984043a3427c0017c8f9e27c3c1e18301"),
        ("\nfn reap_checked(pid: u16, owner: Option<u64>) -> Option<i64> {",
         "6bc65cc1025b038bd50c30a711cbab8f718be990c380a762ef1619b7adb5f012"),
    ];
    let mut unchanged = 0;
    for (head, want) in bodies {
        let at = once(PROC, head) + 1;
        let len = PROC[at..].find("\n}\n").expect("function end") + 3;
        assert_eq!(sha256_hex(PROC[at..at + len].as_bytes()), want, "`{}` changed", head.trim());
        unchanged += 1;
    }
    println!("STAGEE4B_TEARDOWN unchanged={unchanged} base=e5b");
}

/// [MODEL -> GUARD: test_e4b_owns_range_and_readers_bound_to_thread_proc_guard]
/// `owns_range` over one process without spawned stacks (8 cases, each equal
/// to the reader before Stage E4b) and with three records (8 cases): a live
/// 4-page stack in slot 2, a retired one in slot 3 and a live 1-page stack in
/// slot 4. Only usable pages of live records are owned.
#[test]
fn test_e4b_model_owns_range_single_and_multi() {
    let region = (0x40_0000, 4);
    let main = (USER_STACK_VA_TOP - 16 * PAGE, 16);
    let shm = (0x4000_0000_0000, 2);
    let single = OwnsProc { present: true, regions: vec![region], stack: main, stacks: [None; 7], shm: vec![shm] };
    let record = |state: StackSlotState, owner_tid: u16, slot_tid: u16, pages: u64| {
        Some(ThreadStackRecord { state, owner_tid, slot_tid, stack_pages: pages, run_base: 0x100_0000 * slot_tid as u64, run_pages: 1 + pages })
    };
    let mut stacks: ThreadStacks = [None; 7];
    stacks[0] = record(StackSlotState::Live, 11, 2, 4);
    stacks[1] = record(StackSlotState::RetiredMapped, 0, 3, 4);
    stacks[2] = record(StackSlotState::Live, 12, 4, 1);
    let multi = OwnsProc { present: true, regions: vec![region], stack: main, stacks, shm: vec![shm] };
    let (lo2, _) = usable_range(2, 4);
    let (g2, _) = guard_range(2, 4);
    let (lo3, _) = usable_range(3, 4);
    let (lo4, _) = usable_range(4, 1);
    let single_cases: [(u64, u64, bool); 8] = [
        (region.0, PAGE, true),
        (region.0, 4 * PAGE, true),
        (region.0, 4 * PAGE + 1, false),
        (main.0, PAGE, true),
        (main.0 - PAGE, PAGE, false),
        (shm.0, 2 * PAGE, true),
        (main.0, 0, false),
        (lo2, PAGE, false),
    ];
    let multi_cases: [(u64, u64, bool); 8] = [
        (lo2, PAGE, true),
        (lo2, 4 * PAGE, true),
        (g2, PAGE, false),
        (lo2 - 1, 2, false),
        (lo3, PAGE, false),
        (lo4, PAGE, true),
        (main.0, 16 * PAGE, true),
        (u64::MAX - 1, 8, false),
    ];
    let mut owns = 0;
    let mut single_equiv = 0;
    for (i, &(addr, len, want)) in single_cases.iter().enumerate() {
        assert_eq!(owns_range(&single, addr, len, true), want, "single case {}", i + 1);
        assert_eq!(owns_range(&single, addr, len, false), want, "single case {} before E4b", i + 1);
        single_equiv += 1;
        owns += 1;
    }
    let mut child_owned = 0;
    for (i, &(addr, len, want)) in multi_cases.iter().enumerate() {
        assert_eq!(owns_range(&multi, addr, len, true), want, "multi case {}", i + 1);
        if owns_child_stack(&multi.stacks, addr, len) {
            child_owned += 1;
        }
        owns += 1;
    }
    let gone = OwnsProc { present: false, regions: vec![region], stack: main, stacks, shm: vec![shm] };
    assert!(!owns_range(&gone, lo2, PAGE, true), "a process that is not present owns nothing");
    println!("STAGEE4B_OWNS owns={owns} single={} multi={} child_owned={child_owned} single_equiv={single_equiv}",
             single_cases.len(), multi_cases.len());
}

/// [MODEL -> GUARD: test_e4b_owns_range_and_readers_bound_to_thread_proc_guard]
/// `thread_of`, `ps` and `budget_sample` over five thread tables (3 x 5 = 15
/// cases; the two single-thread tables give the answers of the readers
/// before Stage E4b), and `service_status` over 12 cases (the process checks,
/// one thread, and a live child after the main thread exited; the 11
/// single-thread cases equal the reader before Stage E4b).
#[test]
fn test_e4b_model_readers_and_service_status() {
    const PID: u16 = 6;
    let p = ModelProc { present: true, pid: PID, thread: 3, exit_code: 0, generation: 2, reaping: false, retained: false, spawned: false };
    let table = |rows: &[(usize, ModelThread)]| {
        let mut ts = [FREE; MAX_THREADS];
        for &(i, t) in rows {
            ts[i] = t;
        }
        ts
    };
    let single_live = table(&[(3, live(PID, 1, NO_CPU))]);
    let single_exited = table(&[(3, exited(PID, 7, NO_CPU))]);
    let child_live = table(&[(3, exited(PID, 0, NO_CPU)), (4, live(9, 1, NO_CPU)), (5, live(PID, 1, NO_CPU))]);
    let siblings = table(&[(3, live(PID, 1, 0)), (5, live(PID, 1, NO_CPU)), (9, live(PID, 1, NO_CPU))]);
    let gate = table(&[(3, live(PID, 3, NO_CPU)), (5, live(PID, 1, 1)), (7, live(PID, 1, NO_CPU))]);
    // (table, thread_of, ps row, budget sample, single-threaded)
    let scenarios = [
        (&single_live, Some(3), (3, false, 0), Some(3), true),
        (&single_exited, Some(3), (3, true, 7), Some(3), true),
        (&child_live, Some(5), (5, false, 0), Some(5), false),
        (&siblings, Some(3), (3, false, 0), Some(5), false),
        (&gate, Some(3), (3, false, 0), Some(7), false),
    ];
    let mut readers = 0;
    let mut single_equiv = 0;
    for (i, (ts, of, row, sample, single)) in scenarios.iter().enumerate() {
        // A process with siblings holds their stack records.
        let q = ModelProc { spawned: !*single, ..p };
        assert_eq!(thread_of(&q, ts), *of, "thread_of scenario {}", i + 1);
        assert_eq!(ps_row(&q, ts), *row, "ps scenario {}", i + 1);
        assert_eq!(budget_sample(&q, ts), *sample, "budget_sample scenario {}", i + 1);
        readers += 3;
        if *single {
            assert_eq!(thread_of_before(&p), *of);
            assert_eq!(ps_row_before(&p, ts), *row);
            assert_eq!(budget_sample_before(&p, ts), *sample);
            single_equiv += 3;
        }
    }
    // Stage E4c1 (E4b review binding): end to end over the real rules. A
    // spawned process runs main (tid 3) and a sibling (tid 5); main exits
    // with A, then the sibling exits last with B. `exit_thread_decision`
    // leaves the process running after the first exit and stamps B after the
    // last; `ps` then shows (3, dead, B) where the reader before Stage E4b
    // showed main's own A.
    const A: i64 = 3;
    const B: i64 = 42;
    let mut ts = table(&[(3, live(PID, 1, NO_CPU)), (5, live(PID, 1, NO_CPU))]);
    let (mut state, mut live_threads, mut code) = (S_RUNNING, 2u16, 0i64);
    for (tid, exit) in [(3usize, A), (5, B)] {
        ts[tid] = exited(PID, exit, NO_CPU);
        match exit_thread_decision(live_threads, state, exit) {
            ProcUpdate::Decrement { live_after } => live_threads = live_after,
            ProcUpdate::Last { state: s, code: c } => {
                live_threads = 0;
                state = s;
                code = c;
            }
            other => panic!("unexpected {other:?}"),
        }
    }
    assert_eq!((state, live_threads, code), (S_ZOMBIE, 0, B));
    let q = ModelProc { exit_code: code, spawned: true, ..p };
    let shown = ps_row(&q, &ts);
    let before = ps_row_before(&q, &ts);
    assert_eq!(shown, (3, true, B), "ps shows the process code after the main thread exited first");
    assert_eq!(before, (3, true, A), "the reader before Stage E4b showed the main thread's own code");
    assert_ne!(shown, before);
    println!("STAGEE4B_PS_E2E main_code={A} last_code={B} shown={} before={} spawned=1", shown.2, before.2);
    let key = u64::from(PID) | (2u64 << 32);
    let with = |f: &dyn Fn(&mut ModelProc)| {
        let mut q = p;
        f(&mut q);
        q
    };
    let single_resident = table(&[(3, exited(PID, 0, 2))]);
    let status_cases: [(u64, ModelProc, &[ModelThread; MAX_THREADS], Status, bool); 12] = [
        (2u64 << 32, p, &single_live, Status::Pending, true),
        (u64::from(PID), p, &single_live, Status::Pending, true),
        (key | 0x1_0000, p, &single_live, Status::Pending, true),
        (key, with(&|q| q.generation = 3), &single_live, Status::Retired, true),
        (key, with(&|q| q.generation = 1), &single_live, Status::Pending, true),
        (key, with(&|q| q.reaping = true), &single_live, Status::Pending, true),
        (key, with(&|q| q.retained = true), &single_live, Status::Pending, true),
        (key, with(&|q| q.present = false), &single_live, Status::Retired, true),
        (key, p, &single_live, Status::Alive, true),
        (key, p, &single_exited, Status::Dead, true),
        (key, p, &single_resident, Status::Pending, true),
        (key, p, &child_live, Status::Alive, false),
    ];
    let mut status = 0;
    let mut status_equiv = 0;
    for (i, (k, q, ts, want, single)) in status_cases.iter().enumerate() {
        assert_eq!(service_status(*k, q, ts), *want, "status case {}", i + 1);
        if *single {
            assert_eq!(service_status_before(*k, q, ts), *want, "status case {} before E4b", i + 1);
            status_equiv += 1;
        }
        status += 1;
    }
    // A kill still deposited on a live child keeps the service pending.
    let mut killed = child_live;
    killed[5].kill_requested = true;
    assert_eq!(service_status(key, &p, &killed), Status::Pending);
    assert_eq!(Status::Dead, service_status(key, &p, &single_exited));
    println!("STAGEE4B_MODEL readers={readers} status={status} single_equiv={single_equiv} status_equiv={status_equiv}");
}

/// [REAL] Binding from the Stage E4a reviews: the main thread exits first
/// with code A, a sibling exits last with code B, so the process exit code is
/// B; `ps` shows B on the main row. Live threads still win, a main slot
/// outside the table still prints the process code, and a process that never
/// spawned gets exactly the Stage E4a row (`select_ps_row`).
#[test]
fn test_e4b_ps_row_shows_process_exit_code_after_main_exits_first() {
    const A: i64 = 3;
    const B: i64 = 42;
    let view = |dead: bool| ThreadView { present: true, pid_matches: true, dead, resident: false, kill_requested: false, affinity: 1 };
    let table = |rows: &[(usize, bool)]| {
        let mut v = [ThreadView::default(); MAX_THREADS];
        for &(i, dead) in rows {
            v[i] = view(dead);
        }
        v
    };
    let all_dead = table(&[(3, true), (5, true)]);
    let single_dead = table(&[(3, true)]);
    let main_live = table(&[(3, false), (5, true)]);
    let child_live = table(&[(3, true), (5, false)]);
    let empty = table(&[]);
    // (main tid, table, spawned, expected row)
    let cases = [
        (3, &all_dead, true, PsRow::LastExit { tid: 3, code: B }),
        (3, &single_dead, true, PsRow::LastExit { tid: 3, code: B }),
        (3, &main_live, true, PsRow::Thread(3)),
        (3, &child_live, true, PsRow::Thread(5)),
        (40, &empty, true, PsRow::Exited { code: B }),
        (3, &single_dead, false, PsRow::Thread(3)),
    ];
    let mut last_exit = 0;
    for (i, (main, t, spawned, want)) in cases.iter().enumerate() {
        let got = select_ps_row_with_exit(*main, B, *spawned, &t[..]);
        assert_eq!(got, *want, "ps exit case {}", i + 1);
        // The code the row prints, as `proc::ps` does: a `Thread` row prints
        // that thread's own code (main exited with A, the sibling with B).
        let printed = match got {
            PsRow::Thread(tid) if tid == *main => A,
            PsRow::Thread(_) => B,
            PsRow::LastExit { code, .. } | PsRow::Exited { code } => code,
        };
        if let PsRow::LastExit { .. } = got {
            assert_ne!(printed, A, "never the main thread's own code");
            last_exit += 1;
        }
        if !*spawned {
            assert_eq!(printed, A, "a process that never spawned prints the main thread's code");
        }
    }
    let mut unspawned_equiv = 0;
    for t in [&all_dead, &single_dead, &main_live, &child_live, &empty] {
        for main in [3u16, 40] {
            assert_eq!(select_ps_row_with_exit(main, B, false, &t[..]), select_ps_row(main, B, &t[..]));
            unspawned_equiv += 1;
        }
    }
    println!("STAGEE4B_PS_EXIT cases={} last_exit={last_exit} unspawned_equiv={unspawned_equiv}", cases.len());
}
