//! Host checks for Stage E4c2: the multi-thread teardown rewrites of
//! `proc.rs`. `exit_current` takes the whole process down (the caller is
//! counted out once, a running process is zombified, its thread group is
//! sealed in the same `sched.runq` section, siblings off every CPU die there
//! and resident ones get the kill deposited); `terminate_checked` refuses
//! when any thread of the process is the caller and kills every live
//! thread; `kill` stamps a process only when nothing of it is alive;
//! `finish_thread` applies a deposited kill only to a thread that was still
//! alive (`rules::finish_kill_decision`), hands back a held group exit and
//! frees a spawned thread's slot; `join` waits for every thread;
//! `reap_checked` waits for, reclaims and clears every thread and stack
//! record of the process and releases its group. The one
//! `t.fpu.sanitize_zero();` + `t.fs_base = 0;` reset is factored into
//! `clear_thread_slot_locked`.
//!
//! `proc.rs` cannot build on the host. [GUARD] tests read its source (comment
//! lines removed). The [MODEL -> GUARD] tests run the steps the rewritten
//! functions take over the real `thread_proc` decisions; the guards pin the
//! real functions to the same steps.
use groups::thread_proc::{
    exit_thread_decision, finish_kill_decision, is_live_thread, kill_fallback_decision, ProcUpdate, S_KILLED,
    S_RUNNING, S_ZOMBIE,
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

/// The body of the function whose signature line is `head`, up to the first
/// closing brace in column 0.
fn body<'a>(code: &'a str, head: &str) -> &'a str {
    between(code, head, "\n}\n")
}

const EXIT: &str = "pub fn exit_current(code: i64) -> ! {";
const EXIT_THREAD: &str = "pub(crate) fn exit_thread_current(code: i64) -> ! {";
const TERMINATE: &str = "fn terminate_checked(pid: u16, code: i64, owner: Option<u64>, local_budget: bool) -> bool {";
const FINISH: &str = "\nfn finish_thread(tid: u16) {";
const KILL: &str = "pub fn kill(pid: u16) -> bool {";
const JOIN: &str = "pub fn join(pid: u16) -> Option<i64> {";
const REAP: &str = "\nfn reap_checked(pid: u16, owner: Option<u64>) -> Option<i64> {";

/// The `sched.runq` section of each process-death path: (function, start of
/// the section, end of the section, where it reads the process generation).
const SECTIONS: [(&str, &str, &str, &str); 4] = [
    (EXIT, "    let (waitq_cleanup, siblings) = {\n        let mut sg = lock_sched();", "        (wq, siblings)\n    };",
     "            p.generation\n        };"),
    (TERMINATE, "    let invariant = {\n        let mut sg = lock_sched();", "        invariant\n    };",
     "let generation = table(&mut sg)[pid as usize].generation;"),
    (FINISH, "    let (waitq_cleanup, invariant) = {\n        let mut sg = lock_sched();", "        (wq_cleanup, invariant)\n    };",
     "let generation = p.generation;"),
    (EXIT_THREAD, "    let (waitq_cleanup, invariant) = {\n        let mut sg = lock_sched();", "        (wq, invariant)\n    };",
     "let generation = p.generation;"),
];

// ---- Tests ------------------------------------------------------------------

/// [GUARD] Every path that ends a process seals its thread group through
/// `live::kill_process_locked` with the process generation, inside the
/// `sched.runq` section that makes the process (or its last thread) dead:
/// `exit_current`, `terminate_checked`, `finish_thread` (a kill that takes
/// the last live thread) and `exit_thread_current` (the last thread). Those
/// are the only four seal sites. Stage E4c1 review item: `exit_thread_current`
/// records the thread's own code (`t.exit_code = code;`) before it marks the
/// thread `Terminated`.
#[test]
fn test_e4c2_every_process_death_seals_group_under_sched_guard() {
    let code = code_only(PROC);
    let mut seal_sites = 0;
    let mut generation_bound = 0;
    for (head, start, end, read) in SECTIONS {
        let f = body(&code, head);
        let section = between(f, start, end);
        let seal = once(section, "kill_process_locked(&mut sg, pid, generation);");
        assert!(once(section, read) < seal, "`{head}` seals the generation it read under the guard");
        assert_eq!(f.matches("kill_process_locked(").count(), 1, "`{head}` has one seal site");
        seal_sites += 1;
        generation_bound += 1;
    }
    assert_eq!(code.matches("kill_process_locked(").count(), 4, "the four process-death paths only");
    // exit_current seals unconditionally, after the caller is counted out.
    let exit = body(&code, EXIT);
    in_order(exit, &[
        "p.live_threads = p.live_threads.saturating_sub(1);",
        "p.generation\n        };",
        "crate::thread_kernel::live::kill_process_locked(&mut sg, pid, generation);",
    ]);
    // finish_thread and exit_thread_current seal only on the Last arm.
    let finish = body(&code, FINISH);
    in_order(finish, &[
        "rules::ProcUpdate::Last { state, code } => {\n                    p.live_threads = 0;\n                    p.exit_code = code;\n                    p.state = state;\n                    true",
        "if seal {\n                crate::thread_kernel::live::kill_process_locked(&mut sg, pid, generation);\n            }",
    ]);
    // terminate_checked seals once there is a live thread to kill, before
    // the first deposit or kill.
    let term = body(&code, TERMINATE);
    in_order(term, &[
        "if all_threads_dead_locked(&mut sg, pid) {\n            return false;\n        }",
        "crate::thread_kernel::live::kill_process_locked(&mut sg, pid, generation);",
        "for s in 1..MAX_THREADS as u16 {",
        "t.kill_requested = true;",
    ]);
    // Stage E4c1 review: the thread's own exit code is written in
    // exit_thread_current, in its section, before the thread is dead.
    let ex = body(&code, EXIT_THREAD);
    let exit_thread_code = ex.matches("            t.exit_code = code;\n").count();
    assert_eq!(exit_thread_code, 1);
    in_order(ex, &[
        "let mut sg = lock_sched();",
        "t.kill_requested = false;",
        "            t.exit_code = code;\n            t.state = ThreadState::Terminated;\n",
        "match rules::exit_thread_decision(p.live_threads, p.state, code) {",
    ]);
    println!(
        "STAGEE4C2_SEAL seal_sites={seal_sites} sections={} generation_bound={generation_bound} exit_thread_code={exit_thread_code}",
        SECTIONS.len()
    );
}

/// [GUARD] No waitq entry is removed under `sched.runq` (the bucket lock is
/// rank 1, below it): in each of the four death paths the section holds no
/// `waitq::remove_entry`, and the removal follows it. The helpers that run
/// inside the section (`end_siblings_locked`, `kill_thread_now_locked`)
/// take no lock and remove nothing; `exit_current` removes its siblings'
/// entries through `SiblingEnd::finish` after the section.
#[test]
fn test_e4c2_exit_and_terminate_waitq_cleanup_outside_sched_guard() {
    let code = code_only(PROC);
    let mut waitq_outside = 0;
    for (head, start, end, _) in SECTIONS {
        let f = body(&code, head);
        let section = between(f, start, end);
        assert!(!section.contains("waitq::remove_entry"), "`{head}`: waitq entry removed under sched.runq");
        assert!(!section.contains("return_to_scheduler"));
        let after = &f[f.find(end).unwrap()..];
        assert!(after.contains("crate::waitq::remove_entry("), "`{head}`: waitq entry removed after the section");
        waitq_outside += 1;
    }
    let mut helpers_lock_free = 0;
    for head in [
        "fn end_siblings_locked(sg: &mut SchedGuard, pid: u16, tid: u16, code: i64) -> SiblingEnd {",
        "fn kill_thread_now_locked(t: &mut Thread, code: i64) -> Option<(u8, u64)> {",
    ] {
        let f = body(&code, head);
        for banned in ["lock_sched", "remove_entry", ".lock()", "smp::reschedule("] {
            assert!(!f.contains(banned), "`{banned}` in `{head}`");
        }
        helpers_lock_free += 1;
    }
    let finish = between(&code, "impl SiblingEnd {\n    fn finish(&self) {", "\n    }\n}\n");
    in_order(finish, &[
        "for &(tid, b, g) in &self.waitq[..self.len] {\n            crate::waitq::remove_entry(b, tid, g);",
        "crate::arch::x86_64::smp::reschedule(cpu);",
    ]);
    assert!(!finish.contains("lock_sched"));
    let exit = body(&code, EXIT);
    in_order(exit, &[
        "let siblings = end_siblings_locked(&mut sg, pid, tid, code);",
        "        (wq, siblings)\n    };",
        "crate::waitq::remove_entry(b, tid, g);",
        "siblings.finish();",
        "return_to_scheduler();",
    ]);
    let term = body(&code, TERMINATE);
    in_order(term, &[
        "        invariant\n    };",
        "for &(s, b, g) in &waitq_cleanup[..cleanups] {\n        crate::waitq::remove_entry(b, s, g);",
        "crate::arch::x86_64::smp::reschedule(cpu as usize);",
        "if wait_kill_finalized(s, g) {",
    ]);
    println!("STAGEE4C2_WAITQ waitq_outside={waitq_outside} helpers_lock_free={helpers_lock_free} sibling_finish_after=1");
}

/// [GUARD] A-NEW-MUST-1. `exit_current` clears a deposited kill in the
/// section that makes the thread dead; `finish_thread` reads `was_alive`
/// before anything is applied, clears the request, changes the thread only
/// if it was alive, and updates the process only through
/// `rules::finish_kill_decision` (no direct `S_KILLED`). A thread that went
/// through `exit_current` or `exit_thread_current` is therefore never
/// counted out or sealed a second time by `finish_thread`.
#[test]
fn test_e4c2_exit_current_clears_kill_and_finish_checks_was_alive_guard() {
    let code = code_only(PROC);
    let exit = body(&code, EXIT);
    in_order(exit, &[
        "let mut sg = lock_sched();",
        "t.kill_requested = false;",
        "t.exit_code = code;",
        "t.state = if code < 0 {",
        "crate::ipc::port_release_waiter(was_blocked_on);",
        "p.live_threads = p.live_threads.saturating_sub(1);",
        "if p.state == S_RUNNING {\n                p.exit_code = code;\n                p.state = S_ZOMBIE;\n            }",
    ]);
    assert_eq!(exit.matches("p.live_threads = ").count(), 1, "the caller is counted out once");
    let finish = body(&code, FINISH);
    let steps = [
        "if t.kill_requested {",
        "let was_alive = !t.state.is_dead();",
        "t.kill_requested = false;",
        "kill_update = Some((pid, kill_code, was_alive));",
        "if let Some((_, kill_code, true)) = kill_update {\n                t.exit_code = kill_code;",
        "crate::ipc::port_release_waiter(was_blocked_on);",
        "t.run_cpu = NO_CPU;",
        "if let Some((pid, kill_code, was_alive)) = kill_update {",
        "match rules::finish_kill_decision(was_alive, p.live_threads, p.state, kill_code) {",
        "rules::ProcUpdate::Decrement { live_after } => {\n                    p.live_threads = live_after;\n                    false",
        "rules::ProcUpdate::NoOp => false,",
    ];
    in_order(finish, &steps);
    let finish_live_writes = finish.matches("p.live_threads = ").count();
    assert_eq!(finish_live_writes, 2, "only the Last and Decrement arms");
    let direct_stamp = finish.matches("S_KILLED").count() + finish.matches("S_ZOMBIE").count();
    assert_eq!(direct_stamp, 0);
    assert_eq!(finish.matches("t.kill_requested = false;").count(), 1);
    println!(
        "STAGEE4C2_KILL_GUARD exit_clears=1 was_alive=1 finish_steps={} finish_live_writes={finish_live_writes} direct_stamp={direct_stamp}",
        steps.len()
    );
}

/// [GUARD] `terminate_checked` refuses before any deposit when any thread of
/// the process is the caller, and kills every live thread; `kill` stamps
/// only through `rules::kill_fallback_decision` and returns false otherwise;
/// `join` waits for every thread (`drive_until_all_dead`); `reap_checked`
/// requires every thread dead, waits for every slot to be off its CPU,
/// reclaims mapped stack records before the final flush and pending ones
/// after it, resets `thread_stacks`/`live_threads`, releases the group and
/// clears every slot through `clear_thread_slot_locked`; `finish_thread`
/// hands back a held group exit and frees a dead spawned thread's slot
/// through the same helper.
#[test]
fn test_e4c2_terminate_kill_join_reap_multi_thread_guard() {
    let code = code_only(PROC);
    let term = body(&code, TERMINATE);
    in_order(term, &[
        "let current = sched().current;",
        "if c.present && c.pid == pid {\n                return false;\n            }",
        "if all_threads_dead_locked(&mut sg, pid) {",
        "for s in 1..MAX_THREADS as u16 {",
        "if !t.present || t.pid != pid || t.state.is_dead() {",
        "t.kill_requested = true;",
        "let wq = kill_thread_now_locked(t, code);",
        "runq_take(&mut sg, s);",
        "match rules::finish_kill_decision(true, p.live_threads, p.state, code) {",
        // Stage E5b (E4c2 review S1): each deposit waits on its slot and
        // generation, and the withdrawal touches only that generation.
        "for &(s, _, g) in &resident[..deposits] {",
        "if wait_kill_finalized(s, g) {",
        "for &(r, _, g) in &resident[..deposits] {",
        "if t.present && t.pid == pid && t.generation == g && !t.state.is_dead() {",
        "t.kill_requested = false;\n                t.kill_code = 0;",
    ]);
    assert_eq!(term.matches("S_KILLED").count(), 0, "the process is stamped from the decision");
    let kill = body(&code, KILL);
    in_order(kill, &[
        "if terminate(pid, -1) {",
        "let any_non_dead = !all_threads_dead_locked(&mut sg, pid);",
        "if !rules::kill_fallback_decision(p.live_threads, any_non_dead) {\n            return false;\n        }",
        "p.state = S_KILLED;\n        p.exit_code = -1;\n        true",
    ]);
    let join = body(&code, JOIN);
    in_order(join, &[
        "if !drive_until_all_dead(pid) {",
        "Some(process_exit_code_locked(&mut sg, pid, tid))",
    ]);
    assert!(!join.contains("drive_until_dead(tid)"));
    let all = body(&code, "fn drive_until_all_dead(pid: u16) -> bool {");
    // Stage E6a: the target (a live thread and its slot's generation) is
    // chosen by the pure `next_live_thread_target`.
    in_order(all, &[
        "for _ in 0..2 * MAX_THREADS {",
        "let view = rules::ThreadView { present: t.present, pid_matches: t.pid == pid, dead: t.state.is_dead(),",
        "*slot = (view, t.generation);",
        "rules::next_live_thread_target(&slots)",
        "let Some((s, generation)) = next else { return true };",
        "if !drive_until_dead(s, generation) {\n            return false;",
    ]);
    let reap = body(&code, REAP);
    let reap_steps = [
        "|| !all_threads_dead_locked(&mut sg, pid) {",
        "threads(&mut sg)[tid as usize].generation",
        "if !wait_not_resident(tid, main_generation) {",
        "(s != tid && t.present && t.pid == pid).then_some(t.generation)",
        "if !wait_not_resident(s, g) {",
        "shootdown_rt::retire_space(pid);",
        "let code = process_exit_code_locked(&mut sg, pid, tid);",
        "shootdown_rt::reap_user_memory(pid, runs.as_slice())",
        "if r.state == rules::StackSlotState::RetiredUnmappedPendingFlush {\n            continue;",
        "shootdown_rt::unmap_reclaim(pid, lo, r.stack_pages, usable_phys)",
        "shootdown_rt::flush_before_destroy(pid)",
        "if r.state != rules::StackSlotState::RetiredUnmappedPendingFlush {\n            continue;",
        "aspace.destroy();",
        "p.thread_stacks = NO_THREAD_STACKS;\n            p.live_threads = 0;",
        "crate::thread_kernel::live::release_process_locked(&mut sg, pid, generation)",
        "clear_thread_slot_locked(t);",
        "runs.commit();",
    ];
    in_order(reap, &reap_steps);
    assert_eq!(reap.matches("drop_stack_record(pid, generation, i);").count(), 2);
    let finish = body(&code, FINISH);
    let finish_steps = [
        "t.run_cpu = NO_CPU;",
        "Some((t.pid, t.exit_group_op.take(), t.exit_group_id.take()))",
        "crate::thread_kernel::live::finish_exited_member_locked(&mut sg, pid, op, id);",
        "r.state = rules::StackSlotState::RetiredMapped;\n                        r.owner_tid = 0;",
        "if main_tid != 0 && main_tid != tid {\n                clear_thread_slot_locked(&mut threads(&mut sg)[tid as usize]);",
        "set_current_idle();",
    ];
    in_order(finish, &finish_steps);
    let clear = body(&code, "fn clear_thread_slot_locked(t: &mut Thread) {");
    once(clear, "    t.fpu.sanitize_zero();\n    t.fs_base = 0;\n");
    assert_eq!(clear.lines().skip(1).count(), 11);
    assert!(clear.lines().skip(1).all(|l| l.starts_with("    t.")), "one field reset per line at 4 spaces");
    let clear_slot_callers = code.matches("clear_thread_slot_locked(").count() - 1;
    assert_eq!(clear_slot_callers, 2, "reap_checked and finish_thread");
    assert_eq!(PROC.matches("            t.fpu.sanitize_zero();\n            t.fs_base = 0;\n").count(), 0);
    assert_eq!(PROC.matches(".fs_base = ").count(), 4, "spawn reset, slot clear, set-TLS, spawned thread (Stage E5b)");
    assert_eq!(code.matches("thread_proc::").count(), 2, "the rules alias is used");
    println!(
        "STAGEE4C2_MT_GUARD current_scan=1 fallback_refuses=1 join_all=1 reap_steps={} finish_steps={} clear_slot_callers={clear_slot_callers}",
        reap_steps.len(),
        finish_steps.len()
    );
}

// ---- Model of the teardown paths -------------------------------------------

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ModelThread {
    present: bool,
    pid: u16,
    dead: bool,
    resident: bool,
    kill_requested: bool,
    kill_code: i64,
    exit_code: i64,
    /// Waitq generation of a parked thread (0: none).
    waitq_gen: u64,
}

const EMPTY: ModelThread = ModelThread {
    present: false, pid: 0, dead: true, resident: false, kill_requested: false, kill_code: 0, exit_code: 0,
    waitq_gen: 0,
};

fn thread(pid: u16) -> ModelThread {
    ModelThread { present: true, pid, dead: false, ..EMPTY }
}

fn resident(pid: u16) -> ModelThread {
    ModelThread { resident: true, ..thread(pid) }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Stack {
    Live(u16),
    RetiredMapped,
    PendingFlush,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct Model {
    state: u8,
    exit_code: i64,
    live_threads: u16,
    main: u16,
    threads: [ModelThread; 8],
    /// Group seal transitions and seal calls (the seal is idempotent).
    sealed: bool,
    seal_calls: u32,
    stacks: [Option<Stack>; 7],
    /// Waitq entries still queued: (tid, generation).
    waitq: Vec<(u16, u64)>,
    current: u16,
}

const PID: u16 = 5;

impl Model {
    fn new(threads: &[ModelThread]) -> Self {
        let mut t = [EMPTY; 8];
        t[1..=threads.len()].copy_from_slice(threads);
        let live = threads.iter().filter(|x| !x.dead).count() as u16;
        let waitq = (1..=threads.len() as u16).filter(|&i| t[i as usize].waitq_gen != 0).map(|i| (i, t[i as usize].waitq_gen)).collect();
        Model {
            state: S_RUNNING, exit_code: 0, live_threads: live, main: 1, threads: t, sealed: false, seal_calls: 0,
            stacks: [None; 7], waitq, current: 0,
        }
    }

    fn seal(&mut self) {
        self.seal_calls += 1;
        self.sealed = true;
    }

    fn all_dead(&self) -> bool {
        !self.threads.iter().skip(1).any(|t| is_live_thread(t.present, t.pid == PID, t.dead))
    }

    /// `kill_thread_now_locked` + the post-lock waitq removal.
    fn kill_now(&mut self, s: u16, code: i64) -> Option<(u16, u64)> {
        let t = &mut self.threads[s as usize];
        t.exit_code = code;
        t.dead = true;
        t.kill_requested = false;
        let g = core::mem::take(&mut t.waitq_gen);
        if g != 0 { Some((s, g)) } else { None }
    }

    fn remove_waitq(&mut self, cleanup: &[(u16, u64)]) {
        for &(tid, g) in cleanup {
            self.waitq.retain(|&e| e != (tid, g));
        }
    }

    /// `exit_current` (Stage E4c2).
    fn exit_current(&mut self, tid: u16, code: i64) {
        let mut cleanup = Vec::new();
        {
            let t = &mut self.threads[tid as usize];
            t.kill_requested = false;
            t.exit_code = code;
            t.dead = true;
            let g = core::mem::take(&mut t.waitq_gen);
            if g != 0 {
                cleanup.push((tid, g));
            }
        }
        self.live_threads = self.live_threads.saturating_sub(1);
        if self.state == S_RUNNING {
            self.exit_code = code;
            self.state = S_ZOMBIE;
        }
        self.seal();
        for s in 1..8u16 {
            let t = self.threads[s as usize];
            if s == tid || !t.present || t.pid != PID || t.dead {
                continue;
            }
            if t.resident {
                let t = &mut self.threads[s as usize];
                t.kill_requested = true;
                t.kill_code = code;
                continue;
            }
            if let Some(e) = self.kill_now(s, code) {
                cleanup.push(e);
            }
            self.live_threads = self.live_threads.saturating_sub(1);
        }
        self.remove_waitq(&cleanup);
    }

    /// `exit_thread_current` (Stage E4c1).
    fn exit_thread_current(&mut self, tid: u16, code: i64) -> ProcUpdate {
        let t = &mut self.threads[tid as usize];
        t.kill_requested = false;
        t.exit_code = code;
        t.dead = true;
        let d = exit_thread_decision(self.live_threads, self.state, code);
        match d {
            ProcUpdate::Last { state, code } => {
                self.live_threads = 0;
                self.exit_code = code;
                self.state = state;
                self.seal();
            }
            ProcUpdate::Decrement { live_after } => self.live_threads = live_after,
            ProcUpdate::NoOp | ProcUpdate::Invariant => {}
        }
        d
    }

    /// `finish_thread` (Stage E4c2): the thread leaves its CPU.
    fn finish_thread(&mut self, tid: u16) -> ProcUpdate {
        let mut d = ProcUpdate::NoOp;
        let t = self.threads[tid as usize];
        if t.kill_requested {
            let was_alive = !t.dead;
            self.threads[tid as usize].kill_requested = false;
            if was_alive {
                let x = &mut self.threads[tid as usize];
                x.exit_code = t.kill_code;
                x.dead = true;
                x.waitq_gen = 0;
            }
            d = finish_kill_decision(was_alive, self.live_threads, self.state, t.kill_code);
            match d {
                ProcUpdate::Last { state, code } => {
                    self.live_threads = 0;
                    self.exit_code = code;
                    self.state = state;
                    self.seal();
                }
                ProcUpdate::Decrement { live_after } => self.live_threads = live_after,
                ProcUpdate::NoOp | ProcUpdate::Invariant => {}
            }
        }
        let x = &mut self.threads[tid as usize];
        x.resident = false;
        if x.dead {
            for r in self.stacks.iter_mut().flatten() {
                if let Stack::Live(owner) = *r {
                    if owner == tid {
                        *r = Stack::RetiredMapped;
                    }
                }
            }
            if self.main != tid {
                self.threads[tid as usize] = ModelThread { present: false, dead: true, ..self.threads[tid as usize] };
            }
        }
        d
    }

    /// `terminate_checked` (Stage E4c2), with every deposit landing.
    fn terminate(&mut self, code: i64) -> bool {
        let c = self.threads[self.current as usize];
        if self.current != 0 && c.present && c.pid == PID {
            return false;
        }
        if self.all_dead() {
            return false;
        }
        self.seal();
        let mut cleanup = Vec::new();
        let mut deposits = Vec::new();
        for s in 1..8u16 {
            let t = self.threads[s as usize];
            if !t.present || t.pid != PID || t.dead {
                continue;
            }
            if t.resident {
                let t = &mut self.threads[s as usize];
                t.kill_requested = true;
                t.kill_code = code;
                deposits.push(s);
                continue;
            }
            if let Some(e) = self.kill_now(s, code) {
                cleanup.push(e);
            }
            match finish_kill_decision(true, self.live_threads, self.state, code) {
                ProcUpdate::Last { state, code } => {
                    self.live_threads = 0;
                    self.exit_code = code;
                    self.state = state;
                }
                ProcUpdate::Decrement { live_after } => self.live_threads = live_after,
                ProcUpdate::NoOp | ProcUpdate::Invariant => {}
            }
        }
        self.remove_waitq(&cleanup);
        for s in deposits {
            self.finish_thread(s);
        }
        true
    }

    /// `kill` (Stage E4c2) when `terminate` refused.
    fn kill_fallback(&mut self) -> bool {
        let any_non_dead = !self.all_dead();
        if !kill_fallback_decision(self.live_threads, any_non_dead) {
            return false;
        }
        self.state = S_KILLED;
        self.exit_code = -1;
        true
    }

    /// `join` / reap code (Stage E4c2).
    fn exit_code_reported(&self) -> i64 {
        if self.stacks.iter().any(Option::is_some) { self.exit_code } else { self.threads[self.main as usize].exit_code }
    }

    /// `reap_checked` (Stage E4c2): (mapped reclaimed before the flush,
    /// pending freed after it, slots cleared).
    fn reap(&mut self) -> Option<(u32, u32, u32)> {
        if !self.all_dead() || self.threads.iter().any(|t| t.present && t.pid == PID && t.resident) {
            return None;
        }
        let mapped = self.stacks.iter().flatten().filter(|r| !matches!(r, Stack::PendingFlush)).count() as u32;
        let pending = self.stacks.iter().flatten().filter(|r| matches!(r, Stack::PendingFlush)).count() as u32;
        self.stacks = [None; 7];
        self.live_threads = 0;
        self.seal();
        let mut cleared = 0;
        for (s, t) in self.threads.iter_mut().enumerate().skip(1) {
            if t.present && t.pid == PID || s == self.main as usize {
                *t = EMPTY;
                cleared += 1;
            }
        }
        Some((mapped, pending, cleared))
    }
}

/// One single-threaded process before Stage E4c2: (process state, process
/// code, thread dead, thread code, reported code).
type Outcome = (u8, i64, bool, i64, i64);

fn outcome(m: &Model) -> Outcome {
    let t = m.threads[m.main as usize];
    (m.state, m.exit_code, t.dead, t.exit_code, m.exit_code_reported())
}

/// [MODEL -> GUARD: test_e4c2_terminate_kill_join_reap_multi_thread_guard]
/// Six single-threaded, non-racing paths give what they gave at Stage E0
/// (the expected values are the E0 behaviour, read from the E0 bodies):
/// `SYS_EXIT`, a fault, a remote terminate of a thread off its CPU, of a
/// resident thread (deposit, then `finish_thread`), `kill` of a zombie, and
/// the reap. The two deliberate changes are checked apart: on the mid-exit
/// kill race exit wins, and `kill` of the caller's own process is refused.
#[test]
fn test_e4c2_model_single_thread_non_racing_teardown_equiv() {
    let mut single_equiv = 0;

    // 1. SYS_EXIT 0: E0 stamped S_ZOMBIE/0 and the thread Terminated/0.
    let mut m = Model::new(&[thread(PID)]);
    m.exit_current(1, 0);
    assert_eq!(outcome(&m), (S_ZOMBIE, 0, true, 0, 0));
    assert_eq!((m.live_threads, m.sealed), (0, true));
    single_equiv += 1;

    // 2. A fault (exit_current(-14)): S_ZOMBIE/-14, the thread Faulted/-14.
    let mut m = Model::new(&[ModelThread { waitq_gen: 77, ..thread(PID) }]);
    m.exit_current(1, -14);
    assert_eq!(outcome(&m), (S_ZOMBIE, -14, true, -14, -14));
    assert!(m.waitq.is_empty(), "its waitq entry is removed");
    single_equiv += 1;

    // 3. terminate(pid, 9) of a thread off its CPU: killed where it stands,
    //    S_KILLED/9, true.
    let mut m = Model::new(&[ModelThread { waitq_gen: 12, ..thread(PID) }]);
    assert!(m.terminate(9));
    assert_eq!(outcome(&m), (S_KILLED, 9, true, 9, 9));
    assert_eq!((m.live_threads, m.waitq.len()), (0, 0));
    single_equiv += 1;

    // 4. terminate(pid, -1) of a resident thread: deposit, applied by
    //    finish_thread on its CPU: S_KILLED/-1, true.
    let mut m = Model::new(&[resident(PID)]);
    assert!(m.terminate(-1));
    assert_eq!(outcome(&m), (S_KILLED, -1, true, -1, -1));
    assert!(!m.threads[1].kill_requested && m.live_threads == 0);
    single_equiv += 1;

    // 5. kill of a zombie: terminate refuses (dead), the fallback stamps
    //    S_KILLED/-1 and reports true; join still reports the thread's code.
    let mut m = Model::new(&[thread(PID)]);
    m.exit_current(1, 3);
    assert!(!m.terminate(-1));
    assert!(m.kill_fallback());
    assert_eq!(outcome(&m), (S_KILLED, -1, true, 3, 3));
    single_equiv += 1;

    // 6. Reap after exit: the code is the thread's, every slot is cleared.
    let mut m = Model::new(&[thread(PID)]);
    m.exit_current(1, 4);
    let code = m.exit_code_reported();
    assert_eq!(m.reap(), Some((0, 0, 1)));
    assert_eq!((code, m.live_threads, m.threads[1].present), (4, 0, false));
    single_equiv += 1;

    // Deliberate change 1 (exit wins): a kill deposited while the thread is
    // mid-exit. E0's finish_thread overwrote S_ZOMBIE/5 with S_KILLED/-1;
    // now the exit clears the request and the finish is a no-op.
    let mut m = Model::new(&[resident(PID)]);
    m.threads[1].kill_requested = true;
    m.threads[1].kill_code = -1;
    m.exit_current(1, 5);
    assert_eq!(m.finish_thread(1), ProcUpdate::NoOp);
    assert_eq!(outcome(&m), (S_ZOMBIE, 5, true, 5, 5));
    let exit_wins = 1;

    // Deliberate change 2: kill of the caller's own process. E0 stamped
    // S_KILLED/-1 and returned true; now nothing is stamped and it is false.
    let mut m = Model::new(&[resident(PID)]);
    m.current = 1;
    assert!(!m.terminate(-1));
    assert!(!m.kill_fallback());
    assert_eq!((m.state, m.exit_code), (S_RUNNING, 0));
    let self_kill_refused = 1;

    println!("STAGEE4C2_SINGLE single_equiv={single_equiv} exit_wins={exit_wins} self_kill_refused={self_kill_refused}");
}

/// [MODEL -> GUARD: test_e4c2_exit_current_clears_kill_and_finish_checks_was_alive_guard]
/// Ten multi-thread cases over the real decisions: no thread is counted
/// out twice, no zombie or killed process is re-stamped, every process
/// death seals the group (once more for a kill that takes the last thread
/// after a terminate already sealed it; the seal is idempotent), a waitq
/// entry of a recycled slot is never hit by a stale removal, and the reap
/// takes every record and slot. Case 5 is the Stage E4c1 review item: a
/// thread that left through `exit_thread_current` and then comes off its
/// CPU with a late kill is not counted out or sealed again.
#[test]
fn test_e4c2_model_multi_thread_exit_kill_race_and_slot_recycle() {
    let mut races = 0;
    let mut double_decrement = 0;
    let mut restamped = 0;
    let mut stale_waitq_hits = 0;
    let mut slots_freed = 0;
    let mut check = |m: &Model, live_before: u16, departed: u16| {
        if live_before.saturating_sub(m.live_threads) > departed {
            double_decrement += 1;
        }
        let live_now = m.threads.iter().skip(1).filter(|t| is_live_thread(t.present, t.pid == PID, t.dead)).count() as u16;
        assert_eq!(m.live_threads, live_now, "live_threads counts the live slots");
    };

    // 1. exit_current with two siblings off every CPU: both die in the
    //    section, their entries go after it; one seal.
    let mut m = Model::new(&[thread(PID), ModelThread { waitq_gen: 21, ..thread(PID) }, ModelThread { waitq_gen: 22, ..thread(PID) }]);
    m.exit_current(1, 7);
    check(&m, 3, 3);
    assert_eq!((m.state, m.exit_code, m.live_threads, m.seal_calls), (S_ZOMBIE, 7, 0, 1));
    assert!(m.waitq.is_empty());
    races += 1;

    // 2. exit_current with a resident sibling: deposit; its finish counts it
    //    out (Decrement to 0) without re-stamping or sealing again.
    let mut m = Model::new(&[thread(PID), resident(PID)]);
    m.exit_current(1, 2);
    assert_eq!(m.live_threads, 1);
    assert_eq!(m.finish_thread(2), ProcUpdate::Decrement { live_after: 0 });
    check(&m, 2, 2);
    assert_eq!((m.state, m.exit_code, m.seal_calls), (S_ZOMBIE, 2, 1));
    races += 1;

    // 3. terminate: the main thread resident, a sibling off its CPU. The
    //    sibling dies now, the main thread on its CPU and takes the process
    //    to S_KILLED; terminate sealed first, the Last kill seals again
    //    (idempotent).
    let mut m = Model::new(&[resident(PID), thread(PID)]);
    assert!(m.terminate(-9));
    check(&m, 2, 2);
    assert_eq!((m.state, m.exit_code, m.live_threads, m.seal_calls, m.sealed), (S_KILLED, -9, 0, 2, true));
    races += 1;

    // 4. A kill deposited on a resident sibling, which then exits the
    //    process itself before its CPU applies it: exit wins, finish no-op.
    let mut m = Model::new(&[thread(PID), resident(PID)]);
    m.threads[2].kill_requested = true;
    m.threads[2].kill_code = -1;
    m.exit_current(2, 8);
    assert_eq!(m.finish_thread(2), ProcUpdate::NoOp);
    check(&m, 2, 2);
    if (m.state, m.exit_code) != (S_ZOMBIE, 8) {
        restamped += 1;
    }
    assert_eq!(m.seal_calls, 1);
    races += 1;

    // 5. Stage E4c1 review: a sibling leaves through exit_thread_current
    //    (Decrement), a kill lands on it late, and its CPU runs finish_thread:
    //    no second decrement, no seal, nothing re-stamped.
    let mut m = Model::new(&[thread(PID), resident(PID)]);
    assert_eq!(m.exit_thread_current(2, 6), ProcUpdate::Decrement { live_after: 1 });
    m.threads[2].kill_requested = true;
    m.threads[2].kill_code = -1;
    assert_eq!(m.finish_thread(2), ProcUpdate::NoOp);
    check(&m, 2, 1);
    assert_eq!((m.state, m.live_threads, m.seal_calls, m.threads[2].exit_code), (S_RUNNING, 1, 0, 6));
    races += 1;

    // 6. The same for the last thread: exit_thread_current zombifies and
    //    seals once; the finish with a late kill neither decrements nor
    //    seals again.
    let mut m = Model::new(&[resident(PID)]);
    assert_eq!(m.exit_thread_current(1, 4), ProcUpdate::Last { state: S_ZOMBIE, code: 4 });
    m.threads[1].kill_requested = true;
    m.threads[1].kill_code = -1;
    assert_eq!(m.finish_thread(1), ProcUpdate::NoOp);
    check(&m, 1, 1);
    if (m.state, m.exit_code) != (S_ZOMBIE, 4) {
        restamped += 1;
    }
    assert_eq!((m.live_threads, m.seal_calls), (0, 1));
    races += 1;

    // 7. terminate from a sibling of the same process is refused before any
    //    deposit: nothing changes.
    let mut m = Model::new(&[resident(PID), resident(PID)]);
    m.current = 2;
    let before = m.clone();
    assert!(!m.terminate(-1));
    assert_eq!(m, before);
    races += 1;

    // 8. kill when terminate refused and a sibling still lives: no stamp,
    //    false.
    let mut m = Model::new(&[thread(PID), thread(PID)]);
    m.exit_thread_current(1, 0);
    assert!(!m.kill_fallback());
    assert_eq!((m.state, m.exit_code, m.live_threads), (S_RUNNING, 0, 1));
    races += 1;

    // 9. Slot recycle: a spawned thread (tid 2, waitq generation 40) dies
    //    with its entry still queued; finish frees its slot and retires its
    //    stack; a new thread on tid 2 queues generation 41; the removal of
    //    (2, 40) after the lock leaves the new entry alone.
    let mut m = Model::new(&[thread(PID), resident(PID)]);
    m.stacks[0] = Some(Stack::Live(2));
    m.threads[2].waitq_gen = 40;
    m.waitq.push((2, 40));
    m.threads[2].kill_requested = true;
    m.threads[2].kill_code = -1;
    let stale = (2u16, m.threads[2].waitq_gen);
    assert_eq!(m.finish_thread(2), ProcUpdate::Decrement { live_after: 1 });
    assert!(!m.threads[2].present);
    slots_freed += 1;
    assert_eq!(m.stacks[0], Some(Stack::RetiredMapped));
    m.threads[2] = ModelThread { waitq_gen: 41, ..thread(PID) };
    m.live_threads += 1;
    m.waitq.push((2, 41));
    m.remove_waitq(&[stale]);
    if !m.waitq.contains(&(2, 41)) {
        stale_waitq_hits += 1;
    }
    check(&m, 2, 0);
    races += 1;

    // 10. Reap after every thread is dead: one mapped and one pending stack
    //     record reclaimed (mapped before the flush, pending after), counts
    //     reset, every slot of the process cleared, the group sealed.
    let mut m = Model::new(&[thread(PID), thread(PID)]);
    m.stacks[0] = Some(Stack::RetiredMapped);
    m.stacks[1] = Some(Stack::PendingFlush);
    m.exit_current(1, 1);
    let code = m.exit_code_reported();
    assert_eq!(m.reap(), Some((1, 1, 2)));
    slots_freed += 2;
    assert_eq!((code, m.live_threads, m.stacks, m.sealed), (1, 0, [None; 7], true));
    races += 1;

    assert_eq!((double_decrement, restamped, stale_waitq_hits), (0, 0, 0));
    println!(
        "STAGEE4C2_RACES mt_races={races} double_decrement={double_decrement} restamped={restamped} stale_waitq_hits={stale_waitq_hits} slots_freed={slots_freed}"
    );
}
