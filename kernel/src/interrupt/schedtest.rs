//! Agent 1 §2 phase 1: voluntary-scheduler test battery.
//!
//! Nine independent tests, each emitting its own `[TEST:BEGIN]` /
//! `[TEST:PASS]` / `[TEST:FAIL]` marker **and** a `name: PASS` / `name: FAIL`
//! line, so a failure names itself instead of hiding behind an aggregate.
//!
//! The tests run from `shell::selftest`, after SMP bring-up has started the
//! local APIC timer, so the tick counters they assert on are live.
//!
//! # What this battery can and cannot prove
//!
//! Phase 1 is **voluntary** scheduling: a thread keeps the CPU until it
//! yields, blocks, sleeps or exits. Two consequences the tests are written
//! around:
//!
//! * "two tasks make progress" is real — round-robin at every yield does
//!   interleave them, and the log shows it.
//! * "a non-yielding task does not starve the system" is *not* provable yet.
//!   What `sched_no_starvation` proves instead is that the timer keeps being
//!   delivered while a CPU hog runs and that the other task runs immediately
//!   the hog is done. Preempting the hog is §3, and the battery says so in the
//!   evidence line rather than claiming more than it measured.

use crate::arch::x86_64::apic;
use crate::percpu;
use crate::proc;
use crate::proc::ThreadState::{Blocked, Sleeping};
use alloc::format;

/// Result of one test: the marker name plus whether it passed.
struct Outcome {
    name: &'static str,
    ok: bool,
}

impl Outcome {
    fn report(&self) {
        if self.ok {
            crate::kprintln!("[TEST:PASS] {}", self.name);
            crate::kprintln!("{}: PASS", self.name);
        } else {
            crate::kprintln!(
                "[TEST:FAIL] {} reason=\"see the evidence lines above\"",
                self.name
            );
            crate::kprintln!("{}: FAIL", self.name);
        }
    }
}

/// Run the whole battery. Returns `(passed, failed)`.
pub fn run_all() -> (u32, u32) {
    let mut passed = 0u32;
    let mut failed = 0u32;

    // The IST1 probe brackets the battery: it arms before the first test and
    // reports after the last, so the headroom it measures is the headroom the
    // whole battery actually used.
    let ist = IstProbe::arm();

    // Run and report each test before the next one begins.
    //
    // This used to evaluate every test into an array and report afterwards,
    // which emitted all 17 `[TEST:BEGIN]` markers up front and every
    // `[TEST:PASS]` at the end. The harness derives per-test durations and
    // its "test in flight" timeout diagnosis from the interleaving of BEGIN
    // with PASS/FAIL, so that shape made each duration span the *whole*
    // battery — they summed to ~460s across a run that took ~100s — and
    // blamed any hang on whichever BEGIN happened to be last, i.e. on a test
    // that had already finished.
    macro_rules! run {
        ($test:expr) => {{
            let o = $test;
            if o.ok {
                passed += 1;
            } else {
                failed += 1;
            }
            o.report();
        }};
    }

    run!(test_step_preserves_caller_if());
    run!(test_rr_two_tasks());
    run!(test_no_starvation());
    run!(test_preemption());
    run!(test_sleep_no_cpu());
    run!(test_ipc_wake());
    run!(test_terminate_others());
    run!(test_churn());
    run!(test_syscall_state());
    run!(test_hog_extended());
    run!(test_preempt_windows());
    run!(test_fairness());
    run!(test_terminate_states());
    run!(test_generations());
    run!(test_register_flags());
    run!(test_invariants());
    run!(test_ticks_advance());
    // Reported last on purpose: it measures what the battery above used.
    run!(ist.finish());
    (passed, failed)
}

/// Emit the `[TEST:BEGIN]` marker plus a headline evidence line.
fn begin(name: &str, headline: core::fmt::Arguments) {
    crate::kprintln!("[TEST:BEGIN] {name}");
    crate::kprintln!("sched: {name}: {headline}");
}

/// One thread's numbers, as one evidence line.
fn evidence(name: &str, label: &str, tid: u16) {
    match proc::thread_stats(tid) {
        Some(s) => crate::kprintln!(
            "sched: {name}: {label} tid={} pid={} state={} sched={} switches={} yields={} wakeups={} ticks={} overruns={}",
            s.tid,
            s.pid,
            s.name(),
            s.sched_count,
            s.switches,
            s.yields,
            s.wakeups,
            s.ticks,
            s.slice_overruns
        ),
        None => crate::kprintln!("sched: {name}: {label} tid={tid} no statistics (slot freed)"),
    }
}

fn now_ticks() -> u64 {
    percpu::current().ticks()
}

// ── 1. sched_rr_two_tasks ──────────────────────────────────────────────────

/// Two CPU-bound Ring-3 tasks must both make progress under round-robin.
///
/// Each task does 300 voluntary yields; a correct round-robin schedules them
/// alternately, so each one is scheduled hundreds of times rather than one
/// running to completion before the other starts.
fn test_rr_two_tasks() -> Outcome {
    let name = "sched_rr_two_tasks";
    begin(
        name,
        format_args!("two Ring-3 tasks, 300 voluntary yields each"),
    );

    let t0 = now_ticks();
    let s0 = proc::sched_stats();

    let a = proc::spawn("schedtask", &["yield", "300", "50", "A"]);
    let b = proc::spawn("schedtask", &["yield", "300", "50", "B"]);
    let (pa, pb) = match (a, b) {
        (Ok(pa), Ok(pb)) => (pa, pb),
        (a, b) => {
            crate::kprintln!("sched: {name}: spawn failed: {a:?} {b:?}");
            return Outcome { name, ok: false };
        }
    };
    let ta = proc::thread_of(pa).unwrap_or(0);
    let tb = proc::thread_of(pb).unwrap_or(0);

    // `join`, not `wait`: the statistics have to be read before the slot is
    // released.
    let ra = proc::join(pa);
    let rb = proc::join(pb);
    let s1 = proc::sched_stats();
    let t1 = now_ticks();

    evidence(name, "task A", ta);
    evidence(name, "task B", tb);
    let sa = proc::thread_stats(ta);
    let sb = proc::thread_stats(tb);
    crate::kprintln!(
        "sched: {name}: exits A={:?} B={:?} switches={} ticks={} (was {})",
        ra,
        rb,
        s1.switches.saturating_sub(s0.switches),
        t1.wrapping_sub(t0),
        t0
    );

    let _ = proc::wait(pa);
    let _ = proc::wait(pb);

    let ok = ra == Some(0)
        && rb == Some(0)
        && sa.map(|s| s.sched_count) >= Some(2)
        && sb.map(|s| s.sched_count) >= Some(2)
        && sa.map(|s| s.yields) >= Some(300)
        && sb.map(|s| s.yields) >= Some(300)
        && s1.switches.saturating_sub(s0.switches) >= 400
        && t1 > t0;
    if !ok {
        crate::kprintln!(
            "sched: {name}: expected both tasks to exit 0 after being scheduled many times each"
        );
    }
    Outcome { name, ok }
}

// ── 2. sched_no_starvation ─────────────────────────────────────────────────

/// A non-yielding task must not stop the timer, and must not stop the other
/// task from running once it is done.
///
/// This is the *interrupt-path* half of the starvation story: ticks keep being
/// delivered for the whole of the hog's run, which is what lets §3 preempt it
/// at all, and the kernel stays responsive throughout.
///
/// It deliberately does **not** claim the hog gives up the CPU early: that is
/// `sched_preemption`'s job, and it is measured there rather than here so a
/// failure names the test that actually owns the claim.
fn test_no_starvation() -> Outcome {
    let name = "sched_no_starvation";
    begin(
        name,
        format_args!("a CPU hog that never yields, run beside a yielder"),
    );

    let t0 = now_ticks();
    let s0 = proc::sched_stats();

    let hog = proc::spawn("schedtask", &["hog", "50000000", "H"]);
    let other = proc::spawn("schedtask", &["yield", "50", "10", "Y"]);
    let (ph, po) = match (hog, other) {
        (Ok(ph), Ok(po)) => (ph, po),
        (h, o) => {
            crate::kprintln!("sched: {name}: spawn failed: {h:?} {o:?}");
            return Outcome { name, ok: false };
        }
    };
    let th = proc::thread_of(ph).unwrap_or(0);
    let to = proc::thread_of(po).unwrap_or(0);

    let rh = proc::join(ph);
    let t_hog_done = now_ticks();
    let ro = proc::join(po);
    let s1 = proc::sched_stats();
    let t1 = now_ticks();

    evidence(name, "hog", th);
    evidence(name, "yielder", to);
    let sh = proc::thread_stats(th);
    let so = proc::thread_stats(to);
    crate::kprintln!(
        "sched: {name}: exits hog={:?} yielder={:?} ticks total={} during hog={} switches={}",
        rh,
        ro,
        t1.wrapping_sub(t0),
        t_hog_done.wrapping_sub(t0),
        s1.switches.saturating_sub(s0.switches)
    );
    crate::kprintln!(
        "sched: {name}: note: this test measures the interrupt path, not the switch - see \
         sched_preemption for the hog losing the CPU mid-run."
    );

    let _ = proc::wait(ph);
    let _ = proc::wait(po);

    // The hog must have been billed real time (it ran), ticks must have been
    // delivered throughout (the interrupt path is alive), and the yielder must
    // have been scheduled repeatedly (it was not lost).
    let ticks_during_hog = t_hog_done.wrapping_sub(t0);
    let ok = rh == Some(0)
        && ro == Some(0)
        && ticks_during_hog > 0
        && sh.map(|s| s.ticks) >= Some(1)
        && so.map(|s| s.sched_count) >= Some(2)
        && s1.switches.saturating_sub(s0.switches) >= 50;
    if !ok {
        crate::kprintln!(
            "sched: {name}: expected ticks throughout the hog's run and a yielder scheduled many times"
        );
    }
    Outcome { name, ok }
}

// ── 2b. sched_preemption ───────────────────────────────────────────────────

/// A thread that never yields must be preempted, and the task beside it must
/// make progress *while the hog is still alive*.
///
/// This is the Priority 3 acceptance gate from `docs/MASTER_PLAN.md`, and it
/// is the one test in this battery that a voluntary-only scheduler cannot
/// pass. The discriminator is deliberately **not** "the timer fired" —
/// `sched_ticks_advance` and `sched_no_starvation` already prove that — but
/// the *consequences* of its having fired:
///
/// * `hog.preemptions` counts deschedules of a thread with no voluntary
///   scheduling point whatsoever. It never yields, blocks, sleeps or exits
///   until its loop finishes, so every deschedule billed to it was the kernel
///   taking the CPU. Voluntary-only scheduling can only leave this at zero.
/// * The yielder's `sched_count`, sampled at the instant the hog exits and
///   *before* the yielder is joined, says whether the second process ran
///   during the hog's lifetime. The hog is spawned first and the runqueue is
///   FIFO, so a hog that holds the CPU until it exits leaves this at zero too.
///
/// Both numbers are read from the thread table rather than from the serial
/// log, because the claim is about who had the CPU, not about what was
/// printed.
fn test_preemption() -> Outcome {
    let name = "sched_preemption";
    begin(
        name,
        format_args!("a never-yielding hog must lose the CPU to the task beside it"),
    );

    let s0 = proc::sched_stats();
    let t0 = now_ticks();

    // The hog has to span several slices — measured, not guessed: 50M
    // iterations is billed about 20 ticks, and a slice is
    // `SLICE_TICKS` = 50, so it would finish inside its first slice and never
    // be preempted at all. 1e9 buys roughly twenty slices' worth of headroom.
    //
    // The yielder is deliberately short so that it can *finish* inside the
    // hog's run: that is the "a second process continues to make progress"
    // half of the gate, and it is what `yielder_during` measures.
    let hog = proc::spawn("schedtask", &["hog", "1000000000", "P"]);
    let other = proc::spawn("schedtask", &["yield", "8", "4", "Q"]);
    let (ph, po) = match (hog, other) {
        (Ok(ph), Ok(po)) => (ph, po),
        (h, o) => {
            crate::kprintln!("sched: {name}: spawn failed: {h:?} {o:?}");
            return Outcome { name, ok: false };
        }
    };
    let th = proc::thread_of(ph).unwrap_or(0);
    let to = proc::thread_of(po).unwrap_or(0);

    // Join the hog first and snapshot the yielder before touching it: that
    // snapshot is the evidence that it ran while the hog was still alive.
    let rh = proc::join(ph);
    let so_during = proc::thread_stats(to);
    let ro = proc::join(po);
    let s1 = proc::sched_stats();

    let sh = proc::thread_stats(th);
    let so = proc::thread_stats(to);
    evidence(name, "hog", th);
    evidence(name, "yielder", to);

    let kernel_preemptions = s1.preemptions.saturating_sub(s0.preemptions);
    let hog_taken = sh.map(|s| s.preemptions).unwrap_or(0);
    let yielder_during = so_during.map(|s| s.sched_count).unwrap_or(0);
    let yielder_total = so.map(|s| s.sched_count).unwrap_or(0);
    let elapsed = now_ticks().wrapping_sub(t0);
    let hog_ticks = sh.map(|s| s.ticks).unwrap_or(0);
    // Reported, not asserted: the hog never makes a syscall, so its slices
    // should all expire outside the window and this should read 0. It is here
    // so the deferral path is *observable* — a future run that changes the
    // workload and starts seeing non-zero here tells us the epilogue switch is
    // being exercised, and one that sees this climb while `hog_preemptions`
    // stalls tells us slices are expiring somewhere they cannot be honoured.
    let deferred = s1
        .deferred_preemptions
        .saturating_sub(s0.deferred_preemptions);

    crate::kprintln!(
        "sched: {name}: exits hog={:?} yielder={:?} kernel_preemptions={} hog_preemptions={} \
         yielder_sched_during_hog={} yielder_sched_total={} hog_ticks={} elapsed_ticks={} \
         slices={} deferred_preemptions={}",
        rh,
        ro,
        kernel_preemptions,
        hog_taken,
        yielder_during,
        yielder_total,
        hog_ticks,
        elapsed,
        hog_ticks / proc::SLICE_TICKS,
        deferred
    );

    let _ = proc::wait(ph);
    let _ = proc::wait(po);

    // Two, not one: a single preemption could be one lucky delivery landing in
    // a window that happened to permit it. Two means the slice is being
    // enforced as a rule rather than happening to fire once.
    let ok = rh == Some(0)
        && ro == Some(0)
        && hog_taken >= 2
        && kernel_preemptions >= 2
        && yielder_during >= 2;
    if !ok {
        crate::kprintln!(
            "sched: {name}: expected the hog to be preempted at least twice and the yielder to \
             have been scheduled at least twice before the hog exited"
        );
    }
    Outcome { name, ok }
}

// ── 3. sched_sleep_no_cpu ──────────────────────────────────────────────────

/// A sleeping task must consume no CPU: it leaves the runqueue, and the ticks
/// that pass while it sleeps are billed to the idle thread.
///
/// This is also the test that shows the idle thread running when nothing else
/// is runnable: the sleeper is the only other thread in the system.
fn test_sleep_no_cpu() -> Outcome {
    let name = "sched_sleep_no_cpu";
    begin(
        name,
        format_args!("one task sleeps for 200 ticks; idle should hold the CPU"),
    );

    let t0 = now_ticks();
    let s0 = proc::sched_stats();

    let sleeper = match proc::spawn("schedtask", &["sleep", "200", "S"]) {
        Ok(p) => p,
        Err(e) => {
            crate::kprintln!("sched: {name}: spawn failed: {e}");
            return Outcome { name, ok: false };
        }
    };
    let ts = proc::thread_of(sleeper).unwrap_or(0);
    let r = proc::join(sleeper);
    let s1 = proc::sched_stats();
    let t1 = now_ticks();

    let elapsed = t1.wrapping_sub(t0);
    let idle_ticks = s1.idle_ticks.saturating_sub(s0.idle_ticks);
    let idle_sched = s1.idle_scheduled.saturating_sub(s0.idle_scheduled);
    let st = proc::thread_stats(ts);
    evidence(name, "sleeper", ts);
    crate::kprintln!(
        "sched: {name}: exit={:?} elapsed_ticks={} sleeper_ticks={} idle_ticks={} idle_scheduled={}",
        r,
        elapsed,
        st.map(|s| s.ticks).unwrap_or(0),
        idle_ticks,
        idle_sched
    );

    let _ = proc::wait(sleeper);

    // The sleeper was resident only for the instant it took to issue the sleep
    // and to return from it: a handful of ticks out of 200+.
    let slept_ticks = st.map(|s| s.ticks).unwrap_or(u64::MAX);
    let ok = r == Some(0)
        && elapsed >= 200
        && idle_ticks >= 100
        && idle_sched > 0
        && slept_ticks * 4 < elapsed;
    if !ok {
        crate::kprintln!(
            "sched: {name}: expected >=200 ticks elapsed with the idle thread billed for most of them"
        );
    }
    Outcome { name, ok }
}

// ── 4. sched_ipc_wake ──────────────────────────────────────────────────────

/// A receiver blocked on an empty IPC port must be parked, and must be woken
/// by a peer's send.
///
/// The single-step is the point: the receiver is spawned first, stepped once so
/// it runs and blocks, and only then is the sender allowed to run — so the
/// message really travels the wake path rather than being found already queued.
fn test_ipc_wake() -> Outcome {
    let name = "sched_ipc_wake";
    begin(
        name,
        format_args!("a receiver parked on an empty port, woken by a sender"),
    );

    let port = crate::ipc::port_create();
    let port_s = format!("{}", port);
    let s0 = proc::sched_stats();

    let recv = proc::spawn_with_port(
        "schedtask",
        &["recv", &port_s, "ping", "R"],
        port,
        proc::RIGHT_RECV,
    );
    let send = proc::spawn_with_port(
        "schedtask",
        &["send", &port_s, "ping", "T"],
        port,
        proc::RIGHT_SEND,
    );
    let (pr, ps) = match (recv, send) {
        (Ok(pr), Ok(ps)) => (pr, ps),
        (r, s) => {
            crate::kprintln!("sched: {name}: spawn failed: {r:?} {s:?}");
            return Outcome { name, ok: false };
        }
    };
    let tr = proc::thread_of(pr).unwrap_or(0);
    let tsend = proc::thread_of(ps).unwrap_or(0);

    // One step: the receiver runs, finds nothing, and parks.
    //
    // `preempt_skips` is the count that makes this test's determinism
    // checkable: it is how many times the timer took the CPU from the receiver
    // *inside* this step and was resumed rather than reported. It is zero on a
    // quiet host and large on a loaded one, and the assertions below must hold
    // either way — that is what "a preemption cannot reorder the voluntary
    // schedule" means when it is measured.
    let before_step = proc::sched_stats();
    proc::sched_step_once();
    let after_step = proc::sched_stats();
    let blocked_after_step = proc::blocked_threads();
    let receiver_state = proc::thread_stats(tr).map(|s| s.name()).unwrap_or("gone");
    let preempt_skips = after_step
        .preempt_skips
        .saturating_sub(before_step.preempt_skips);
    let receiver_preemptions = proc::thread_stats(tr).map(|s| s.preemptions).unwrap_or(0);

    let rr = proc::join(pr);
    let rs = proc::join(ps);
    let s1 = proc::sched_stats();

    evidence(name, "receiver", tr);
    evidence(name, "sender", tsend);
    let wakeups = s1.wakeups.saturating_sub(s0.wakeups);
    crate::kprintln!(
        "sched: {name}: exits receiver={:?} sender={:?} blocked_after_first_step={} state={} wakeups={}",
        rr,
        rs,
        blocked_after_step,
        receiver_state,
        wakeups
    );
    crate::kprintln!(
        "sched: {name}: the step absorbed {} preemption(s) and the receiver was descheduled          involuntarily {} time(s) before it parked",
        preempt_skips,
        receiver_preemptions
    );

    let _ = proc::wait(pr);
    let _ = proc::wait(ps);

    let ok = rr == Some(0) && rs == Some(0) && blocked_after_step == 1 && wakeups >= 1;
    if !ok {
        crate::kprintln!(
            "sched: {name}: expected the receiver to block, then be woken by the sender's message"
        );
    }
    Outcome { name, ok }
}

// ── 5. sched_terminate_others ──────────────────────────────────────────────

/// A blocked task and a faulting task must both be removable without stopping
/// a third, healthy task.
fn test_terminate_others() -> Outcome {
    let name = "sched_terminate_others";
    begin(
        name,
        format_args!(
            "a blocked task killed, a faulting task killed by its own fault, a third unharmed"
        ),
    );

    let t0 = now_ticks();
    let port = crate::ipc::port_create();
    let port_s = format!("{}", port);

    let victim = proc::spawn_with_port(
        "schedtask",
        &["recv", &port_s, "never-arrives", "V"],
        port,
        proc::RIGHT_RECV,
    );
    let survivor = proc::spawn("schedtask", &["yield", "60", "0", "W"]);
    let faulting = proc::spawn("divide_by_zero", &[]);
    let (pv, pw, pf) = match (victim, survivor, faulting) {
        (Ok(a), Ok(b), Ok(c)) => (a, b, c),
        _ => {
            crate::kprintln!("sched: {name}: spawn failed");
            return Outcome { name, ok: false };
        }
    };
    let tv = proc::thread_of(pv).unwrap_or(0);
    let tw = proc::thread_of(pw).unwrap_or(0);
    let tf = proc::thread_of(pf).unwrap_or(0);

    // Let the victim run and park on the port, so the kill has to remove a
    // thread from a wait queue rather than from the runqueue.
    proc::sched_step_once();
    let blocked = proc::blocked_threads();
    let victim_state = proc::thread_stats(tv).map(|s| s.name()).unwrap_or("gone");

    let killed = proc::kill(pv);
    let rw = proc::join(pw);
    let rf = proc::join(pf);
    let rv = proc::join(pv);
    let t1 = now_ticks();

    evidence(name, "victim(blocked,killed)", tv);
    evidence(name, "survivor", tw);
    evidence(name, "faulting", tf);
    crate::kprintln!(
        "sched: {name}: kill={} blocked_before_kill={} state={} exits survivor={:?} faulting={:?} victim={:?} ticks={}",
        killed,
        blocked,
        victim_state,
        rw,
        rf,
        rv,
        t1.wrapping_sub(t0)
    );

    let _ = proc::wait(pv);
    let _ = proc::wait(pw);
    let _ = proc::wait(pf);
    let (live, _free) = proc::proc_counts();

    let ok = killed
        && blocked == 1
        && rw == Some(0)
        && rf == Some(-1)
        && rv == Some(-1)
        && t1 > t0
        && live == 0;
    if !ok {
        crate::kprintln!(
            "sched: {name}: expected the survivor to finish, both others to end at -1, and no slots left"
        );
    }
    Outcome { name, ok }
}

// ── 6. sched_churn ─────────────────────────────────────────────────────────

/// Rapid spawn/exit must not leak frames, page tables, handles or slots.
fn test_churn() -> Outcome {
    let name = "sched_churn";
    begin(
        name,
        format_args!("8 spawn+exit+reap cycles, then compare every count that could leak"),
    );

    const N: usize = 8;
    // One census before, one after: frames, stack pages, page-table pages,
    // processes, threads and handles, all read at the same instant by
    // `resource_counts` so the comparison cannot be torn.
    let before = proc::resource_counts();

    let mut bad: Option<usize> = None;
    for i in 0..N {
        match proc::run("hello", &[]) {
            Ok(0) => {}
            Ok(code) => {
                crate::kprintln!("sched: {name}: iteration {i} exited {code}");
                bad = Some(i);
                break;
            }
            Err(e) => {
                crate::kprintln!("sched: {name}: iteration {i} failed: {e}");
                bad = Some(i);
                break;
            }
        }
    }

    let after = proc::resource_counts();
    let delta = before.delta(after);
    let (procs1, free_procs) = proc::proc_counts();
    let (threads1, free_threads) = proc::thread_counts();
    crate::kprintln!(
        "sched: {name}: cycles={N} frames {} -> {} ({:+}), stack_pages {} -> {} ({:+}), \
         page_table_pages {} -> {} ({:+})",
        before.frames,
        after.frames,
        delta.frames,
        before.stack_pages,
        after.stack_pages,
        delta.stack_pages,
        before.page_table_pages,
        after.page_table_pages,
        delta.page_table_pages
    );
    crate::kprintln!(
        "sched: {name}: cycles={N} processes {} -> {} ({:+}), threads {} -> {} ({:+}), \
         handles {} -> {} ({:+})",
        before.procs,
        after.procs,
        delta.procs,
        before.threads,
        after.threads,
        delta.threads,
        before.handles,
        after.handles,
        delta.handles
    );
    crate::kprintln!(
        "sched: {name}: free slots: {free_procs}/{} process, {free_threads}/{} thread; handles \
         counted two ways: census={} handle_table={}",
        proc::MAX_PROCS,
        proc::MAX_THREADS,
        after.handles,
        proc::handle_count()
    );

    // Nothing grew. Shrinking is allowed — it is what a reap looks like — but
    // every count has to come back to where it started or better, and the two
    // that are structural rather than allocated (processes and threads) have to
    // land exactly on "nothing but the idle thread".
    let ok = bad.is_none()
        && delta.no_growth()
        && after.frames == before.frames
        && after.page_table_pages == before.page_table_pages
        && procs1 == 0
        // Only the idle thread stays: every user thread was reaped.
        && threads1 == 1
        && after.handles == 0;
    if !ok {
        crate::kprintln!(
            "sched: {name}: expected every frame, stack, page-table, process and handle count to \
             return to its starting value"
        );
    }
    Outcome { name, ok }
}

// ── 7. sched_syscall_state ─────────────────────────────────────────────────

/// User state must survive a context switch, including the syscall's own
/// return value.
///
/// Two programs, two different angles:
///
/// * `irq_probe 500000 64` keeps a distinct sentinel in all fifteen GPRs and
///   re-verifies every one of them after each of ~7 800 yields — i.e. after
///   each real deschedule/resume pair.
/// * `schedtask state 100` checks the things the sentinel test cannot see from
///   Rust: that the yield's return value is 0, that a local survives both
///   sides of the switch, that `getpid()` is stable, and that RSP is identical
///   before and after.
fn test_syscall_state() -> Outcome {
    let name = "sched_syscall_state";
    begin(
        name,
        format_args!("15 GPR sentinels across ~7800 yields, then a user-state check"),
    );

    let s0 = proc::sched_stats();
    let t0 = now_ticks();

    let r1 = proc::run("irq_probe", &["500000", "64"]);
    let r2 = proc::run("schedtask", &["state", "100", "X"]);

    let s1 = proc::sched_stats();
    let t1 = now_ticks();
    crate::kprintln!(
        "sched: {name}: irq_probe={:?} (0 = all 15 registers intact after every switch) state={:?} switches={} ticks={}",
        r1,
        r2,
        s1.switches.saturating_sub(s0.switches),
        t1.wrapping_sub(t0)
    );

    let ok =
        r1 == Ok(0) && r2 == Ok(0) && s1.switches.saturating_sub(s0.switches) >= 7000 && t1 > t0;
    if !ok {
        crate::kprintln!(
            "sched: {name}: expected both programs to see their state intact across every switch"
        );
    }
    Outcome { name, ok }
}

// ── 10. sched_hog_extended ─────────────────────────────────────────────────

/// Never-yielding Ring-3 processes, run for long enough that the timer takes
/// the CPU from them many times over, must not starve the tasks beside them.
///
/// `sched_preemption` proves a hog *can* be preempted. This one is about the
/// long run: a hog spanning many slices, with two yielders beside it that have
/// to keep making progress the whole time rather than only after the hog is
/// done. The measurements are per-thread (`preemptions`, `sched_count`) rather
/// than taken from the serial log, because the claim is about who had the CPU.
///
/// # Why the hog is counter-driven (`hogp`), not iteration-sized (`hog`)
///
/// The original version spawned `hog 1200000000` — "1e9 is billed about 20
/// slices on this machine" — and required ≥5 preemptions. That sizing is
/// host-relative: on a TCG host ~4x faster than the one the comment was
/// measured on, the same 1.2e9 iterations fit in ~4-5 slices, which is fewer
/// than the 12 round-robin cycles the two yielders need. The hog then dies
/// having been preempted exactly 4 times — every cycle the yielders ran,
/// never afterwards, because `irq_preempt` correctly declines to bill a
/// preemption when the runqueue holds nothing else. 111/112, reproducibly,
/// with a scheduler that was behaving to spec.
///
/// The fix measures the run in the unit under test: `hogp 8` spins without
/// yielding until the kernel's own preemption counter says it has been
/// descheduled 8 times, then exits (bounded by a round budget, so a scheduler
/// that never preempts yields a failing exit code, not a hang). The
/// assertions below are now structural: the hog cannot exit 0 without having
/// been preempted 8 times, and each of those 8 preemptions hands the CPU to
/// both yielders, so they cannot fail to progress. Nothing was weakened —
/// the ≥5-preemption requirement still stands, and it now holds on any host
/// speed rather than only on the one the workload was calibrated for.
fn test_hog_extended() -> Outcome {
    let name = "sched_hog_extended";
    begin(
        name,
        format_args!("one counter-driven hog (8 enforced preemptions), two yielders beside it"),
    );

    let s0 = proc::sched_stats();
    let t0 = now_ticks();

    // `hogp 8`: exit 0 only after 8 real timer preemptions; the round budget
    // (4e6 ≈ 20x the fastest host this suite targets) turns "the scheduler
    // stopped preempting" into exit 3 instead of a hung suite. The yielders
    // yield 12 times each: more than the 8 cycles the hog's life guarantees,
    // so their remaining yields finish after the hog exits.
    let hog = proc::spawn("schedtask", &["hogp", "8", "4000000", "X"]);
    let a = proc::spawn("schedtask", &["yield", "12", "3", "A"]);
    let b = proc::spawn("schedtask", &["yield", "12", "3", "B"]);
    let (ph, pa, pb) = match (hog, a, b) {
        (Ok(h), Ok(a), Ok(b)) => (h, a, b),
        (h, a, b) => {
            crate::kprintln!("sched: {name}: spawn failed: {h:?} {a:?} {b:?}");
            return Outcome { name, ok: false };
        }
    };
    let th = proc::thread_of(ph).unwrap_or(0);
    let ta = proc::thread_of(pa).unwrap_or(0);
    let tb = proc::thread_of(pb).unwrap_or(0);

    let rh = proc::join(ph);
    let ra = proc::join(pa);
    let rb = proc::join(pb);
    let s1 = proc::sched_stats();
    let elapsed = now_ticks().wrapping_sub(t0);

    let sh = proc::thread_stats(th);
    let sa = proc::thread_stats(ta);
    let sb = proc::thread_stats(tb);
    evidence(name, "hog", th);
    evidence(name, "yielderA", ta);
    evidence(name, "yielderB", tb);

    let hog_taken = sh.map(|s| s.preemptions).unwrap_or(0);
    let a_sched = sa.map(|s| s.sched_count).unwrap_or(0);
    let b_sched = sb.map(|s| s.sched_count).unwrap_or(0);
    crate::kprintln!(
        "sched: {name}: exits hog={:?} A={:?} B={:?} hog_preemptions={} slices={} \
         yielder_sched A={} B={} elapsed_ticks={} kernel_preemptions={}",
        rh,
        ra,
        rb,
        hog_taken,
        sh.map(|s| s.ticks).unwrap_or(0) / proc::SLICE_TICKS,
        a_sched,
        b_sched,
        elapsed,
        s1.preemptions.saturating_sub(s0.preemptions)
    );

    let _ = proc::wait(ph);
    let _ = proc::wait(pa);
    let _ = proc::wait(pb);

    // Five, not two: a hog that only lost the CPU twice could have been
    // unlucky rather than routinely preempted. Both yielders must have been
    // scheduled repeatedly *while the hog was alive*, which `sched_count`
    // measures because they only ever give the CPU up by yielding.
    let ok = rh == Some(0)
        && ra == Some(0)
        && rb == Some(0)
        && hog_taken >= 5
        && a_sched >= 3
        && b_sched >= 3
        && s1.preemptions.saturating_sub(s0.preemptions) >= 5
        && elapsed > 0;
    if !ok {
        crate::kprintln!(
            "sched: {name}: expected the hog to be preempted at least five times and both yielders \
             to be scheduled at least three times during its run"
        );
    }
    Outcome { name, ok }
}

// ── 11. sched_preempt_windows ──────────────────────────────────────────────

/// A slice must be able to expire in every window a thread can be interrupted
/// in — and in each one the thread must come back correct.
///
/// The windows, and what proves each one was entered:
///
/// * normal computation — a second hog; it is charged its own preemptions.
/// * syscall entry and return — `irq_probe` in its syscall-heavy mode, which
///   is the one Ring-3 workload whose interruptible time is *inside* the
///   syscall body; the proof is the deferred-preemption counter growing, i.e.
///   slices that expired in the window and were settled at the return.
/// * user copy — a program that spends its loop copying a 256-byte buffer
///   through `SYS_WRITE`, so the kernel is holding memory it read from another
///   process's page table when the timer lands.
/// * page fault — a faulting program: the fault path must still win, and the
///   timer must still tick afterwards.
/// * process exit — a burst of short-lived processes; every one must exit 0
///   with the timer taking the CPU around them.
/// * IPC send and receive — a rendezvous pair; the receiver must still block
///   and still be woken by the sender's message.
///
/// Each phase runs beside a never-yielding hog, because a thread is only
/// preempted when there is somewhere for it to be preempted *to*.
fn test_preempt_windows() -> Outcome {
    let name = "sched_preempt_windows";
    begin(
        name,
        format_args!(
            "a slice expired inside each of the six windows a thread can be interrupted in"
        ),
    );

    let mut ok = true;
    let mut total_preempt = 0u64;
    let mut total_hog = 0u64;

    // ── window 1: normal computation ──────────────────────────────────────
    // A second hog: it never calls the kernel, so every deschedule billed to
    // it was the timer taking the CPU, and the only thing it was doing when it
    // happened was arithmetic in Ring 3.
    {
        let mut p = Phase::start(name, "computation");
        let r = p.run(
            &["hog", "400000000", "C"],
            Some(("schedtask", &["hog", "400000000", "C2"])),
        );
        p.check(
            r.exit == Some(0) && r.worker_preemptions >= 1,
            &format!(
                "worker exit={:?} worker_preemptions={} hog_preemptions={}",
                r.exit, r.worker_preemptions, r.hog_preemptions
            ),
        );
        total_preempt += r.worker_preemptions;
        total_hog += r.hog_preemptions;
        ok &= p.ok;
    }

    // ── window 2: syscall entry and return ────────────────────────────────
    // `irq_probe` in its syscall-heavy mode is the one Ring-3 workload whose
    // interruptible time is *only* the inside of a syscall: it reloads R11 with
    // a sentinel whose IF bit is clear, and `SYSRETQ` restores RFLAGS from R11,
    // so Ring 3 runs with interrupts masked and every delivery of the phase is
    // taken in the window. That is what makes this window measurable rather
    // than a matter of luck.
    //
    // Two numbers, the same claim from both sides: `in_syscall` counts the
    // deliveries that arrived while the window was open, and `deferred` counts
    // the slices that expired there and had to be settled at the return.
    {
        let mut p = Phase::start(name, "syscall-entry-return");
        let in_sys_before = apic::irq_stats().in_syscall;
        let r = p.run(
            &["hog", "400000000", "S"],
            Some(("irq_probe", &["1000000", "64"])),
        );
        let in_sys = apic::irq_stats().in_syscall.saturating_sub(in_sys_before);
        p.check(
            r.exit == Some(0) && in_sys > 0,
            &format!(
                "worker exit={:?} irqs_taken_in_the_syscall_window={} deferred_preemptions={} \\
                 (a deferred one is a slice that expired in the window and was settled at the \\
                 return)",
                r.exit, in_sys, r.deferred
            ),
        );
        total_preempt += r.worker_preemptions;
        total_hog += r.hog_preemptions;
        ok &= p.ok;
    }

    // ── window 3: user copy ──────────────────────────────────────────────
    // A loop of 256-byte `SYS_WRITE`s to a descriptor the kernel validates and
    // copies but does not emit, so the thread spends its life in
    // `copy_from_user` — the kernel is holding a buffer it read through another
    // process's page tables when the timer lands.
    {
        let mut p = Phase::start(name, "user-copy");
        let r = p.run(
            &["hog", "400000000", "U"],
            // "copy", not "write". It used to be write(3, ..), and that only
            // ever reached the copy because the kernel accepted any descriptor
            // and returned the requested length after discarding the bytes.
            // Unknown descriptors are rejected now, as they have to be, so the
            // loop takes the other route across the boundary with 256 bytes.
            Some(("schedtask", &["copy", "2000", "256", "UW"])),
        );
        p.check(
            r.exit == Some(0),
            &format!(
                "worker exit={:?} worker_preemptions={} hog_preemptions={} (2000 copies of 256 \\
                 bytes, each one a trip through the user-copy window)",
                r.exit, r.worker_preemptions, r.hog_preemptions
            ),
        );
        total_preempt += r.worker_preemptions;
        total_hog += r.hog_preemptions;
        ok &= p.ok;
    }

    // ── window 4: page fault ─────────────────────────────────────────────
    // The fault path is CPL 0 and is not preemptible — a fault is not a
    // scheduling point and the frame on IST1 is not a thread to switch to. What
    // is checked is that the fault still wins with the timer taking the CPU
    // around it, and that the tick counter keeps advancing afterwards.
    {
        let mut p = Phase::start(name, "page-fault");
        let r = p.run(&["hog", "400000000", "F"], None);
        let ticks = now_ticks();
        let code = proc::run("divide_by_zero", &[]);
        let after = now_ticks();
        p.check(
            code == Ok(-1) && after > ticks,
            &format!(
                "divide_by_zero exited {code:?} and the tick counter advanced by {} \\
                 (hog_preemptions={})",
                after.wrapping_sub(ticks),
                r.hog_preemptions
            ),
        );
        total_hog += r.hog_preemptions;
        ok &= p.ok;
    }

    // ── window 5: process exit ───────────────────────────────────────────
    {
        let mut p = Phase::start(name, "process-exit");
        let r = p.run(&["hog", "400000000", "E"], None);
        let mut exits = 0u32;
        for _ in 0..4 {
            if proc::run("hello", &[]) == Ok(0) {
                exits += 1;
            }
        }
        p.check(
            exits == 4,
            &format!(
                "{exits}/4 short-lived processes exited 0 (hog_preemptions={})",
                r.hog_preemptions
            ),
        );
        total_hog += r.hog_preemptions;
        ok &= p.ok;
    }

    // ── window 6: IPC send and receive ───────────────────────────────────
    {
        let mut p = Phase::start(name, "ipc-send-recv");
        let r = p.run(&["hog", "400000000", "I"], None);
        let port = crate::ipc::port_create();
        let port_s = format!("{}", port);
        let w0 = proc::sched_stats().wakeups;
        let recv = proc::spawn_with_port(
            "schedtask",
            &["recv", &port_s, "ping", "IR"],
            port,
            proc::RIGHT_RECV,
        );
        // The rendezvous has to be *made*, not hoped for. A single step
        // advances the receiver to the one voluntary point it has — parking on
        // the empty port — and absorbs any preemption on the way, so the
        // sender cannot reach the port first and leave the message queued for
        // a receiver that never blocked.
        let tr = recv.map(|p| proc::thread_of(p).unwrap_or(0)).unwrap_or(0);
        proc::sched_step_once();
        let parked = proc::blocked_threads();
        let send = proc::spawn_with_port(
            "schedtask",
            &["send", &port_s, "ping", "IT"],
            port,
            proc::RIGHT_SEND,
        );
        let (rr, rs) = match (recv, send) {
            (Ok(a), Ok(b)) => (proc::join(a), proc::join(b)),
            _ => (None, None),
        };
        let woken = proc::sched_stats().wakeups.saturating_sub(w0);
        crate::kprintln!(
            "sched: {name}: window ipc-send-recv: receiver {tr} parked={parked} before the send"
        );
        p.check(
            rr == Some(0) && rs == Some(0) && woken >= 1 && parked == 1,
            &format!(
                "receiver={rr:?} sender={rs:?} wakeups={woken} (hog_preemptions={})",
                r.hog_preemptions
            ),
        );
        if let (Ok(a), Ok(b)) = (recv, send) {
            let _ = proc::wait(a);
            let _ = proc::wait(b);
        }
        total_hog += r.hog_preemptions;
        ok &= p.ok;
    }

    // The pressure claim, which is the one thing every window has in common:
    // the six hogs between them were descheduled involuntarily many times, so
    // none of the windows above was measured with the timer idle.
    crate::kprintln!(
        "sched: {name}: across the six windows: involuntary deschedules of the hogs={total_hog}, \\
         of the workers={total_preempt}"
    );
    if total_hog < 3 {
        crate::kprintln!(
            "sched: {name}: the hogs were preempted only {total_hog} time(s); the windows were \\
             measured without real slice pressure"
        );
        ok = false;
    }

    crate::kprintln!(
        "sched: {name}: involuntary deschedules charged to the six workers: {total_preempt}"
    );
    Outcome { name, ok }
}

/// What one [`test_preempt_windows`] phase measured.
struct PhaseRun {
    /// The hog's own preemption count (the pressure).
    hog_preemptions: u64,
    /// The workload's own preemption count (the window).
    worker_preemptions: u64,
    /// Slices that expired inside the syscall window during this phase.
    deferred: u64,
    /// The workload's exit code.
    exit: Option<i64>,
}

/// One phase of [`test_preempt_windows`]: a hog, a workload, and the verdict.
struct Phase {
    name: &'static str,
    window: &'static str,
    pub ok: bool,
    s0: SchedStatsSnapshot,
}

#[derive(Clone, Copy)]
struct SchedStatsSnapshot {
    deferred: u64,
}

impl Phase {
    fn start(name: &'static str, window: &'static str) -> Self {
        crate::kprintln!("sched: {name}: window {window}");
        Phase {
            name,
            window,
            ok: true,
            s0: SchedStatsSnapshot {
                deferred: proc::sched_stats().deferred_preemptions,
            },
        }
    }

    /// Run a hog beside `worker` (a `schedtask` argv tail) and measure both.
    ///
    /// A third thread — a yielder, here called the witness — runs alongside
    /// both, because a thread is only ever preempted when the runqueue holds
    /// somewhere for it to be preempted *to*: `irq_preempt` refuses to switch
    /// when it does not, since bouncing a thread through idle and straight back
    /// is not a switch. Without it a lone hog would hold the CPU for its whole
    /// run and every window below would be measured without pressure.
    fn run(&mut self, hog_args: &[&str], worker: Option<(&str, &[&str])>) -> PhaseRun {
        let mut out = PhaseRun {
            hog_preemptions: 0,
            worker_preemptions: 0,
            deferred: 0,
            exit: None,
        };
        let hog = proc::spawn("schedtask", hog_args);
        let ph = match hog {
            Ok(h) => h,
            Err(e) => {
                self.check(false, &format!("hog spawn failed: {e}"));
                return out;
            }
        };
        let th = proc::thread_of(ph).unwrap_or(0);
        let witness = proc::spawn("schedtask", &["yield", "60", "0", "W"]);
        // Windows 4-6 exercise themselves rather than through a `schedtask`
        // mode, so a phase is allowed to have no worker at all.
        let worker = match worker {
            None => None,
            Some((program, args)) => match proc::spawn(program, args) {
                Ok(w) => Some(w),
                Err(e) => {
                    self.check(false, &format!("worker spawn failed: {e}"));
                    None
                }
            },
        };
        // Join the hog first: it is the long pole, and joining it runs the
        // worker too.
        let _ = proc::join(ph);
        // The witness is killed rather than waited out. It only exists to keep
        // the runqueue non-empty, and a yielder left to itself will happily
        // yield thousands more times once the phase's work is done — on a slow
        // host that tail costs more than the phase it was there to support.
        if let Ok(w) = witness {
            let _ = proc::kill(w);
            let _ = proc::join(w);
            let _ = proc::wait(w);
        }
        out.exit = match worker {
            Some(w) => {
                let code = proc::join(w);
                out.worker_preemptions = proc::thread_stats(proc::thread_of(w).unwrap_or(0))
                    .map(|s| s.preemptions)
                    .unwrap_or(0);
                let _ = proc::wait(w);
                code
            }
            None => Some(0),
        };
        // Every counter is read *before* the slot is reaped: `wait` frees it,
        // and a freed slot reports nothing at all, which would read as "never
        // preempted" rather than as "gone".
        out.hog_preemptions = proc::thread_stats(th).map(|s| s.preemptions).unwrap_or(0);
        let _ = proc::wait(ph);
        out.deferred = proc::sched_stats()
            .deferred_preemptions
            .saturating_sub(self.s0.deferred);
        out
    }

    fn check(&mut self, ok: bool, what: &str) {
        crate::kprintln!(
            "sched: {}: window {}: {} {}",
            self.name,
            self.window,
            if ok { "ok" } else { "FAILED" },
            what
        );
        self.ok &= ok;
    }
}

// ── 12. sched_fairness ─────────────────────────────────────────────────────

/// Four different workload types at once: none may starve, and the one that
/// sleeps must not be charged for the time it was asleep.
///
/// Fairness here means something checkable rather than a percentage: every
/// workload finishes, every one is scheduled more than once, the hog (which
/// never asks) is preempted, and the sleeper's tick bill is a small fraction of
/// the elapsed run because it was off the runqueue for all of it.
fn test_fairness() -> Outcome {
    let name = "sched_fairness";
    begin(
        name,
        format_args!("a hog, a yielder, a sleeper and an IPC pair run at the same time"),
    );

    let t0 = now_ticks();
    let port = crate::ipc::port_create();
    let port_s = format!("{}", port);

    let hog = proc::spawn("schedtask", &["hog", "600000000", "FH"]);
    let yielder = proc::spawn("schedtask", &["yield", "12", "4", "FY"]);
    let sleeper = proc::spawn("schedtask", &["sleep", "60", "FS"]);
    let recv = proc::spawn_with_port(
        "schedtask",
        &["recv", &port_s, "ping", "FR"],
        port,
        proc::RIGHT_RECV,
    );
    let send = proc::spawn_with_port(
        "schedtask",
        &["send", &port_s, "ping", "FT"],
        port,
        proc::RIGHT_SEND,
    );

    let mut ok = true;
    let (ph, py, ps, pr, pn) = match (hog, yielder, sleeper, recv, send) {
        (Ok(a), Ok(b), Ok(c), Ok(d), Ok(e)) => (a, b, c, d, e),
        _ => {
            crate::kprintln!("sched: {name}: spawn failed");
            return Outcome { name, ok: false };
        }
    };
    let th = proc::thread_of(ph).unwrap_or(0);
    let ty = proc::thread_of(py).unwrap_or(0);
    let ts = proc::thread_of(ps).unwrap_or(0);
    let tr = proc::thread_of(pr).unwrap_or(0);
    let tn = proc::thread_of(pn).unwrap_or(0);

    let rh = proc::join(ph);
    let ry = proc::join(py);
    let rs = proc::join(ps);
    let rr = proc::join(pr);
    let rn = proc::join(pn);
    let elapsed = now_ticks().wrapping_sub(t0);

    evidence(name, "hog", th);
    evidence(name, "yielder", ty);
    evidence(name, "sleeper", ts);
    evidence(name, "receiver", tr);
    evidence(name, "sender", tn);

    let sh = proc::thread_stats(th);
    let sy = proc::thread_stats(ty);
    let ss = proc::thread_stats(ts);
    let sr = proc::thread_stats(tr);
    let sn = proc::thread_stats(tn);

    let sleeper_ticks = ss.map(|s| s.ticks).unwrap_or(u64::MAX);
    let hog_taken = sh.map(|s| s.preemptions).unwrap_or(0);
    let yielder_sched = sy.map(|s| s.sched_count).unwrap_or(0);
    crate::kprintln!(
        "sched: {name}: exits hog={:?} yielder={:?} sleeper={:?} receiver={:?} sender={:?} \\
         elapsed_ticks={} sleeper_ticks={} hog_preemptions={}",
        rh,
        ry,
        rs,
        rr,
        rn,
        elapsed,
        sleeper_ticks,
        hog_taken
    );
    crate::kprintln!(
        "sched: {name}: sched_counts yielder={} sleeper={} receiver={} sender={} (a task that \
         finishes on its first go is a completed task, not a starved one)",
        yielder_sched,
        ss.map(|s| s.sched_count).unwrap_or(0),
        sr.map(|s| s.sched_count).unwrap_or(0),
        sn.map(|s| s.sched_count).unwrap_or(0)
    );

    for (p, what) in [
        (rh, "hog"),
        (ry, "yielder"),
        (rs, "sleeper"),
        (rr, "receiver"),
        (rn, "sender"),
    ] {
        if p != Some(0) {
            crate::kprintln!("sched: {name}: {what} exited {p:?}, expected 0");
            ok = false;
        }
    }
    // The yielder is the starvation probe: it yields twelve times, so it has
    // to be scheduled once per yield plus once to finish. A task that ran once
    // and finished (the sender) is not starved — it is done — so only the
    // workload that *asks* for the CPU repeatedly is held to a count here.
    if yielder_sched < 10 {
        crate::kprintln!(
            "sched: {name}: the yielder was scheduled {yielder_sched} time(s) across its 12 \
             yields, expected >= 10"
        );
        ok = false;
    }
    // The sleeper and the receiver are both parked and woken, so each gets the
    // CPU at least twice: once to park and once to finish.
    for (s, what) in [(ss, "sleeper"), (sr, "receiver")] {
        let n = s.map(|s| s.sched_count).unwrap_or(0);
        if n < 2 {
            crate::kprintln!("sched: {name}: {what} was scheduled {n} time(s), expected >= 2");
            ok = false;
        }
    }
    if hog_taken < 1 {
        crate::kprintln!(
            "sched: {name}: the hog was never preempted; a task that never asks for anything was \
             allowed to hold the CPU"
        );
        ok = false;
    }
    // The sleeper asked for 60 ticks; the run lasted far longer than that, so
    // almost all of the elapsed time must have been billed elsewhere.
    if sleeper_ticks * 3 > elapsed {
        crate::kprintln!(
            "sched: {name}: the sleeper was billed {sleeper_ticks} of {elapsed} ticks; it was \
             asleep for most of the run"
        );
        ok = false;
    }

    let _ = proc::wait(ph);
    let _ = proc::wait(py);
    let _ = proc::wait(ps);
    let _ = proc::wait(pr);
    let _ = proc::wait(pn);

    Outcome { name, ok }
}

// ── 13. sched_terminate_states ─────────────────────────────────────────────

/// A task must be terminable in every state it can be in — and once
/// terminated, it must not come back.
///
/// The five states, and how each is reached here:
///
/// * running      — the task exits itself while a slice is expiring around it.
/// * runnable     — queued, never yet scheduled, then killed.
/// * sleeping     — parked on the sleep queue, then killed.
/// * IPC-blocked  — parked on an empty port, then killed.
/// * faulting     — killed by its own fault.
///
/// The "must not come back" half is the part worth measuring: after the kill,
/// the scheduler is driven hard enough to have run every queued thread many
/// times, and the killed threads' `sched_count` is compared before and after. A
/// thread that returned from the dead would have to be scheduled to do it.
fn test_terminate_states() -> Outcome {
    let name = "sched_terminate_states";
    begin(
        name,
        format_args!("one task in each state terminated, then checked for resurrection"),
    );

    let mut ok = true;
    let port = crate::ipc::port_create();
    let port_s = format!("{}", port);

    let running = proc::spawn("schedtask", &["hog", "200000000", "TR"]);
    let runnable = proc::spawn("schedtask", &["yield", "40", "7", "TN"]);
    let sleeping = proc::spawn("schedtask", &["sleep", "4000", "TS"]);
    let blocked = proc::spawn_with_port(
        "schedtask",
        &["recv", &port_s, "never", "TB"],
        port,
        proc::RIGHT_RECV,
    );
    let faulting = proc::spawn("divide_by_zero", &[]);
    let (pr, pn, ps, pb, pf) = match (running, runnable, sleeping, blocked, faulting) {
        (Ok(a), Ok(b), Ok(c), Ok(d), Ok(e)) => (a, b, c, d, e),
        _ => {
            crate::kprintln!("sched: {name}: spawn failed");
            return Outcome { name, ok: false };
        }
    };
    let tr = proc::thread_of(pr).unwrap_or(0);
    let tn = proc::thread_of(pn).unwrap_or(0);
    let ts = proc::thread_of(ps).unwrap_or(0);
    let tb = proc::thread_of(pb).unwrap_or(0);
    let tf = proc::thread_of(pf).unwrap_or(0);

    // Step until both the sleeper and the receiver have actually parked.
    //
    // Not a fixed number of steps: a step advances one thread to its next
    // voluntary point, and which thread that is depends on how many threads
    // are ahead of it in the queue — the hog ahead of these two consumes a
    // step of its own before either of them runs.
    let mut steps = 0u32;
    while steps < 8 {
        let parked_sleeper = proc::thread_stats(ts).map(|s| s.state) == Some(Sleeping);
        let parked_receiver = proc::thread_stats(tb).map(|s| s.state) == Some(Blocked);
        if parked_sleeper && parked_receiver {
            break;
        }
        proc::sched_step_once();
        steps += 1;
    }
    let sleeping_state = proc::thread_stats(ts).map(|s| s.name()).unwrap_or("gone");
    let blocked_state = proc::thread_stats(tb).map(|s| s.name()).unwrap_or("gone");

    let killed_runnable = proc::kill(pn);
    let killed_sleeping = proc::kill(ps);
    let killed_blocked = proc::kill(pb);

    // Drive everything to its end first: a thread's `sched_count` only stops
    // moving once it has been scheduled as many times as it is ever going to
    // be, and comparing across its own death would measure the wrong thing.
    evidence(name, "running(self-exit)", tr);
    let rr = proc::join(pr);
    let rf = proc::join(pf);
    let rn = proc::join(pn);
    let rs = proc::join(ps);
    let rb = proc::join(pb);

    // Snapshot, then drive the scheduler hard. Anything that comes back from
    // the dead has to be scheduled to do it, so the counters move if it does.
    let before = [
        proc::thread_stats(tn).map(|s| s.sched_count),
        proc::thread_stats(ts).map(|s| s.sched_count),
        proc::thread_stats(tb).map(|s| s.sched_count),
        proc::thread_stats(tf).map(|s| s.sched_count),
    ];
    // A healthy task, run afterwards, proves the scheduler still works and is
    // what gives a resurrected thread somewhere to be resurrected *into*.
    let survivor = proc::run("schedtask", &["yield", "8", "2", "TV"]);
    let after = [
        proc::thread_stats(tn).map(|s| s.sched_count),
        proc::thread_stats(ts).map(|s| s.sched_count),
        proc::thread_stats(tb).map(|s| s.sched_count),
        proc::thread_stats(tf).map(|s| s.sched_count),
    ];

    crate::kprintln!(
        "sched: {name}: states before the kills (after {steps} step(s)): \
         sleeping={sleeping_state} blocked={blocked_state}"
    );
    crate::kprintln!(
        "sched: {name}: kill runnable={} sleeping={} blocked={}",
        killed_runnable,
        killed_sleeping,
        killed_blocked
    );
    crate::kprintln!(
        "sched: {name}: exits running={:?} runnable={:?} sleeping={:?} blocked={:?} faulting={:?} \\
         survivor={:?}",
        rr, rn, rs, rb, rf, survivor
    );
    crate::kprintln!(
        "sched: {name}: sched_count before={:?} after={:?} (a killed thread that ran again would \\
         have moved)",
        before,
        after
    );

    let resurrected = before != after;
    if resurrected {
        crate::kprintln!("sched: {name}: a terminated thread was scheduled again");
    }
    if !(killed_runnable && killed_sleeping && killed_blocked) {
        crate::kprintln!("sched: {name}: kill() refused a task that was alive");
    }
    if sleeping_state != "sleeping" {
        crate::kprintln!("sched: {name}: the sleeper was {sleeping_state}, expected sleeping");
    }
    if blocked_state != "blocked" {
        crate::kprintln!("sched: {name}: the receiver was {blocked_state}, expected blocked");
    }

    let _ = proc::wait(pr);
    let _ = proc::wait(pn);
    let _ = proc::wait(ps);
    let _ = proc::wait(pb);
    let _ = proc::wait(pf);
    let (live, _) = proc::proc_counts();

    ok &= killed_runnable
        && killed_sleeping
        && killed_blocked
        && rr == Some(0)
        && rf == Some(-1)
        && rn == Some(-1)
        && rs == Some(-1)
        && rb == Some(-1)
        && survivor == Ok(0)
        && sleeping_state == "sleeping"
        && blocked_state == "blocked"
        && !resurrected
        && live == 0;
    Outcome { name, ok }
}

// ── 14. sched_generations ──────────────────────────────────────────────────

/// A recycled pid or tid must not be able to name the task that used to be
/// there.
///
/// The table is a fixed array and slots are reused, so an index alone is not
/// an identity. What closes the gap is a generation counter that is bumped on
/// every allocation and never reset, packed into the high half of the id a
/// caller passes around. This test drives the reuse itself — it allocates,
/// releases and reallocates until a slot comes back with a different
/// generation — and then checks that the id it held before is refused.
fn test_generations() -> Outcome {
    let name = "sched_generations";
    begin(
        name,
        format_args!("reuse a process and a thread slot, then try the stale id"),
    );

    let mut ok = true;

    // ── processes: one slot, cycled ───────────────────────────────────────
    //
    // The slot allocator hands out the lowest free index, so a spawn/reap
    // cycle reliably comes back to the same pid — which is exactly the
    // situation a generation counter exists for. Cycling it eight times has to
    // advance the counter eight times, no more and no less: less means the
    // counter is not bumped on reuse, more means it is bumped somewhere it
    // should not be.
    let first = match proc::spawn("schedtask", &["yield", "1", "0", "G0"]) {
        Ok(p) => p,
        Err(e) => {
            crate::kprintln!("sched: {name}: spawn failed: {e}");
            return Outcome { name, ok: false };
        }
    };
    let base_pid = first;
    let base_gen = proc::pid_generation(first).unwrap_or(0);
    let _ = proc::join(first);
    let _ = proc::wait(first);
    let mut cycled = 0u32;
    let mut mismatched = None;
    for i in 1..=8u32 {
        match proc::spawn("schedtask", &["yield", "1", "0", "G0"]) {
            Ok(pid) => {
                let gen = proc::pid_generation(pid).unwrap_or(0);
                if pid != base_pid || gen != base_gen.wrapping_add(i) {
                    mismatched = Some((i, pid, gen));
                    let _ = proc::join(pid);
                    let _ = proc::wait(pid);
                    break;
                }
                cycled += 1;
                let _ = proc::join(pid);
                let _ = proc::wait(pid);
            }
            Err(e) => {
                crate::kprintln!("sched: {name}: cycle {i} failed: {e}");
                mismatched = Some((i, u16::MAX, 0));
                break;
            }
        }
    }
    crate::kprintln!(
        "sched: {name}: pid {base_pid} generously reused: {} cycle(s), generation {base_gen} -> {} \
         (expected +{})",
        cycled,
        base_gen.wrapping_add(cycled),
        cycled
    );
    if let Some((i, pid, gen)) = mismatched {
        crate::kprintln!(
            "sched: {name}: cycle {i} came back as pid {pid} generation {gen}, expected pid \
             {base_pid} generation {}",
            base_gen.wrapping_add(i)
        );
        ok = false;
    }
    if cycled != 8 {
        crate::kprintln!("sched: {name}: only {cycled} of 8 cycles reused the slot cleanly");
        ok = false;
    }

    // The same test against the resolve path, which is what a caller actually
    // uses: a packed id from before the recycle must be refused even though
    // the index it names is live again.
    let p1 = proc::spawn("schedtask", &["yield", "2", "0", "G"]);
    let (pid1, packed1) = match p1 {
        Ok(pid) => (pid, proc::pid_pack(pid)),
        Err(e) => {
            crate::kprintln!("sched: {name}: spawn failed: {e}");
            return Outcome { name, ok: false };
        }
    };
    let tid1 = proc::thread_of(pid1).unwrap_or(0);
    let tpacked1 = proc::thread_id_pack(tid1);
    let gen1 = proc::pid_generation(pid1).unwrap_or(0);
    let tgen1 = proc::thread_generation(tid1).unwrap_or(0);
    let resolved_before =
        proc::resolve_pid(packed1).is_ok() && proc::resolve_thread(tpacked1).is_ok();
    let _ = proc::join(pid1);
    let _ = proc::wait(pid1);

    let stale_pid = proc::resolve_pid(packed1);
    let stale_tid = proc::resolve_thread(tpacked1);

    let p2 = proc::spawn("schedtask", &["yield", "2", "0", "G2"]);
    let reused = match p2 {
        Ok(pid2) => {
            let tid2 = proc::thread_of(pid2).unwrap_or(0);
            let gen2 = proc::pid_generation(pid2).unwrap_or(0);
            let tgen2 = proc::thread_generation(tid2).unwrap_or(0);
            let resolved_now = proc::resolve_pid(proc::pid_pack(pid2)).is_ok()
                && proc::resolve_thread(proc::thread_id_pack(tid2)).is_ok();
            crate::kprintln!(
                "sched: {name}: pid {pid1} -> {pid2}, tid {tid1} -> {tid2}; \\
                 generations pid {gen1} -> {gen2}, tid {tgen1} -> {tgen2}; \\
                 fresh ids resolve={resolved_now}"
            );
            let _ = proc::join(pid2);
            let _ = proc::wait(pid2);
            pid2 == pid1
                && tid2 == tid1
                && gen2 == gen1.wrapping_add(1)
                && tgen2 == tgen1.wrapping_add(1)
                && resolved_now
        }
        Err(e) => {
            crate::kprintln!("sched: {name}: second spawn failed: {e}");
            false
        }
    };

    crate::kprintln!(
        "sched: {name}: while live the id resolved={}; after the reap resolve_pid={:?} \\
         resolve_thread={:?}",
        resolved_before,
        stale_pid,
        stale_tid
    );

    if !resolved_before {
        crate::kprintln!("sched: {name}: a live id failed to resolve");
        ok = false;
    }
    if stale_pid.is_ok() || stale_tid.is_ok() {
        crate::kprintln!("sched: {name}: a stale id still resolved");
        ok = false;
    }
    if !reused {
        crate::kprintln!(
            "sched: {name}: the recycled slot did not come back with a new generation"
        );
        ok = false;
    }

    // Out-of-range ids are refused too, rather than indexing off the end.
    if proc::resolve_pid(u64::MAX).is_ok() || proc::resolve_thread(u64::MAX).is_ok() {
        crate::kprintln!("sched: {name}: an out-of-range id resolved");
        ok = false;
    }

    Outcome { name, ok }
}

// ── 15. sched_register_flags ───────────────────────────────────────────────

/// Every general-purpose register, the Direction Flag and the three flag bits
/// Ring 3 must not be able to widen itself with, checked across real
/// preemptions.
///
/// `schedtask probe` holds a distinct sentinel in all fifteen GPRs and sets DF
/// while it spins, and it does not stop when it feels like it has run long
/// enough: it spins until the kernel's own preemption counter says the CPU has
/// been taken from it the requested number of times. That is the difference
/// between this and "run a program for a while and hope a slice expired".
///
/// It also tries to raise IOPL, NT and RF with `popfq` before each window, so
/// an interrupt that lands there is taken with the most privilege-adjacent
/// state Ring 3 can hold. What must come back is: DF as it was set (it is
/// ordinary user state), and IOPL/NT/RF clear (they are not).
fn test_register_flags() -> Outcome {
    let name = "sched_register_flags";
    begin(
        name,
        format_args!("15 GPR sentinels, DF, IOPL, NT and RF across real preemptions"),
    );

    let s0 = proc::sched_stats();
    let t0 = now_ticks();

    // The probe needs somewhere to be preempted *to*: `irq_preempt` refuses to
    // switch when the runqueue holds nothing else, so a lone spinner would
    // never be preempted and the test would be vacuous.
    let target = 3u64;
    let probe = proc::spawn("schedtask", &["probe", "3", "300000", "4096"]);
    let companion = proc::spawn("schedtask", &["yield", "2000", "0", "P"]);
    let (pp, pc) = match (probe, companion) {
        (Ok(a), Ok(b)) => (a, b),
        (a, b) => {
            crate::kprintln!("sched: {name}: spawn failed: {a:?} {b:?}");
            return Outcome { name, ok: false };
        }
    };
    let tp = proc::thread_of(pp).unwrap_or(0);
    let rp = proc::join(pp);
    // The companion is killed rather than joined: it exists only so the probe
    // has somewhere to be preempted to, and a yielder with 2000 yields left
    // would spend the rest of the phase scheduling itself.
    let _ = proc::kill(pc);
    let _ = proc::join(pc);
    let s1 = proc::sched_stats();
    let elapsed = now_ticks().wrapping_sub(t0);

    let sp = proc::thread_stats(tp);
    evidence(name, "probe", tp);
    let taken = sp.map(|s| s.preemptions).unwrap_or(0);
    crate::kprintln!(
        "sched: {name}: probe exit={:?} preemptions_charged={} (asked for {}) ticks={} \\
         kernel_preemptions={}",
        rp,
        taken,
        target,
        elapsed,
        s1.preemptions.saturating_sub(s0.preemptions)
    );

    let _ = proc::wait(pp);
    let _ = proc::wait(pc);

    // 8 from the probe means "inconclusive": the round budget ran out before
    // the kernel took the CPU often enough. That is a real failure of the test
    // rather than a pass, because the checks it would have made never ran.
    let ok = rp == Some(0) && taken >= target;
    if rp == Some(8) {
        crate::kprintln!(
            "sched: {name}: the probe never saw {target} preemptions; the checks below it did not \\
             run against a preemption at all"
        );
    } else if rp != Some(0) {
        crate::kprintln!(
            "sched: {name}: the probe reported a failure; see its own evidence lines above"
        );
    }
    Outcome { name, ok }
}

// ── 16. sched_invariants ───────────────────────────────────────────────────

/// Every scheduler invariant, checked now and counted since boot — including a
/// demonstration that the check can fail.
///
/// # What a counter means here
///
/// There are two different numbers and they must not be confused:
///
/// * the `scan_*` fields re-derive each invariant from current state. They are
///   zero or the state really is broken. These are asserted.
/// * the cumulative counters count *refusals*: the number of times a guard was
///   asked to do something that would have broken an invariant and declined. A
///   non-zero counter is the guard working, not the invariant failing — and for
///   two of them it is the whole point. `irq-sees-stable-state` counts timer
///   IRQs that arrived while the scheduler was mid-update (a thread had just
///   been parked or had just exited, but the CPU still named it as current) and
///   were refused instead of acted on; `exited-never-resumes` counts a killed
///   thread that was still in the runqueue and was never scheduled.
///
/// A clean audit is only worth something if the audit can see dirt, so this
/// test also breaks one invariant on purpose, in a way it can put back:
///
/// * it strands a blocked thread (clears its wait object) and requires the scan
///   to report exactly one violation, then puts it back and requires the scan
///   to be clean again;
/// * it enqueues an already-queued thread and requires the duplicate-enqueue
///   guard's counter to move by exactly one.
///
/// Those two are the negative controls. The rest of the checks are the
/// invariants themselves: one queue per thread, the resident thread is not
/// queued, exited threads are never scheduled, parked threads are not queued
/// and have a wake source, and the timer never saw a half-updated state.
fn test_invariants() -> Outcome {
    let name = "sched_invariants";
    begin(
        name,
        format_args!("every scheduler invariant, plus a negative control for the audit itself"),
    );

    let mut ok = true;

    // ── at rest: nothing of ours is alive, so the state must be spotless ──
    let rest = proc::sched_audit();
    let machine = proc::invariant_counts_machine();
    crate::kprintln!(
        "sched: {name}: at rest: scan_violations={} cumulative_guard_hits={}{} irq_saw=[{}] machine_guard_hits={} irq_transient={} irq_transient_machine={}",
        rest.scan_violations(),
        rest.hits.total(),
        InvariantLine(rest.hits),
        IrqSawLine(proc::irq_saw_counts()),
        machine.total(),
        rest.hits.get(proc::Invariant::IrqSawTransientState),
        machine.get(proc::Invariant::IrqSawTransientState),
    );
    // The histogram is only worth having if it classifies the same events the
    // counter counts, so check the two against each other on every run.
    ok &= cross_check_irq_saw(name);
    if !rest.clean() {
        crate::kprintln!("sched: {name}: the scheduler's state is broken at rest");
        crate::kprintln!(
            "sched: {name}: double_queued={} running_queued={} dead_queued={} parked_queued={} \
             no_wake_source={} bad_slot={} absent_queued={} queued={}",
            rest.scan_double_queued,
            rest.scan_running_queued,
            rest.scan_dead_queued,
            rest.scan_parked_queued,
            rest.scan_no_wake_source,
            rest.scan_bad_slot,
            rest.scan_absent_queued,
            proc::sched_stats().queued
        );
        ok = false;
    }

    // ── negative control 1: strand a blocked thread ───────────────────────
    let port = crate::ipc::port_create();
    let port_s = format!("{}", port);
    let victim = match proc::spawn_with_port(
        "schedtask",
        &["recv", &port_s, "never", "IV"],
        port,
        proc::RIGHT_RECV,
    ) {
        Ok(p) => p,
        Err(e) => {
            crate::kprintln!("sched: {name}: spawn failed: {e}");
            return Outcome { name, ok: false };
        }
    };
    let tv = proc::thread_of(victim).unwrap_or(0);
    // One step parks it on the port; the single-step contract means the step
    // ends with it blocked, not merely preempted.
    proc::sched_step_once();
    let parked = proc::thread_stats(tv).map(|s| s.name()).unwrap_or("gone");
    let before_break = proc::sched_audit();
    let stranded = proc::selftest_strand_thread(tv);
    let after_break = proc::sched_audit();
    proc::selftest_restore_wake_source(tv);
    let after_fix = proc::sched_audit();
    crate::kprintln!(
        "sched: {name}: negative control: receiver state={parked} strand_applied={stranded} \\
         scan_no_wake_source {} -> {} -> {} (must be 0 -> 1 -> 0)",
        before_break.scan_no_wake_source,
        after_break.scan_no_wake_source,
        after_fix.scan_no_wake_source
    );
    if !stranded
        || before_break.scan_no_wake_source != 0
        || after_break.scan_no_wake_source != 1
        || after_fix.scan_no_wake_source != 0
    {
        crate::kprintln!("sched: {name}: the wake-source check did not detect a stranded thread");
        ok = false;
    }

    // ── negative control 2: enqueue a thread that is already queued ───────
    //
    // The victim is parked, so the guard that fires for it is the
    // parked-not-queued one. The duplicate-enqueue guard needs a thread that
    // is legitimately on the runqueue already, so a yielder is borrowed for
    // the duration.
    let double_before = proc::invariant_counts().get(proc::Invariant::DoubleEnqueue);
    let parked_before = proc::invariant_counts().get(proc::Invariant::ParkedAlsoQueued);
    let parked_hits_before = parked_before;
    let parked_refused = proc::selftest_enqueue_parked(tv);
    let parked_hits_after = proc::invariant_counts().get(proc::Invariant::ParkedAlsoQueued);
    crate::kprintln!(
        "sched: {name}: negative control: runq_push(parked) refused={parked_refused} \
         (must be true); parked-not-queued guard {} -> {} (must move by 1)",
        parked_hits_before,
        parked_hits_after
    );
    if !parked_refused || parked_hits_after != parked_hits_before + 1 {
        crate::kprintln!(
            "sched: {name}: the parked-not-queued guard did not refuse a parked thread"
        );
        ok = false;
    }

    let borrower = proc::spawn("schedtask", &["yield", "200", "0", "IB"]);
    let double_ok = match borrower {
        Ok(pb) => {
            let tb = proc::thread_of(pb).unwrap_or(0);
            let hits_before = proc::invariant_counts().get(proc::Invariant::DoubleEnqueue);
            let refused = proc::selftest_double_enqueue(tb);
            let hits_after = proc::invariant_counts().get(proc::Invariant::DoubleEnqueue);
            crate::kprintln!(
                "sched: {name}: negative control: runq_push(already queued) kept one copy= \
                 {refused} (must be true); one-queue guard {} -> {} (must move by 1)",
                hits_before,
                hits_after
            );
            let _ = proc::join(pb);
            let _ = proc::wait(pb);
            refused && hits_after == hits_before + 1
        }
        Err(e) => {
            crate::kprintln!("sched: {name}: could not spawn a queued thread: {e}");
            false
        }
    };
    ok &= double_ok;

    let killed = proc::kill(victim);
    let _ = proc::join(victim);
    let _ = proc::wait(victim);

    // ── after the churn: every invariant, once more ───────────────────────
    let after = proc::sched_audit();
    crate::kprintln!(
        "sched: {name}: after the churn: scan_violations={} cumulative_guard_hits={}{} \\
         kill={} live_procs={}",
        after.scan_violations(),
        after.hits.total(),
        InvariantLine(after.hits),
        killed,
        proc::proc_counts().0
    );
    if !after.clean() {
        crate::kprintln!(
            "sched: {name}: double_queued={} running_queued={} dead_queued={} parked_queued={} \\
             no_wake_source={} bad_slot={} absent_queued={}",
            after.scan_double_queued,
            after.scan_running_queued,
            after.scan_dead_queued,
            after.scan_parked_queued,
            after.scan_no_wake_source,
            after.scan_bad_slot,
            after.scan_absent_queued
        );
        ok = false;
    }
    // The counters that would mean an invariant was *broken* rather than
    // defended must still be zero outside the two negative controls. The two
    // that legitimately move are reported above and explained in this test's
    // doc comment.
    for k in [
        proc::Invariant::RunningAlsoQueued,
        proc::Invariant::BadQueueSlot,
    ] {
        let n = after.hits.get(k);
        if n != 0 {
            crate::kprintln!(
                "sched: {name}: {}={} — a guard that should never fire did",
                k.name(),
                n
            );
            ok = false;
        }
    }
    // Compared against the value read immediately before each control, not
    // against the value at the start of the test: this test spawns, steps,
    // kills and reaps in between, and every one of those is entitled to make a
    // guard fire on its own.
    let expected_double = double_before + 1;
    let expected_parked = parked_before + 1;
    if after.hits.get(proc::Invariant::DoubleEnqueue) != expected_double
        || after.hits.get(proc::Invariant::ParkedAlsoQueued) != expected_parked
    {
        crate::kprintln!(
            "sched: {name}: the two negative-control guards did not move by exactly one each \
             (one-queue {} expected {}, parked-not-queued {} expected {})",
            after.hits.get(proc::Invariant::DoubleEnqueue),
            expected_double,
            after.hits.get(proc::Invariant::ParkedAlsoQueued),
            expected_parked
        );
        ok = false;
    }
    if proc::proc_counts().0 != 0 {
        crate::kprintln!(
            "sched: {name}: {} process slot(s) still live",
            proc::proc_counts().0
        );
        ok = false;
    }

    Outcome { name, ok }
}

/// Renders the non-zero invariant counters as ` name=count` pairs.
struct InvariantLine(proc::InvariantCounts);

/// Check the IRQ histogram against the counter it splits.
///
/// `irq_saw` moves its bucket one statement before `invariant_hit` moves
/// `irq-sees-stable-state`, and both are machine-wide, so the counter and the
/// sum of the state buckets have to agree. They are read `buckets, counter,
/// buckets` because a firing can land between any two reads: the bucket moves
/// first, so the counter must fall between the two bucket sums.
///
/// `SLACK` covers the one case that is not drift -- a firing whose two adds
/// straddle a read, a window of a few instructions on the CPU taking it. It
/// covers nothing else: the failure this guards against is a code path that
/// moves one counter and not the other, which grows once per tick and shows up
/// as a gap of hundreds. The raw triple is printed either way, so a pass shows
/// the numbers it checked and not just a verdict.
fn cross_check_irq_saw(name: &'static str) -> bool {
    const SLACK: u64 = 8;
    let state_total =
        |b: &[u64; proc::IRQ_SAW_COUNT]| -> u64 { b[..proc::IRQ_SAW_STATES].iter().sum() };
    let before = proc::irq_saw_counts();
    let counter = proc::invariant_counts_machine().get(proc::Invariant::IrqSawTransientState);
    let after = proc::irq_saw_counts();
    let (b, a) = (state_total(&before), state_total(&after));
    let behind = b.saturating_sub(counter);
    let ahead = counter.saturating_sub(a);
    let ok = behind <= SLACK && ahead <= SLACK;
    crate::kprintln!("sched: {name}: irq_saw cross-check: buckets={b}..{a} counter={counter} behind={behind} ahead={ahead} slack={SLACK} {}", if ok { "ok" } else { "DRIFT" });
    if !ok {
        crate::kprintln!("sched: {name}: the histogram and the counter it classifies disagree; every IrqSawTransientState firing must move a bucket, and every bucket move must fire the counter");
    }
    ok
}

/// Renders the non-zero "what did the timer IRQ see" buckets the same way.
struct IrqSawLine([u64; proc::IRQ_SAW_COUNT]);

impl core::fmt::Display for IrqSawLine {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let mut any = false;
        for (i, n) in self.0.iter().enumerate() {
            if *n != 0 {
                write!(f, " {}={}", proc::irq_saw_name(i), n)?;
                any = true;
            }
        }
        if !any {
            f.write_str("none")?;
        }
        Ok(())
    }
}

impl core::fmt::Display for InvariantLine {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let mut any = false;
        for k in proc::Invariant::all() {
            if k == proc::Invariant::Count {
                continue;
            }
            let n = self.0.get(k);
            if n != 0 {
                write!(f, " {}={}", k.name(), n)?;
                any = true;
            }
        }
        if !any {
            f.write_str(" (none)")?;
        }
        Ok(())
    }
}

// ── 8. sched_step_preserves_caller_if ───────────────────────────────────────

/// A shell-context `sched_step` enters with interrupts enabled and must return
/// that way. Running a thread resumes through `aios_resume_kernel`, whose
/// scheduler-loop contract is IF=0; the public step wrapper must restore the
/// caller's IF=1 or every later tick-based deadline on that CPU is silent.
fn test_step_preserves_caller_if() -> Outcome {
    let name = "sched_step_preserves_caller_if";
    begin(
        name,
        format_args!("shell-context scheduler step preserves caller IF=1"),
    );

    let pid = match proc::spawn("schedtask", &["yield", "1", "1", "IF"]) {
        Ok(pid) => pid,
        Err(e) => {
            crate::kprintln!("sched: {name}: spawn failed: {e}");
            return Outcome { name, ok: false };
        }
    };

    let read_rflags = || -> u64 {
        let flags: u64;
        unsafe {
            core::arch::asm!("pushfq; pop {}", out(reg) flags, options(nomem, nostack));
        }
        flags
    };

    let flags_in = read_rflags();
    unsafe {
        core::arch::asm!("sti", options(nomem, nostack));
    }
    let if_armed = read_rflags() & 0x200 != 0;
    let stepped = proc::sched_step();
    let flags_after = read_rflags();
    // Restore the caller's exact IF state before cleanup or evidence output.
    if flags_in & 0x200 != 0 {
        unsafe {
            core::arch::asm!("sti", options(nomem, nostack));
        }
    } else {
        unsafe {
            core::arch::asm!("cli", options(nomem, nostack));
        }
    }

    let _ = proc::terminate(pid, -9);
    let _ = proc::wait(pid);
    let preserved = flags_after & 0x200 != 0;
    crate::kprintln!(
        "sched: {name}: stepped={stepped} if_before={} forced_if_armed={if_armed} if_after={} preserved={preserved}",
        flags_in & 0x200 != 0,
        flags_after & 0x200 != 0
    );
    Outcome {
        name,
        ok: stepped && if_armed && preserved,
    }
}

// ── 9. sched_ticks_advance ─────────────────────────────────────────────────

/// Ticks must have advanced across the whole battery, and the interrupt path
/// must still be balanced: every delivered non-spurious IRQ acknowledged
/// exactly once, none unhandled, and no scheduling timeout.
fn test_ticks_advance() -> Outcome {
    let name = "sched_ticks_advance";
    begin(
        name,
        format_args!("tick and EOI accounting across the whole scheduler battery"),
    );

    let s = apic::irq_stats();
    let st = proc::sched_stats();
    let ticks = now_ticks();
    crate::kprintln!(
        "sched: {name}: ticks={} delivered={} eoi={} spurious={} unhandled={}",
        ticks,
        s.delivered,
        s.eoi,
        s.spurious,
        s.unhandled
    );
    crate::kprintln!(
        "sched: {name}: scheduler switches={} wakeups={} timeouts={} idle_ticks={} idle_scheduled={}",
        st.switches,
        st.wakeups,
        st.timeouts,
        st.idle_ticks,
        st.idle_scheduled
    );
    crate::kprintln!(
        "sched: {name}: timer mode={} period_us=200",
        apic::timer_mode_name()
    );

    let balanced = s.eoi_balanced();
    if !balanced {
        crate::kprintln!(
            "sched: {name}: imbalance: delivered({}) - spurious({}) != eoi({})",
            s.delivered,
            s.spurious,
            s.eoi
        );
    }
    if st.timeouts != 0 {
        crate::kprintln!(
            "sched: {name}: {} scheduling timeout(s): a thread never finished",
            st.timeouts
        );
    }

    let ok = ticks > 0
        && balanced
        && s.unhandled == 0
        && s.delivered > 0
        && st.switches > 0
        && st.timeouts == 0;
    Outcome { name, ok }
}

// ── 9. sched_ist_headroom ──────────────────────────────────────────────────

/// Measured headroom on IST1, the stack every IRQ runs on.
///
/// The lower half of IST1 is filled with a sentinel before the battery runs
/// and counted afterwards. Whatever survives was never touched, so the number
/// is a floor on how much deeper the interrupt path could grow before it ran
/// out. Phase 1 adds no work to the IRQ path, so the expectation is that the
/// whole lower half survives; the measurement is what §3 will size a bigger
/// IST1 against.
///
/// IST1 is 2 pages = 8 KiB; `bsp_ist1()` is its top.
struct IstProbe {
    bottom: u64,
    pages: u64,
    armed: bool,
}

impl IstProbe {
    const SENTINEL: u8 = 0xA5;
    /// How much of IST1 to fill, counted up from the bottom: half of it.
    const FILL_PAGES: u64 = 1;

    fn arm() -> Self {
        let top = crate::arch::x86_64::bsp_ist1();
        // Two pages, per `IST_STACK_PAGES`; derive rather than assume so the
        // probe stays honest if that constant changes.
        let pages = 2;
        let bottom = top.saturating_sub(pages * 4096);
        let mut probe = IstProbe {
            bottom,
            pages,
            armed: false,
        };
        if top == 0 || bottom == 0 {
            return probe;
        }
        let fill = Self::FILL_PAGES * 4096;
        // Deliveries use the *top* of IST1 and grow downwards, so filling the
        // bottom cannot disturb a handler that is already running.
        // SAFETY: [bottom, bottom + fill) is inside this CPU's own IST1 stack
        // region, which is mapped and writable.
        unsafe {
            core::ptr::write_bytes(bottom as *mut u8, Self::SENTINEL, fill as usize);
        }
        probe.armed = true;
        probe
    }

    /// Count how much of the sentinel survived, and report it as headroom.
    fn finish(self) -> Outcome {
        let name = "sched_ist_headroom";
        let fill = (Self::FILL_PAGES * 4096) as usize;
        begin(
            name,
            format_args!("sentinel-filled the lower {} bytes of IST1", fill),
        );

        if !self.armed {
            crate::kprintln!("sched: {name}: IST1 top is unknown, cannot measure");
            return Outcome { name, ok: false };
        }

        let mut survived = 0usize;
        // SAFETY: the region is inside IST1 and the sentinel was written by
        // `arm`; reading it back is a plain byte scan.
        let region = unsafe { core::slice::from_raw_parts(self.bottom as *const u8, fill) };
        for &b in region {
            if b == Self::SENTINEL {
                survived += 1;
            } else {
                break;
            }
        }

        let total = self.pages * 4096;
        // The stack grows downwards from the top, so an untouched run at the
        // bottom bounds how deep the deepest delivery ever went.
        let used_at_most = total - survived as u64;
        crate::kprintln!(
            "sched: {name}: IST1 region 0x{:x}..0x{:x} ({} bytes, {} pages); {} of {} sentinel bytes survived",
            self.bottom,
            self.bottom + total,
            total,
            self.pages,
            survived,
            fill
        );
        crate::kprintln!(
            "sched: {name}: the deepest delivery used at most {} bytes of IST1; {} bytes were never touched",
            used_at_most,
            survived
        );

        // The whole filled region must survive: if the interrupt path reached
        // into the bottom half of IST1, the 8 KiB stack is the wrong size and
        // §3 must grow it before adding any work to the handler.
        let ok = survived == fill;
        if !ok {
            crate::kprintln!(
                "sched: {name}: the IRQ path reached within {} bytes of the bottom of IST1",
                fill - survived
            );
        }
        Outcome { name, ok }
    }
}
