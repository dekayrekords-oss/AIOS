//! Host checks for Stage E4c1: the multi-thread additions that nothing
//! calls yet. `proc::init_thread_slot_locked` (the thread half of the spawn
//! init, factored out of `spawn_profile`), `proc::exit_thread_current` (one
//! thread leaves; only the last live thread of a running process zombifies
//! it and seals its group), `waitq::wake_key` (a wake by physical key) and
//! the `live` group-table hooks `kill_process_locked`,
//! `finish_exited_member_locked` and `release_process_locked`. The six
//! teardown functions (`exit_current`, `terminate_checked`, `kill`,
//! `finish_thread`, `join`, `reap_checked`) were still the Stage E0 bytes in
//! Stage E4c1; Stage E4c2 rewrites them and test 4 pins the rewritten bytes.
//!
//! `proc.rs`, `waitq.rs` and `thread_kernel::live` cannot build on the host.
//! [GUARD] tests read their source (comment lines removed, except the
//! teardown hashes, which cover the raw bytes). The [MODEL -> GUARD] test
//! runs the steps `exit_thread_current` takes, over the real `thread_proc`
//! decisions; the guard pins the real function to the same steps.
use groups::thread_proc::{exit_thread_decision, finish_kill_decision, ProcUpdate, S_KILLED, S_RUNNING, S_ZOMBIE};

const PROC: &str = include_str!("../../kernel/src/proc.rs");
const GLUE: &str = include_str!("../../kernel/src/thread_kernel.rs");
const WAITQ: &str = include_str!("../../kernel/src/waitq.rs");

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

// ---- Tests ------------------------------------------------------------------

/// [GUARD] A-NEW-MUST-1. `exit_thread_current`, in one `sched.runq`
/// section: clears a deposited kill, marks the thread `Terminated`, gives back
/// its IPC references, and lets `rules::exit_thread_decision` update
/// `live_threads` once; only the `Last` arm stamps the process, and only then
/// is the group sealed through `live::kill_process_locked` with the process
/// generation. The waitq entry is removed after the lock, then the thread
/// returns to the scheduler. Nothing calls it yet. The three `live` hooks
/// forward to the adapter table under the caller's guard.
#[test]
fn test_e4c1_exit_thread_current_bound_to_decision_and_clears_kill_guard() {
    let code = code_only(PROC);
    let body = between(&code, "pub(crate) fn exit_thread_current(code: i64) -> ! {", "\n}\n");
    let steps = [
        "prepare_current_for_nonreturning_exit();",
        "if tid == IDLE_TID {",
        "let mut sg = lock_sched();",
        "t.kill_requested = false;",
        "t.state = ThreadState::Terminated;",
        "t.waitq_cleanup.take()",
        "crate::ipc::ipc_state().end_op(was_holding);",
        "crate::ipc::port_release_waiter(was_blocked_on);",
        "let generation = p.generation;",
        "match rules::exit_thread_decision(p.live_threads, p.state, code) {",
        "rules::ProcUpdate::Last { state, code } => {\n                p.live_threads = 0;\n                p.exit_code = code;\n                p.state = state;\n                (true, false)",
        "rules::ProcUpdate::Decrement { live_after } => {\n                p.live_threads = live_after;\n                (false, false)",
        "if seal {\n            crate::thread_kernel::live::kill_process_locked(&mut sg, pid, generation);\n        }",
        "(wq, invariant)\n    };",
        "crate::waitq::remove_entry(b, tid, g);",
        "return_to_scheduler();",
    ];
    in_order(body, &steps);
    // One scheduler section; the waitq entry is removed outside it.
    assert_eq!(body.matches("lock_sched()").count(), 1);
    let section = between(body, "let mut sg = lock_sched();", "(wq, invariant)\n    };");
    assert!(!section.contains("waitq::remove_entry"), "waitq cleanup outside sched.runq");
    assert!(!section.contains("return_to_scheduler"));
    // The process is stamped only from the decision: no direct S_ZOMBIE or
    // S_KILLED, and one seal site.
    for banned in ["S_ZOMBIE", "S_KILLED", "fs_base", "exit_current(", "ThreadState::Faulted"] {
        assert!(!body.contains(banned), "`{banned}` in exit_thread_current");
    }
    assert_eq!(body.matches("p.state = ").count(), 1);
    assert_eq!(body.matches("p.live_threads = ").count(), 2);
    let seal_sites = body.matches("kill_process_locked(").count();
    assert_eq!(seal_sites, 1);
    // Stage E4c2: exit_current, terminate_checked and finish_thread seal too (1 -> 4).
    assert_eq!(code.matches("kill_process_locked(").count(), 4, "proc.rs seal sites (Stage E4c2)");
    // Stage E5b: defined here, called once, from the glue's `leave_thread`.
    assert_eq!(code.matches("exit_thread_current(").count(), 1, "defined in proc.rs");
    once(&code, "\npub(crate) fn exit_thread_current(code: i64) -> ! {");
    assert!(!code.contains("#[allow(dead_code)]\npub(crate) fn exit_thread_current("));
    // The live hooks: exact bodies, each forwarding to the adapter table.
    let glue = code_only(GLUE);
    let callers = glue.matches("proc::exit_thread_current(code)").count();
    assert_eq!(callers, 1, "Live::leave_thread");
    let live = between(&glue, "#[cfg(target_os = \"uefi\")]\npub(crate) mod live {", "\n}\n");
    once(live, "    use crate::thread_group::{Id, Op, Start};\n");
    // Stage E5b: all three are called, so none carries `allow(dead_code)`.
    let hooks = [
        "    pub(crate) fn kill_process_locked(guard: &mut SchedGuard, pid: u16, generation: u32) -> bool {\n        Live::threads(guard).kill_process(pid, generation)\n    }",
        "    pub(crate) fn finish_exited_member_locked(guard: &mut SchedGuard, pid: u16, op: Option<Op>, id: Id) -> bool {\n        Live::threads(guard).finish_exited_member(pid, op, id)\n    }",
        "    pub(crate) fn release_process_locked(guard: &mut SchedGuard, pid: u16, generation: u32) -> bool {\n        Live::threads(guard).release(pid, generation)\n    }",
    ];
    for hook in hooks {
        once(live, hook);
    }
    for name in ["kill_process_locked(", "finish_exited_member_locked(", "release_process_locked("] {
        assert_eq!(glue.matches(name).count(), 1, "`{name}` is defined once and not called from the glue");
    }
    // The hooks come after the syscall root; the run sequence is untouched.
    assert!(once(live, "pub fn thread_syscall(frame: &SyscallFrame) -> u64 {") < once(live, "pub(crate) fn kill_process_locked("));
    println!(
        "STAGEE4C1_EXIT_GUARD steps={} sched_sections=1 waitq_outside=1 seal_sites={seal_sites} live_hooks={} callers={callers}",
        steps.len(),
        hooks.len()
    );
}

/// [GUARD] B-MUST-3. The thread half of the spawn init is one function,
/// `init_thread_slot_locked`, at normal indentation, holding the one
/// `t.fpu.init_clean();` + `t.fs_base = 0;` reset; `spawn_profile` calls it
/// under the same guard, before the process half. `.fs_base = ` stays 3.
#[test]
fn test_e4c1_spawn_profile_uses_factored_thread_init_guard() {
    let code = code_only(PROC);
    let slot = between(
        &code,
        "fn init_thread_slot_locked(t: &mut Thread, tid: u16, pid: u16, name: &str, cr3: u64, entry: u64) {\n",
        "\n}\n",
    );
    in_order(slot, &[
        "    t.present = true;\n    t.tid = tid;\n    t.pid = pid;\n",
        "    t.generation += 1;",
        "    t.state = ThreadState::Blocked;\n",
        "    t.fpu.init_clean();\n    t.fs_base = 0;\n",
        "    t.has_ctx = false;\n    t.cr3 = cr3;\n    t.entry = entry;\n",
        "    t.waitq_cleanup = None;\n",
        "    t.affinity = AFFINITY_ALL;\n",
        "    t.sched_class = sched_model::SchedClass::Normal;\n",
        "    t.kill_requested = false;\n    t.kill_code = 0;\n    t.exit_group_op = None;\n    t.exit_group_id = None;",
    ]);
    let resets = slot.lines().filter(|l| l.starts_with("    t.")).count();
    assert_eq!(resets, slot.lines().count() - 1, "every line after the signature resets one field");
    // Stage E5b: and the spawned thread's slot (2 -> 3).
    assert_eq!(code.matches("init_thread_slot_locked(").count(), 3, "the definition, spawn_profile, spawn_user_thread_locked");
    let spawn = between(&code, "fn spawn_profile(\n", "\n}\n");
    let call = once(
        spawn,
        "        let mut sg = lock_sched();\n        init_thread_slot_locked(&mut threads(&mut sg)[tid as usize], tid, pid, name, cr3, entry);\n        let procs = table(&mut sg);\n",
    );
    assert!(call < once(spawn, "        p.thread = tid;\n        p.live_threads = 1;\n"));
    assert!(once(spawn, "let entry = image.entry;") < call);
    for moved in ["t.fpu.init_clean();", "t.fs_base = 0;", "t.present = true;", "t.kill_code = 0;", "t.exit_group_op = None;"] {
        assert!(!spawn.contains(moved), "`{moved}` left in spawn_profile");
    }
    let old_sites = PROC.matches("            t.fpu.init_clean();\n            t.fs_base = 0;\n").count();
    assert_eq!(old_sites, 0);
    once(PROC, "    t.fpu.init_clean();\n    t.fs_base = 0;\n");
    let fs_base_writes = PROC.matches(".fs_base = ").count();
    assert_eq!(fs_base_writes, 4, "spawn reset, reap reset, set-TLS, spawned thread (Stage E5b)");
    println!("STAGEE4C1_INIT resets={resets} sites=1 spawn_calls=1 fs_base_writes={fs_base_writes} old_sites={old_sites}");
}

/// [GUARD] `waitq::wake_key`: the bucket lock (rank 1) is taken first,
/// `sched.runq` (rank 3) only inside it, per woken thread, through
/// `proc::resolve_waitq_wake`; the bucket lock is dropped before the
/// reschedule IPIs. No address is resolved (the caller has the physical key),
/// and nothing calls it yet. `wake_word` is unchanged.
#[test]
fn test_e4c1_waitq_wake_key_lock_order_guard() {
    let code = code_only(WAITQ);
    let body = between(&code, "pub(crate) fn wake_key(key: WaitKey, count: u64) -> u64 {", "\n}\n");
    let steps = [
        "if count == 0 {\n        return 0;\n    }",
        "let bucket_idx = waitq_model::bucket_index(key);",
        "let woken = {\n        let mut bucket = BUCKETS[bucket_idx].lock();",
        "bucket.pop_matching(key, count, |entry| {",
        "crate::proc::resolve_waitq_wake(entry.tid, entry.gen, WAIT_WOKEN)",
        "ipi_mask |= 1u64 << cpu;",
        "    };\n    if ipi_mask != 0 {\n        crate::proc::send_waitq_ipis(ipi_mask);\n    }\n    woken",
    ];
    in_order(body, &steps);
    let locks = body.matches(".lock()").count();
    assert_eq!(locks, 1);
    for banned in ["lock_sched", "resolve_key(", "vmm::walk(", "current_owns_range", "unsafe"] {
        assert!(!body.contains(banned), "`{banned}` in wake_key");
    }
    // Stage E5b: called once, from the glue's `wake_control_key`, with no
    // guard and no pin held.
    once(&code, "\npub(crate) fn wake_key(key: WaitKey, count: u64) -> u64 {");
    assert!(!code.contains("#[allow(dead_code)]\npub(crate) fn wake_key("));
    assert_eq!(code.matches("wake_key(").count(), 1, "defined in waitq.rs");
    let glue = code_only(GLUE);
    let callers = glue.matches("crate::waitq::wake_key(").count();
    assert_eq!(callers, 1, "Live::wake_control_key");
    // `sched.runq` is the inner lock: taken in resolve_waitq_wake, never in
    // the IPI sender.
    let proc_code = code_only(PROC);
    let resolve = between(&proc_code, "pub fn resolve_waitq_wake(tid: u16, gen: u64, reason: u64) -> Option<Option<usize>> {", "\n}\n");
    once(resolve, "let mut sg = lock_sched();");
    let ipis = between(&proc_code, "pub fn send_waitq_ipis(cpu_mask: u64) {", "\n}\n");
    assert!(!ipis.contains("lock_sched") && !ipis.contains(".lock()"));
    // wake_word keeps its own resolve and its own body.
    let word = between(&code, "pub fn wake_word(addr: u64, count: u64) -> u64 {", "\n}\n");
    once(word, "let Some((key, bucket_idx, _cr3)) = resolve_key(addr, true) else {");
    println!("STAGEE4C1_WAKE_KEY steps={} bucket_locks={locks} order=bucket_sched_ipi callers={callers}", steps.len());
}

/// [GUARD] The six teardown functions are byte-identical to their Stage
/// E4c2 rewrite (Stage E4c1 pinned the Stage E0 63a032a2 bytes here), with
/// `terminate_checked` and `reap_checked` re-pinned at Stage E5b: each
/// body, from its signature to the first closing brace in column 0, raw
/// (comments included), hashes to the value it has at Stage E5b.
#[test]
fn test_e4c1_existing_teardown_bodies_still_unchanged_guard() {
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
    println!("STAGEE4C1_TEARDOWN unchanged={unchanged} base=e5b");
}

// ---- Model of exit_thread_current (the steps test 1 pins) -------------------

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ModelProc {
    state: u8,
    exit_code: i64,
    live_threads: u16,
    seals: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ModelThread {
    dead: bool,
    kill_requested: bool,
    exit_code: i64,
}

const LIVE: ModelThread = ModelThread { dead: false, kill_requested: false, exit_code: 0 };

/// `exit_thread_current` under its one scheduler section: kill cleared,
/// thread dead, one decision, the `Last` arm stamps and seals.
fn model_exit_thread(p: &mut ModelProc, t: &mut ModelThread, code: i64) -> ProcUpdate {
    t.kill_requested = false;
    t.exit_code = code;
    t.dead = true;
    let decision = exit_thread_decision(p.live_threads, p.state, code);
    match decision {
        ProcUpdate::Last { state, code } => {
            p.live_threads = 0;
            p.exit_code = code;
            p.state = state;
            p.seals += 1;
        }
        ProcUpdate::Decrement { live_after } => p.live_threads = live_after,
        ProcUpdate::NoOp | ProcUpdate::Invariant => {}
    }
    decision
}

/// What `finish_thread` does with a deposited kill once the thread is off
/// its CPU (the Stage E4c2 rule): `was_alive` is read first, so a thread that
/// already exited is a no-op.
fn model_finish_kill(p: &ModelProc, t: &ModelThread) -> ProcUpdate {
    if !t.kill_requested {
        return ProcUpdate::NoOp;
    }
    finish_kill_decision(!t.dead, p.live_threads, p.state, -1)
}

/// [MODEL -> GUARD: test_e4c1_exit_thread_current_bound_to_decision_and_clears_kill_guard]
/// Eight cases over the real `exit_thread_decision` and
/// `finish_kill_decision`: the last thread zombifies and seals (with a kill
/// deposited before the exit, and after it), a sibling only decrements (also
/// with a kill deposited), two siblings in turn, a killed process is not
/// re-stamped, and a count of zero is reported and changes nothing.
#[test]
fn test_e4c1_model_exit_thread_current_and_kill_race() {
    let running = |live| ModelProc { state: S_RUNNING, exit_code: 0, live_threads: live, seals: 0 };
    let (mut last, mut decrements, mut invariant, mut kill_cleared, mut finish_noop) = (0, 0, 0, 0, 0);
    let (mut double_decrement, mut restamped, mut seals, mut cases) = (0, 0, 0, 0);
    let mut tally = |d: ProcUpdate, before: ModelProc, after: ModelProc| {
        match d {
            ProcUpdate::Last { .. } => last += 1,
            ProcUpdate::Decrement { .. } => decrements += 1,
            ProcUpdate::Invariant => invariant += 1,
            ProcUpdate::NoOp => {}
        }
        seals += after.seals - before.seals;
        if before.live_threads.saturating_sub(after.live_threads) > 1 {
            double_decrement += 1;
        }
        if before.state != S_RUNNING && (after.state != before.state || after.exit_code != before.exit_code) {
            restamped += 1;
        }
    };

    // 1. The only thread exits: the process zombifies with its code, sealed.
    let (mut p, mut t) = (running(1), LIVE);
    let before = p;
    let d = model_exit_thread(&mut p, &mut t, 0);
    assert_eq!(d, ProcUpdate::Last { state: S_ZOMBIE, code: 0 });
    assert_eq!((p.state, p.exit_code, p.live_threads, p.seals), (S_ZOMBIE, 0, 0, 1));
    tally(d, before, p);
    cases += 1;

    // 2. A kill deposited before the exit is cleared: exit wins, and the
    //    later finish applies nothing.
    let (mut p, mut t) = (running(1), ModelThread { kill_requested: true, ..LIVE });
    let before = p;
    let d = model_exit_thread(&mut p, &mut t, 7);
    assert!(!t.kill_requested);
    kill_cleared += 1;
    assert_eq!(model_finish_kill(&p, &t), ProcUpdate::NoOp);
    finish_noop += 1;
    assert_eq!((p.state, p.exit_code, p.live_threads, p.seals), (S_ZOMBIE, 7, 0, 1));
    tally(d, before, p);
    cases += 1;

    // 3. A kill deposited after the exit (the race): the thread was not
    //    alive, so finish is a no-op and the exit code stays.
    let (mut p, mut t) = (running(1), LIVE);
    let before = p;
    let d = model_exit_thread(&mut p, &mut t, 5);
    t.kill_requested = true;
    assert_eq!(model_finish_kill(&p, &t), ProcUpdate::NoOp);
    finish_noop += 1;
    assert_eq!((p.state, p.exit_code, p.live_threads, p.seals), (S_ZOMBIE, 5, 0, 1));
    tally(d, before, p);
    cases += 1;

    // 4. One of two live threads exits: one decrement, process untouched.
    let (mut p, mut t) = (running(2), LIVE);
    let before = p;
    let d = model_exit_thread(&mut p, &mut t, 3);
    assert_eq!(d, ProcUpdate::Decrement { live_after: 1 });
    assert_eq!((p.state, p.exit_code, p.live_threads, p.seals), (S_RUNNING, 0, 1, 0));
    assert_eq!(t.exit_code, 3);
    tally(d, before, p);
    cases += 1;

    // 5. A sibling with a kill deposited exits: kill cleared, one
    //    decrement, the finish is a no-op.
    let (mut p, mut t) = (running(3), ModelThread { kill_requested: true, ..LIVE });
    let before = p;
    let d = model_exit_thread(&mut p, &mut t, 4);
    assert!(!t.kill_requested);
    kill_cleared += 1;
    assert_eq!(model_finish_kill(&p, &t), ProcUpdate::NoOp);
    finish_noop += 1;
    assert_eq!((p.state, p.live_threads, p.seals), (S_RUNNING, 2, 0));
    tally(d, before, p);
    cases += 1;

    // 6. Two live threads leave in turn: the second is the last and its
    //    code is the process's.
    let (mut p, mut a, mut b) = (running(2), LIVE, LIVE);
    let before = p;
    let first = model_exit_thread(&mut p, &mut a, 3);
    assert_eq!(first, ProcUpdate::Decrement { live_after: 1 });
    tally(first, before, p);
    let middle = p;
    let second = model_exit_thread(&mut p, &mut b, 9);
    assert_eq!(second, ProcUpdate::Last { state: S_ZOMBIE, code: 9 });
    assert_eq!((p.state, p.exit_code, p.live_threads, p.seals), (S_ZOMBIE, 9, 0, 1));
    tally(second, middle, p);
    cases += 1;

    // 7. A killed process whose last counted thread exits is not
    //    re-stamped and not sealed again.
    let mut p = ModelProc { state: S_KILLED, exit_code: -1, live_threads: 1, seals: 0 };
    let mut t = LIVE;
    let before = p;
    let d = model_exit_thread(&mut p, &mut t, 6);
    assert_eq!(d, ProcUpdate::Decrement { live_after: 0 });
    assert_eq!((p.state, p.exit_code, p.live_threads, p.seals), (S_KILLED, -1, 0, 0));
    tally(d, before, p);
    cases += 1;

    // 8. No live thread counted: reported, nothing changes.
    let (mut p, mut t) = (running(0), LIVE);
    let before = p;
    let d = model_exit_thread(&mut p, &mut t, 1);
    assert_eq!(d, ProcUpdate::Invariant);
    assert_eq!(p, before);
    tally(d, before, p);
    cases += 1;

    assert_eq!((last, decrements, invariant, seals, double_decrement, restamped), (4, 4, 1, 4, 0, 0));
    println!(
        "STAGEE4C1_MODEL exit_thread_cases={cases} last={last} decrements={decrements} invariant={invariant} seals={seals} kill_cleared={kill_cleared} finish_noop={finish_noop} double_decrement={double_decrement} restamped={restamped}"
    );
}
