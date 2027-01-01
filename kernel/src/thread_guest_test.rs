//! Stage E6b guest battery: sibling threads of one real user process.
//!
//! Every case runs the embedded `thread_smoke` program (`user/thread_smoke`)
//! in one mode. Its main thread spawns siblings with syscall 43; each
//! sibling proves it runs its own code by computing a witness from a nonce
//! this battery draws at run time, the id `THREAD_SELF` returns to it and
//! the stack pointer it was entered with, and prints it. The main thread
//! checks the witness against the control record the kernel wrote for that
//! sibling and exits with the mode's own code. A case passes only on that
//! exact code, with the frame count and the spawned-stack counters back
//! where they were before it (`frames_delta=0`, every `*_delta=0`).
//!
//! The cases run after `multicore_test` turned AP scheduling on, so on a
//! machine with more than one CPU the siblings run on the APs too. The
//! cross-CPU case is skipped, with a reason, when no AP schedules.

use alloc::format;
use alloc::string::String;

use crate::proc::{self, ThreadState, NO_CPU};

const PROGRAM: &str = "thread_smoke";
const CASES: u32 = 8;
/// The code the kernel terminates the `sleep_kill` process with.
const KILL_CODE: i64 = 0x6E66;
/// How long a case drives the scheduler itself: 150000 ticks of 200 us.
const DRIVE_TICKS: u64 = 150_000;
/// CPUs the cross-CPU case's siblings were dispatched on (kernel record).
static CHILD_CPUS_SEEN: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

enum Verdict {
    Pass(String),
    Fail(String),
    Skip(String),
}

#[derive(Clone, Copy)]
struct Snapshot {
    frames: u64,
    counts: (u64, u64, u64, u64),
}

fn snapshot() -> Snapshot {
    Snapshot {
        frames: crate::mm::with(|fa| crate::mm::FrameAllocator::allocated_pages(fa)),
        counts: proc::thread_stack_counts(),
    }
}

/// The deltas since `before`, as the `key=value` tail of a marker, and
/// whether every one is zero.
fn deltas(before: Snapshot) -> (String, bool) {
    let after = snapshot();
    let frames = after.frames as i64 - before.frames as i64;
    let (a, b) = (after.counts, before.counts);
    let d = (a.0.wrapping_sub(b.0), a.1.wrapping_sub(b.1), a.2.wrapping_sub(b.2), a.3.wrapping_sub(b.3));
    let text = format!(
        "frames_delta={frames} stack_inv_delta={} bind_inv_delta={} refusals_delta={} orphans_delta={}",
        d.0, d.1, d.2, d.3
    );
    (text, frames == 0 && d == (0, 0, 0, 0))
}

fn settle(before: Snapshot, detail: String) -> Verdict {
    let (tail, clean) = deltas(before);
    if clean {
        Verdict::Pass(format!("{detail} {tail}"))
    } else {
        Verdict::Fail(format!("{detail} {tail}"))
    }
}

/// A per-case nonce from the TSC, never zero.
fn nonce(case: u64) -> u64 {
    let t = crate::arch::x86_64::apic::rdtsc();
    let n = (t ^ case.wrapping_mul(0x9E37_79B9_7F4A_7C15)).rotate_left(23);
    if n == 0 {
        0x6E6F_6E63_6500_0001
    } else {
        n
    }
}

/// Run one mode to completion through `proc::run` (spawn, wait, reap).
fn case_run(mode: &str, case: u64, expect: i64) -> Verdict {
    let before = snapshot();
    let nonce = nonce(case);
    let n = format!("{nonce:016x}");
    match proc::run(PROGRAM, &[mode, n.as_str()]) {
        Ok(code) if code == expect => settle(before, format!("nonce={nonce:#018x} code={code:#x}")),
        Ok(code) => Verdict::Fail(format!("nonce={nonce:#018x} exit code {code:#x} expected {expect:#x}")),
        Err(e) => Verdict::Fail(format!("nonce={nonce:#018x} run failed: {e}")),
    }
}

/// The live threads of `pid`, from the scheduler's thread table.
#[derive(Default)]
struct Scan {
    live: u32,
    sleeping: u32,
    children: u32,
    dispatched: u32,
    child_cpus: u32,
}

fn scan(pid: u16, main: Option<u16>) -> Scan {
    let mut s = Scan::default();
    for tid in 1..proc::MAX_THREADS as u16 {
        let Some(st) = proc::thread_stats(tid) else { continue };
        if st.pid != pid {
            continue;
        }
        // `cpu_mask` is the scheduler's own record, set when it dispatches
        // the thread on a CPU (bit = CPU index, 0 = BSP). Read for dead
        // slots too, while they are still present.
        if Some(tid) != main {
            s.child_cpus |= st.cpu_mask;
        }
        if st.state.is_dead() {
            continue;
        }
        s.live += 1;
        if st.state == ThreadState::Sleeping && st.run_cpu == NO_CPU {
            s.sleeping += 1;
        }
        if Some(tid) != main {
            s.children += 1;
            if st.sched_count > 0 {
                s.dispatched += 1;
            }
        }
    }
    s
}

/// Step the scheduler on this CPU until `stop` holds for a scan of `pid`,
/// at most `DRIVE_TICKS`. `None`: it did not.
fn drive_until(pid: u16, main: Option<u16>, mut stop: impl FnMut(&Scan) -> bool) -> Option<Scan> {
    let start = proc::tick_now();
    loop {
        let s = scan(pid, main);
        if stop(&s) {
            return Some(s);
        }
        if proc::tick_now().wrapping_sub(start) > DRIVE_TICKS {
            return None;
        }
        let _ = proc::sched_step_once();
    }
}

fn abandon(pid: u16) {
    let _ = proc::terminate(pid, -1);
    let _ = proc::wait(pid);
}

fn case_basic() -> Verdict {
    case_run("basic", 1, 0x6E61)
}

fn case_detached() -> Verdict {
    case_run("detached", 2, 0x6E62)
}

fn case_main_first() -> Verdict {
    case_run("main_first", 3, 0x6E63)
}

/// Four spawn-join cycles on one slot: the last three reuse its stack.
fn case_churn() -> Verdict {
    let (reuses0, _) = proc::thread_stack_reuses_and_evicts();
    let verdict = case_run("churn", 4, 0x6E64);
    let (reuses1, _) = proc::thread_stack_reuses_and_evicts();
    let reuses = reuses1.wrapping_sub(reuses0);
    match verdict {
        Verdict::Pass(d) if reuses >= 3 => Verdict::Pass(format!("{d} reuses={reuses}")),
        Verdict::Pass(d) => Verdict::Fail(format!("{d} reuses={reuses} expected at least 3")),
        other => other,
    }
}

/// Two siblings on a machine with a scheduling AP: each reads its APIC id
/// with CPUID in Ring 3 and checks its TLS on every round.
fn case_cross_cpu() -> Verdict {
    let online = crate::percpu::online_count();
    let aps = (1..online).filter(|&c| crate::percpu::cpu_slot(c).is_scheduling()).count();
    if aps == 0 {
        return Verdict::Skip(format!("single scheduling cpu online={online}"));
    }
    let before = snapshot();
    let nonce = nonce(5);
    let bsp = crate::percpu::cpu_slot(0).apic_id;
    let n = format!("{nonce:016x}");
    let b = format!("{bsp}");
    let pid = match proc::spawn(PROGRAM, &["tls_smp", n.as_str(), b.as_str()]) {
        Ok(pid) => pid,
        Err(e) => return Verdict::Fail(format!("nonce={nonce:#018x} spawn failed: {e}")),
    };
    let main = proc::thread_of(pid);
    let mut child_cpus = 0u32;
    let done = drive_until(pid, main, |s| {
        child_cpus |= s.child_cpus;
        s.live == 0
    });
    if done.is_none() {
        abandon(pid);
        return Verdict::Fail(format!("nonce={nonce:#018x} process still live after the drive budget"));
    }
    // One more read before the reap frees the slots.
    child_cpus |= scan(pid, main).child_cpus;
    CHILD_CPUS_SEEN.store(child_cpus, core::sync::atomic::Ordering::Relaxed);
    match proc::wait(pid) {
        Some(0x6E65) if child_cpus & !1 != 0 => settle(
            before,
            format!("nonce={nonce:#018x} code=0x6e65 bsp_apic={bsp} aps={aps} child_cpus_seen={child_cpus:#x}"),
        ),
        Some(0x6E65) => Verdict::Fail(format!(
            "nonce={nonce:#018x} no sibling was dispatched on an AP, child_cpus_seen={child_cpus:#x}"
        )),
        other => Verdict::Fail(format!("nonce={nonce:#018x} exit code {other:?} expected 0x6e65")),
    }
}

/// Terminate a process while all three of its threads sleep: the main
/// thread and two siblings that ran first (each printed its witness).
fn case_sleep_kill() -> Verdict {
    let before = snapshot();
    let nonce = nonce(6);
    let n = format!("{nonce:016x}");
    let pid = match proc::spawn(PROGRAM, &["sleep_kill", n.as_str()]) {
        Ok(pid) => pid,
        Err(e) => return Verdict::Fail(format!("nonce={nonce:#018x} spawn failed: {e}")),
    };
    let main = proc::thread_of(pid);
    let armed = drive_until(pid, main, |s| {
        s.live == 0 || (s.live == 3 && s.sleeping == 3 && s.children == 2 && s.dispatched == 2)
    });
    let Some(s) = armed else {
        abandon(pid);
        return Verdict::Fail(format!("nonce={nonce:#018x} threads never all slept"));
    };
    if s.live == 0 {
        let code = proc::wait(pid);
        return Verdict::Fail(format!("nonce={nonce:#018x} process ended before the terminate, code {code:?}"));
    }
    let in_place0 = proc::killed_in_place();
    if !proc::terminate(pid, KILL_CODE) {
        abandon(pid);
        return Verdict::Fail(format!("nonce={nonce:#018x} terminate refused"));
    }
    // Every live thread is either killed in place or given a deposit; three
    // in place out of three means no deposit was taken.
    let in_place = proc::killed_in_place().wrapping_sub(in_place0);
    // Measured when the terminate was armed, and the path it then took.
    let shape = format!(
        "threads={} sleeping={} children={} dispatched={} killed_in_place={in_place}",
        s.live, s.sleeping, s.children, s.dispatched
    );
    if in_place != 3 {
        let _ = proc::wait(pid);
        return Verdict::Fail(format!("nonce={nonce:#018x} {shape} expected 3 killed in place"));
    }
    match proc::wait(pid) {
        Some(KILL_CODE) => settle(before, format!("nonce={nonce:#018x} code={KILL_CODE:#x} {shape}")),
        other => Verdict::Fail(format!("nonce={nonce:#018x} exit code {other:?} expected {KILL_CODE:#x}")),
    }
}

fn case_hostile() -> Verdict {
    case_run("hostile", 7, 0x6E67)
}

/// Six 255-page siblings, then a 16-page one that must evict.
fn case_evict() -> Verdict {
    let (_, evicts0) = proc::thread_stack_reuses_and_evicts();
    let verdict = case_run("evict", 8, 0x6E68);
    let (_, evicts1) = proc::thread_stack_reuses_and_evicts();
    let evicts = evicts1.wrapping_sub(evicts0);
    match verdict {
        Verdict::Pass(d) if evicts >= 1 => Verdict::Pass(format!("{d} evicts={evicts}")),
        Verdict::Pass(d) => Verdict::Fail(format!("{d} evicts={evicts} expected at least 1")),
        other => other,
    }
}

/// Run every case. Returns (passed, failed, skipped).
pub fn run_all() -> (u32, u32, u32) {
    let cases: [(&str, fn() -> Verdict); CASES as usize] = [
        ("thread.spawn_join_exit_basic", case_basic),
        ("thread.detached_spawn_and_exit", case_detached),
        ("thread.main_exits_first_child_sets_proc_code", case_main_first),
        ("thread.joinable_churn_stack_reuse_and_reap", case_churn),
        ("thread.cross_cpu_spawn_and_tls_isolation", case_cross_cpu),
        ("thread.terminate_sleeping_siblings_reclaims_all", case_sleep_kill),
        ("thread.hostile_refusals_zero_leak", case_hostile),
        ("thread.quota_evict_real_glue", case_evict),
    ];
    let start = snapshot();
    let (reuses0, evicts0) = proc::thread_stack_reuses_and_evicts();
    let (mut passed, mut failed, mut skipped) = (0u32, 0u32, 0u32);
    // The program is embedded only when `AIOS_THREAD_SMOKE=1
    // scripts/build-user.sh` installed it (see kernel/build.rs). Without it
    // every case is skipped, never failed; the CI guest job requires PASS.
    let embedded = crate::embedded::find(PROGRAM).is_some();
    for (name, case) in cases {
        crate::kprintln!("[TEST:BEGIN] {name}");
        let verdict = if embedded {
            case()
        } else {
            Verdict::Skip(String::from("thread_smoke not embedded"))
        };
        match verdict {
            Verdict::Pass(detail) => {
                passed += 1;
                crate::kprintln!("[TEST:PASS] {name} {detail}");
            }
            Verdict::Fail(reason) => {
                failed += 1;
                crate::kprintln!("[TEST:FAIL] {name} reason=\"{reason}\"");
            }
            Verdict::Skip(reason) => {
                skipped += 1;
                crate::kprintln!("[TEST:SKIP] {name} reason=\"{reason}\"");
            }
        }
    }
    let (tail, _) = deltas(start);
    let (reuses1, evicts1) = proc::thread_stack_reuses_and_evicts();
    crate::kprintln!(
        "STAGEE6_GUEST cases={CASES} passed={passed} failed={failed} skipped={skipped} cpus={} {tail} reuses={} evicts={} child_cpus_seen={:#x}",
        crate::percpu::online_count(),
        reuses1.wrapping_sub(reuses0),
        evicts1.wrapping_sub(evicts0),
        CHILD_CPUS_SEEN.load(core::sync::atomic::Ordering::Relaxed)
    );
    (passed, failed, skipped)
}
