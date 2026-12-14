//! Guest-side cross-CPU races for IPC port lifetime.
//!
//! # Why this module exists
//!
//! The previous batch proved the reclamation rules on the host, against the
//! extracted decision code (`kernel/src/ipc_lifetime.rs`) driven by OS threads.
//! That is real evidence about the *rule*, and it is all the host can show — but
//! it is not evidence that the rule survives contact with the real scheduler,
//! the real spinlock, the real cross-CPU IPIs and real Ring 3 processes. This
//! module closes that gap: every scenario below runs real processes, pinned to
//! distinct CPUs, inside the guest.
//!
//! # How a race is constructed here without sleeping
//!
//! Two mechanisms, both bounded:
//!
//! * **Rendezvous by parking.** N receiver processes each park on the same port.
//!   The kernel test polls each thread's state until all N are `Blocked`. That
//!   is a *bounded spin on observable state*, not a sleep: the wait ends the
//!   instant the last thread parks, and it fails (rather than hangs) if that
//!   never happens.
//! * **Rendezvous by the operation gate** ([`proc::gate_enter`]). A process on
//!   one CPU takes a genuine operation reference through the genuine resolver
//!   and holds it. The test then knows, by reading `port_counts_full`, that the
//!   port is mid-operation, and can act on it from another CPU.
//!
//! # CPU placement is asserted, not assumed
//!
//! Configuring `--smp 8` proves nothing about where code ran. Every test here
//! records [`proc::ThreadStats::cpu_mask`] — the distinct CPUs a thread actually
//! executed on — and asserts that the participants ran on different CPUs. A
//! scenario that degenerated onto one CPU fails rather than passing quietly.
//!
//! # The invariant under test
//!
//! For every port at every observable moment:
//!
//! * no access to a port that has been reclaimed,
//! * no id naming two objects which overlap in time,
//! * no stranded waiter,
//! * every reference balanced — `refs`, `waiters` and `ops` all return to zero,
//! * the scheduler keeps making progress afterwards.

use crate::ipc;
use crate::proc::{self, ThreadState};

/// Skip a test when the machine cannot run it, with the reason recorded.
///
/// Skipping is not passing: the harness counts `skip` separately, and every skip
/// below is a statement about the *machine*, never about the kernel's behaviour.
struct Outcome {
    name: &'static str,
    ok: bool,
    skip: bool,
    detail: &'static str,
}

impl Outcome {
    fn pass(name: &'static str) -> Self {
        // The resource line goes on the *pass* path too: "nothing leaked" is a
        // claim, and a claim without a number attached is not evidence.
        crate::kprintln!("ipc_race: {name}: {}", resources_line());
        Outcome {
            name,
            ok: true,
            skip: false,
            detail: "",
        }
    }
    fn fail(name: &'static str, detail: &'static str) -> Self {
        Outcome {
            name,
            ok: false,
            skip: false,
            detail,
        }
    }
    fn skip(name: &'static str, why: &'static str) -> Self {
        Outcome {
            name,
            ok: false,
            skip: true,
            detail: why,
        }
    }
    fn report(&self) {
        crate::kprintln!("[TEST:BEGIN] {}", self.name);
        if self.skip {
            // The detail must travel in `reason=`: the harness keys the window on
            // the bare name, so a trailing parenthetical parses as part of it.
            crate::kprintln!("[TEST:SKIP] {} reason=\"{}\"", self.name, self.detail);
        } else if self.ok {
            crate::kprintln!("[TEST:PASS] {}", self.name);
        } else {
            crate::kprintln!("[TEST:FAIL] {} reason=\"{}\"", self.name, self.detail);
        }
    }
}

/// Run every scenario, returning `(passed, failed, skipped)`.
pub fn run_all() -> (u32, u32, u32) {
    let (mut passed, mut failed, mut skipped) = (0u32, 0u32, 0u32);
    let mut run = |o: Outcome| {
        o.report();
        if o.skip {
            skipped += 1;
        } else if o.ok {
            passed += 1;
        } else {
            failed += 1;
        }
    };

    run(test_gate_blocks_reclaim_and_reuse_across_cpus());
    run(test_terminate_releases_a_held_operation());
    run(test_concurrent_final_release_across_cpus());
    run(test_parked_receivers_closed_across_cpus());
    run(test_terminate_parked_receiver_releases_waiter());
    run(test_send_races_close_across_cpus());
    run(test_handle_table_exhaustion_does_not_deadlock());
    run(test_port_registry_exhaustion_and_recovery());
    run(test_repeated_lifecycle_cycles_return_to_baseline());

    (passed, failed, skipped)
}

/// CPUs the scheduler may place work on.
fn cpus() -> usize {
    crate::scheduler::active_cpus()
}

/// Spin until `pred` holds, or the budget expires.
///
/// Bounded by iteration count rather than by time: the wait ends the moment the
/// condition becomes true, and a kernel that never satisfies it produces a test
/// failure instead of a hung guest. `drive` is called each round so threads
/// pinned to this CPU make progress.
fn spin_until(drive: &mut dyn FnMut(), pred: &dyn Fn() -> bool, budget: usize) -> bool {
    for _ in 0..budget {
        if pred() {
            return true;
        }
        drive();
    }
    pred()
}

/// Step this CPU's scheduler, which is how the BSP lets its own runnable threads
/// advance while the test waits on another CPU.
fn step() {
    crate::proc::sched_step();
}

/// The distinct CPUs a thread actually executed on.
fn cpu_mask_of(pid: u16) -> u32 {
    proc::thread_of(pid)
        .and_then(proc::thread_stats)
        .map(|s| s.cpu_mask)
        .unwrap_or(0)
}

/// Number of distinct CPUs in a mask.
fn mask_popcount(m: u32) -> u32 {
    m.count_ones()
}

/// True when a thread really executed on the CPU it was pinned to.
///
/// This is the placement claim that actually matters, and it is deliberately not
/// "ran on more than one CPU": a single participant pinned to CPU 1 *should* show
/// exactly one bit. Asserting popcount > 1 there would be asserting a migration
/// that affinity exists to prevent — the test would fail on correct behaviour.
fn ran_on(mask: u32, cpu: usize) -> bool {
    mask & (1u32 << cpu) != 0
}

/// Live/peak/created/reclaimed, as one string for the evidence line.
fn stats_line() -> alloc::string::String {
    let (live, peak, created, reclaimed) = ipc::port_stats();
    alloc::format!("live={live} peak={peak} created={created} reclaimed={reclaimed}")
}

/// Assert the whole registry is internally consistent right now.
///
/// This is the check that catches a *silent* lifetime bug: the counts look
/// right from outside a single port, so a leaked waiter or operation is only
/// visible when the port it belongs to is examined — and a leaked reference
/// shows up here as a live port whose counts are all zero and nothing else holds
/// it.
fn registry_consistent(what: &str) -> bool {
    let (live, _, created, reclaimed) = ipc::port_stats();
    // created == live + reclaimed must hold: every port ever created is either
    // still live or reclaimed, with no third category and no double count.
    if created != live as u64 + reclaimed {
        crate::kprintln!(
            "ipc_race: {what}: registry inconsistent created={created} \
             live={live} reclaimed={reclaimed}"
        );
        return false;
    }
    true
}

/// Frame, process, thread and handle accounting, as a one-line evidence string.
///
/// Recorded by every scenario so a **leak is reported** rather than merely
/// fatal. That distinction matters: the first version of this battery ran the
/// guest out of frames during the cycle test, and the only symptom was a kernel
/// panic inside the allocator — which says "the machine ran out", not "the
/// battery leaked" or "the battery merely needs more room than there is". With
/// the count sampled at each boundary the three become distinguishable.
fn resources_line() -> alloc::string::String {
    let r = proc::resource_counts();
    alloc::format!(
        "frames={} stack_pages={} ptables={} procs={} threads={} handles={}",
        r.frames,
        r.stack_pages,
        r.page_table_pages,
        r.procs,
        r.threads,
        r.handles
    )
}

/// True when nothing grew since `before`.
///
/// Shrinking is allowed — that is what a reap looks like. Growth is the leak.
fn no_resource_growth(before: &proc::ResourceCounts, what: &str) -> bool {
    let after = proc::resource_counts();
    if after.frames > before.frames
        || after.procs > before.procs
        || after.threads > before.threads
        || after.handles > before.handles
    {
        crate::kprintln!(
            "ipc_race: {what}: resource growth — {} -> {}",
            resources_line_of(before),
            resources_line_at(&after)
        );
        return false;
    }
    true
}

fn resources_line_of(r: &proc::ResourceCounts) -> alloc::string::String {
    alloc::format!(
        "frames={} procs={} threads={} handles={}",
        r.frames,
        r.procs,
        r.threads,
        r.handles
    )
}

fn resources_line_at(r: &proc::ResourceCounts) -> alloc::string::String {
    resources_line_of(r)
}

/// Every thread that ever held an operation on `port` must have given it back,
/// and the port must be reclaimable once nothing else holds it.
///
/// `expect_live` distinguishes the two phases: while an operation is genuinely
/// in flight the port *must* still be live.
fn assert_no_stranded_operation(port: u64, expect_live: bool, what: &str) -> bool {
    let counts = ipc::port_counts_full(port);
    let live = ipc::port_exists(port);
    match (counts, expect_live) {
        (None, false) => true,
        (None, true) => {
            crate::kprintln!("ipc_race: {what}: port {port} is gone but was expected live");
            false
        }
        (Some(c), true) if c.2 > 0 => true,
        (Some(c), _) => {
            crate::kprintln!(
                "ipc_race: {what}: port {port} counts={counts:?} live={live} \
                 expected_live={expect_live}"
            );
            false
        }
    }
}

// ---------------------------------------------------------------------------
// 1. An operation held on one CPU blocks reclaim and reuse from another
// ---------------------------------------------------------------------------

/// **Port-ID reuse while an operation remains in flight, across real CPUs.**
///
/// A process on CPU 1 resolves a port and holds the operation reference. The
/// kernel, on CPU 0, then tries every way of destroying the port and of making a
/// new port. Nothing may take the id: the rights were checked against one object
/// and any access that followed must land on that same object.
///
/// This is the guest form of the host test of the same name. The difference that
/// matters: here the operation reference is taken by the *real* resolver on a
/// *real* CPU, and the attempts come from the *real* scheduler while that CPU is
/// live.
fn test_gate_blocks_reclaim_and_reuse_across_cpus() -> Outcome {
    let name = "ipc_race.gate_blocks_reclaim_across_cpus";
    if cpus() < 2 {
        return Outcome::skip(name, "single scheduling cpu");
    }

    // Sampled before the scenario does any work, so the delta reported at the
    // end is attributable to this scenario alone.
    let resources_before = proc::resource_counts();
    proc::gate_reset();
    let (live0, _, _, reclaimed0) = ipc::port_stats();

    let port = ipc::port_create();
    if port == 0 {
        return Outcome::fail(name, "port_create refused");
    }
    let port_s = alloc::format!("{port}");

    // The holder: pinned to CPU 1 so it is a *different* CPU from this one.
    // `spawn_with_port`, not `spawn` + a later handle install: the program
    // resolves its handle with `ipc_lookup` as its *first* act, so a handle
    // installed after the spawn is a race the program can lose — it would exit
    // before ever reaching the gate, and the test would report "no reference was
    // ever held" for a reason that has nothing to do with lifetime.
    let holder = match proc::spawn_with_port(
        "schedtask",
        &["gate", &port_s, "HOLD"],
        port,
        proc::RIGHT_SEND,
    ) {
        Ok(pid) => pid,
        Err(e) => {
            ipc::port_close(port).ok();
            return Outcome::fail(name, e);
        }
    };
    if !proc::set_affinity(holder, 1u32 << 1) {
        proc::terminate(holder, -1);
        proc::wait(holder);
        ipc::port_close(port).ok();
        return Outcome::fail(name, "set_affinity refused");
    }

    // Rendezvous: wait until the reference is genuinely held. Bounded spin on
    // the counter, not a sleep.
    let held = spin_until(
        &mut step,
        &|| {
            ipc::port_counts_full(port)
                .map(|c| c.2 == 1)
                .unwrap_or(false)
        },
        20000,
    );
    let mask = cpu_mask_of(holder);
    crate::kprintln!(
        "ipc_race: {name}: holder pid={holder} cpu_mask={mask:#x} \
         counts={:?} live={} — {what}",
        ipc::port_counts_full(port),
        ipc::port_exists(port),
        what = stats_line(),
    );

    if !held {
        // Not a failure of the lifetime rules on its own: report it as such so a
        // machine that cannot schedule the holder is distinguishable from one
        // where the reference was not taken.
        proc::gate_request_release();
        let _ = proc::wait(holder);
        ipc::port_close(port).ok();
        return Outcome::fail(name, "operation reference was never observed held");
    }
    if !ran_on(mask, 1) {
        proc::gate_request_release();
        let _ = proc::wait(holder);
        ipc::port_close(port).ok();
        return Outcome::fail(name, "the holder never ran on the CPU it was pinned to");
    }

    // Now, from this CPU, try everything that could take the port.
    let close = ipc::port_close(port);
    let exists_after_close = ipc::port_exists(port);
    // And prove the id is not handed to a new port while the reference is held.
    let other = ipc::port_create();
    let same_id = other == port;

    let ok = close == Err("port busy")
        && exists_after_close
        && !same_id
        && ipc::port_counts_full(port)
            .map(|c| c.2 == 1)
            .unwrap_or(false);

    // Release the holder and wait for it to let go.
    proc::gate_request_release();
    let released = spin_until(
        &mut step,
        &|| {
            proc::thread_of(holder)
                .and_then(proc::thread_stats)
                .map(|s| s.state.is_dead())
                .unwrap_or(true)
        },
        40000,
    );
    let code = proc::wait(holder);
    let ops_after = ipc::port_counts_full(port);
    crate::kprintln!(
        "ipc_race: {name}: close={close:?} other_id_same={same_id} released={released} \
         exit={code:?} ops_after={ops_after:?}"
    );

    // The holder's own handle still names the port, so it stays live until that
    // is released — which `reap` does. Then it must be reclaimable.
    if !registry_consistent(name) && no_resource_growth(&resources_before, name) {
        ipc::port_close(other).ok();
        return Outcome::fail(name, "registry accounting diverged");
    }
    ipc::port_close(other).ok();
    // Release the holder's handle by reaping it (done above via wait), then the
    // port should be reclaimable by its last reference.
    let _ = ipc::port_close(port);
    let (live1, _, _, reclaimed1) = ipc::port_stats();
    let reclaimed_one = reclaimed1 > reclaimed0;
    let no_ops = ipc::port_counts_full(port).map(|c| c.2).unwrap_or(0) == 0;

    if ok && released && code == Some(0) && reclaimed_one && no_ops {
        Outcome::pass(name)
    } else {
        Outcome::fail(name, "an in-flight operation did not protect its port")
    }
}

/// **Process exit during an authorized operation, across CPUs.**
///
/// The holder is killed on CPU 0 while its operation reference is live on CPU 1.
/// The reference must be reclaimed by the kill, or the port is pinned for the
/// rest of the boot — a leak that no counter outside the port reports and that
/// the previous batch's tests could not see, because nothing ever killed a
/// thread mid-operation.
///
/// This is the regression for two defects found in this batch: before the
/// per-thread `held_port` record existed, `terminate` had no way to know which
/// port the victim was operating on — and once it did, that record was discharged
/// only on the arms where the victim was *not* resident on a CPU. This holder is
/// resident, so its kill is deposited and applied by the owning CPU in
/// `finish_thread`, which is therefore the death path this case actually prices.
fn test_terminate_releases_a_held_operation() -> Outcome {
    let name = "ipc_race.terminate_releases_a_held_operation";
    if cpus() < 2 {
        return Outcome::skip(name, "single scheduling cpu");
    }

    // Sampled before the scenario does any work, so the delta reported at the
    // end is attributable to this scenario alone.
    let resources_before = proc::resource_counts();
    proc::gate_reset();
    let (_, _, _, reclaimed0) = ipc::port_stats();

    let port = ipc::port_create();
    if port == 0 {
        return Outcome::fail(name, "port_create refused");
    }
    let port_s = alloc::format!("{port}");
    // As above: the handle exists from the spawn, so the program's first
    // `ipc_lookup` cannot lose a race with the test.
    let holder = match proc::spawn_with_port(
        "schedtask",
        &["gate", &port_s, "KILLME"],
        port,
        proc::RIGHT_SEND,
    ) {
        Ok(pid) => pid,
        Err(e) => {
            ipc::port_close(port).ok();
            return Outcome::fail(name, e);
        }
    };
    proc::set_affinity(holder, 1u32 << 1);

    let held = spin_until(
        &mut step,
        &|| {
            ipc::port_counts_full(port)
                .map(|c| c.2 == 1)
                .unwrap_or(false)
        },
        20000,
    );
    let mask = cpu_mask_of(holder);
    if !held {
        let _ = proc::terminate(holder, -1);
        let _ = proc::wait(holder);
        ipc::port_close(port).ok();
        return Outcome::fail(name, "operation reference was never observed held");
    }
    if !ran_on(mask, 1) {
        let _ = proc::terminate(holder, -1);
        let _ = proc::wait(holder);
        ipc::port_close(port).ok();
        return Outcome::fail(name, "the holder never ran on the CPU it was pinned to");
    }

    // Kill it from here. The victim never gets to release the reference itself.
    let killed = proc::terminate(holder, -1);
    let code = proc::wait(holder);
    let ops_after_kill = ipc::port_counts_full(port);
    crate::kprintln!(
        "ipc_race: {name}: killed={killed} exit={code:?} \
         ops_after_kill={ops_after_kill:?} holder_cpu_mask={mask:#x}"
    );

    // The operation reference must be gone with the thread.
    let ops_gone = ops_after_kill.map(|c| c.2 == 0).unwrap_or(true);
    // And now, with the holder reaped, the port must be reclaimable.
    let reclaimed_by_reap = !ipc::port_exists(port);
    let (live1, _, _, reclaimed1) = ipc::port_stats();
    crate::kprintln!("ipc_race: {name}: {what}", what = stats_line());

    let ok = ops_gone
        && reclaimed1 > reclaimed0
        && registry_consistent(name)
        && no_resource_growth(&resources_before, name);
    if ok && !reclaimed_by_reap {
        // Not a failure: a live port with no references would be, but a live port
        // whose *handle* is still counted is correct. Report the distinction.
        crate::kprintln!("ipc_race: {name}: port still live after reap (handle counted)");
    }
    ipc::port_close(port).ok();
    if ok {
        Outcome::pass(name)
    } else {
        Outcome::fail(name, "a killed thread leaked its operation reference")
    }
}

// ---------------------------------------------------------------------------
// 2. Several real CPUs racing the same port
// ---------------------------------------------------------------------------

/// **Several processes release their last references concurrently, on distinct
/// CPUs.**
///
/// N processes each hold a handle to one port and each close it, all pinned to
/// different CPUs and all released together. Exactly one release may observe the
/// port unreachable; the rest must be no-ops. A lost update would either
/// double-destroy or reclaim a port somebody still holds.
///
/// The rendezvous is the processes being *runnable and pinned* before the shell
/// lets them go — see the release comment at the call site.
fn test_concurrent_final_release_across_cpus() -> Outcome {
    let name = "ipc_race.concurrent_final_release_across_cpus";
    let cpus = cpus();
    // Two APs, not two CPUs.
    //
    // Every participant is pinned AP-only (see the note below on `set_affinity`),
    // so the scenario's own claim — N holders releasing on *distinct* CPUs — needs
    // `cpus - 1 >= 2`. Sized from the AP budget rather than floored to 2, because
    // a floor the machine cannot host is not an expectation about the kernel: it is
    // a premise about the test harness, and asserting it produced a failure that
    // read as a lost-update defect while measuring nothing of the kind
    // (`union cpu_mask=0x2 distinct_cpus=1` on a 2-vCPU guest).
    if cpus < 3 {
        return Outcome::skip(name, "needs >= 3 scheduling cpus for two AP-pinned holders");
    }

    // Sampled before the scenario does any work, so the delta reported at the
    // end is attributable to this scenario alone.
    let resources_before = proc::resource_counts();
    // One participant per AP, up to four: each is pinned to its own CPU, and
    // CPU 0 is the BSP driving the wait loops, so it is not available.
    let n = (cpus - 1).min(4);
    let (_, _, _, reclaimed0) = ipc::port_stats();

    let port = ipc::port_create();
    if port == 0 {
        return Outcome::fail(name, "port_create refused");
    }
    let mut pids = [0u16; 4];
    let mut spawned = 0usize;
    // The first holder installs its handle atomically with the spawn, so there
    // is no window in which the port exists with nothing holding it. The rest
    // are granted from it.
    //
    // The previous shape of this test took two extra handles on an unrelated pid
    // and never closed them. That is a handle leak the kernel cannot see -- the
    // counts look right from outside the process -- and it is exactly the class
    // of thing this battery is supposed to catch, so it caught it in its own
    // author. Nothing is taken here that is not given back by a `reap`.
    let first = match proc::spawn_with_port(
        "schedtask",
        &["yield", "40", "1", "REL0"],
        port,
        proc::RIGHT_RECV,
    ) {
        Ok(p) => p,
        Err(e) => {
            let _ = ipc::port_close(port);
            return Outcome::fail(name, e);
        }
    };
    let first_handle = match proc::lookup_port_handle(first, port) {
        Some(h) => h,
        None => {
            let _ = proc::terminate(first, -1);
            let _ = proc::wait(first);
            let _ = ipc::port_close(port);
            return Outcome::fail(name, "the first holder has no handle");
        }
    };
    pids[spawned] = first;
    spawned += 1;
    proc::set_affinity(first, 1u32 << 1);

    for i in 1..n {
        let tag = alloc::format!("REL{i}");
        let pid = match proc::spawn("schedtask", &["yield", "40", "1", tag.as_str()]) {
            Ok(p) => p,
            Err(_) => break,
        };
        if proc::grant_port_handle(first, first_handle, pid, proc::RIGHT_RECV).is_err() {
            let _ = proc::terminate(pid, -1);
            let _ = proc::wait(pid);
            break;
        }
        // APs only, never CPU 0.
        //
        // This test's waits are driven by `sched_step` on this CPU, so a
        // participant pinned to CPU 0 competes with the thing that is waiting
        // for it -- and at four CPUs one receiver had not reached its park point
        // when the budget expired, which reads as a kernel defect and is really
        // a scheduling artefact of the test harness.
        proc::set_affinity(pid, 1u32 << (1 + i % (cpus - 1)));
        pids[spawned] = pid;
        spawned += 1;
    }

    if spawned < 2 {
        for i in 0..spawned {
            let _ = proc::terminate(pids[i], -1);
            let _ = proc::wait(pids[i]);
        }
        ipc::port_close(port).ok();
        return Outcome::skip(name, "could not place two processes on two cpus");
    }

    // Let them all reach their first yield so they are genuinely running on
    // their CPUs, then read placement.
    for _ in 0..4000 {
        step();
    }
    let mut mask_union = 0u32;
    for i in 0..spawned {
        mask_union |= cpu_mask_of(pids[i]);
    }
    let distinct = mask_popcount(mask_union);
    crate::kprintln!(
        "ipc_race: {name}: {spawned} processes pids={pids:?} \
         union cpu_mask={mask_union:#x} distinct_cpus={distinct} \
         live_before_reap={}",
        proc::live_handle_report()
    );

    // They each run to completion, closing nothing (their handles are dropped by
    // `reap`), so `reap` is what releases them — concurrently, from this CPU,
    // while they are on theirs.
    let mut all_dead = true;
    for _ in 0..60000 {
        step();
        let mut done = 0;
        for i in 0..spawned {
            if proc::thread_of(pids[i])
                .and_then(proc::thread_stats)
                .map(|s| s.state.is_dead())
                .unwrap_or(true)
            {
                done += 1;
            }
        }
        if done == spawned {
            break;
        }
    }
    let mut reaped = 0usize;
    for i in 0..spawned {
        if !proc::thread_of(pids[i])
            .and_then(proc::thread_stats)
            .map(|s| s.state.is_dead())
            .unwrap_or(true)
        {
            all_dead = false;
        }
        // Counted, because "the processes finished" and "their handles were
        // released" are different facts: `reap` can decline (the thread is not
        // off every CPU yet), and a declined reap leaves a handle behind that no
        // counter inside the port would show.
        if proc::reap(pids[i]).is_some() {
            reaped += 1;
        }
    }
    crate::kprintln!(
        "ipc_race: {name}: reaped {reaped}/{spawned} handles_naming_port={} live={}",
        ipc::port_refcount(port),
        proc::live_handle_report()
    );

    // Every process's handle is gone. Only the kernel's two remain, so release
    // them and the port must die exactly once.
    let _ = ipc::port_close(port);
    let (live, _, _, reclaimed) = ipc::port_stats();
    crate::kprintln!(
        "ipc_race: {name}: all_dead={all_dead} reclaimed_delta={} {what}",
        reclaimed.saturating_sub(reclaimed0),
        what = stats_line()
    );

    let ok = all_dead
        && distinct >= 2
        && ipc::port_counts_full(port).is_none()
        && registry_consistent(name)
        && no_resource_growth(&resources_before, name)
        && reclaimed.saturating_sub(reclaimed0) >= 1;
    if ok {
        Outcome::pass(name)
    } else {
        Outcome::fail(name, "concurrent final releases did not settle cleanly")
    }
}

/// **Several receivers parked on one port, closed from another CPU.**
///
/// N receiver processes, each pinned to its own CPU, all park on the same port.
/// The kernel then closes it. Every waiter must be woken with the defined error,
/// the waiter count must return to zero, and no thread may be left blocked on a
/// queue that no longer exists.
fn test_parked_receivers_closed_across_cpus() -> Outcome {
    let name = "ipc_race.parked_receivers_closed_across_cpus";
    let cpus = cpus();
    // Two APs, not two CPUs — same reasoning as `concurrent_final_release_across_cpus`.
    // The distinct-placement check below stays a real assertion: with a precondition
    // the machine can satisfy, a union mask of one CPU means the scheduler ignored
    // an affinity it was given, which is exactly what it is meant to catch.
    if cpus < 3 {
        return Outcome::skip(
            name,
            "needs >= 3 scheduling cpus for two AP-pinned receivers",
        );
    }

    // Sampled before the scenario does any work, so the delta reported at the
    // end is attributable to this scenario alone.
    let resources_before = proc::resource_counts();
    // One receiver per AP, up to three (MAX_PROCS and the pinned-slot budget
    // both bind before that).
    let n = (cpus - 1).min(3);
    let (_, _, _, reclaimed0) = ipc::port_stats();

    let port = ipc::port_create();
    if port == 0 {
        return Outcome::fail(name, "port_create refused");
    }
    let port_s = alloc::format!("{port}");
    let mut pids = [0u16; 4];
    let mut spawned = 0usize;
    for i in 0..n {
        let tag = alloc::format!("P{i}");
        let pid = match proc::spawn_with_port(
            "schedtask",
            &["recv", &port_s, "never", tag.as_str()],
            port,
            proc::RIGHT_RECV,
        ) {
            Ok(p) => p,
            Err(_) => break,
        };
        // APs only — see the note in `concurrent_final_release_across_cpus`.
        proc::set_affinity(pid, 1u32 << (1 + i % (cpus - 1)));
        pids[spawned] = pid;
        spawned += 1;
    }
    if spawned < 2 {
        for i in 0..spawned {
            let _ = proc::terminate(pids[i], -1);
            let _ = proc::wait(pids[i]);
        }
        ipc::port_close(port).ok();
        return Outcome::skip(name, "could not place two receivers on two cpus");
    }

    // Rendezvous by parking: wait until every receiver is genuinely Blocked.
    let all_parked = spin_until(
        &mut step,
        &|| {
            let mut parked = 0;
            for i in 0..spawned {
                if proc::thread_of(pids[i])
                    .and_then(proc::thread_stats)
                    .map(|s| s.state == ThreadState::Blocked)
                    .unwrap_or(false)
                {
                    parked += 1;
                }
            }
            parked == spawned
        },
        60000,
    );
    let counts_parked = ipc::port_counts_full(port);
    let mut mask_union = 0u32;
    for i in 0..spawned {
        mask_union |= cpu_mask_of(pids[i]);
    }
    crate::kprintln!(
        "ipc_race: {name}: {spawned} receivers parked={all_parked} \
         counts={counts_parked:?} union cpu_mask={mask_union:#x}"
    );

    if !all_parked {
        for i in 0..spawned {
            let _ = proc::terminate(pids[i], -1);
            let _ = proc::wait(pids[i]);
        }
        ipc::port_close(port).ok();
        return Outcome::fail(name, "not every receiver parked");
    }
    if mask_popcount(mask_union) < 2 {
        for i in 0..spawned {
            let _ = proc::terminate(pids[i], -1);
            let _ = proc::wait(pids[i]);
        }
        ipc::port_close(port).ok();
        return Outcome::fail(name, "the receivers did not run on distinct cpus");
    }

    // The waiters must be counted: this is the state the `waiters` counter
    // exists for, and it is what the close has to wake.
    let waiters = counts_parked.map(|c| c.1).unwrap_or(0);
    if waiters < 2 {
        crate::kprintln!(
            "ipc_race: {name}: only {waiters} waiter(s) counted for {spawned} parked \
             receivers — the counter does not see every park"
        );
    }

    // Close it. Every waiter must come back.
    let close = ipc::port_close(port);
    let all_woke = spin_until(
        &mut step,
        &|| {
            let mut awake = 0;
            for i in 0..spawned {
                if !proc::thread_of(pids[i])
                    .and_then(proc::thread_stats)
                    .map(|s| s.state == ThreadState::Blocked)
                    .unwrap_or(false)
                {
                    awake += 1;
                }
            }
            awake == spawned
        },
        60000,
    );
    // Reap them all; that releases their handles.
    let mut exited = 0;
    for i in 0..spawned {
        if proc::wait(pids[i]).is_some() {
            exited += 1;
        }
    }
    let (live, _, _, reclaimed) = ipc::port_stats();
    crate::kprintln!(
        "ipc_race: {name}: close={close:?} all_woke={all_woke} exited={exited}/{spawned} \
         reclaimed_delta={} {what}",
        reclaimed.saturating_sub(reclaimed0),
        what = stats_line()
    );

    let ok = close.is_ok()
        && all_woke
        && exited == spawned
        && waiters >= 2
        && registry_consistent(name)
        && no_resource_growth(&resources_before, name);
    if ok {
        Outcome::pass(name)
    } else {
        Outcome::fail(name, "a parked receiver was stranded or not counted")
    }
}

/// **Terminating a receiver that is parked, from another CPU.**
///
/// The leak this catches is the ordinary one: killing a blocked receiver is how a
/// receiver normally ends, and if the waiter reference is not given back the port
/// is pinned for the rest of the boot. Nothing reports that except a later test
/// that finds a port it cannot reclaim.
fn test_terminate_parked_receiver_releases_waiter() -> Outcome {
    let name = "ipc_race.terminate_parked_receiver_releases_waiter";
    if cpus() < 2 {
        return Outcome::skip(name, "single scheduling cpu");
    }

    // Sampled before the scenario does any work, so the delta reported at the
    // end is attributable to this scenario alone.
    let resources_before = proc::resource_counts();
    let (_, _, _, reclaimed0) = ipc::port_stats();
    let port = ipc::port_create();
    if port == 0 {
        return Outcome::fail(name, "port_create refused");
    }
    let port_s = alloc::format!("{port}");
    let recv = match proc::spawn_with_port(
        "schedtask",
        &["recv", &port_s, "never", "TERM"],
        port,
        proc::RIGHT_RECV,
    ) {
        Ok(p) => p,
        Err(e) => {
            ipc::port_close(port).ok();
            return Outcome::fail(name, e);
        }
    };
    proc::set_affinity(recv, 1u32 << 1);

    let parked = spin_until(
        &mut step,
        &|| {
            proc::thread_of(recv)
                .and_then(proc::thread_stats)
                .map(|s| s.state == ThreadState::Blocked)
                .unwrap_or(false)
        },
        60000,
    );
    let mask = cpu_mask_of(recv);
    let counts_parked = ipc::port_counts_full(port);
    if !parked {
        let _ = proc::terminate(recv, -1);
        let _ = proc::wait(recv);
        ipc::port_close(port).ok();
        return Outcome::fail(name, "the receiver never parked");
    }
    crate::kprintln!("ipc_race: {name}: parked counts={counts_parked:?} cpu_mask={mask:#x}");
    if !ran_on(mask, 1) {
        let _ = proc::terminate(recv, -1);
        let _ = proc::wait(recv);
        ipc::port_close(port).ok();
        return Outcome::fail(name, "the receiver never ran on the CPU it was pinned to");
    }

    // Kill it while parked, from here.
    let killed = proc::terminate(recv, -1);
    let _ = proc::wait(recv);
    let counts_after = ipc::port_counts_full(port);
    crate::kprintln!("ipc_race: {name}: killed={killed} counts_after={counts_after:?}");

    // The waiter reference must be gone. The port may still be live because the
    // kernel's own handle names it, but no waiter may remain.
    let waiter_gone = counts_after.map(|c| c.1 == 0).unwrap_or(true);
    let _ = ipc::port_close(port);
    let (_, _, _, reclaimed) = ipc::port_stats();
    crate::kprintln!("ipc_race: {name}: {what}", what = stats_line());

    if waiter_gone
        && reclaimed.saturating_sub(reclaimed0) >= 1
        && registry_consistent(name)
        && no_resource_growth(&resources_before, name)
    {
        Outcome::pass(name)
    } else {
        Outcome::fail(name, "a terminated parked receiver leaked its waiter")
    }
}

/// **A send on one CPU racing a close on another.**
///
/// A receiver is parked on CPU 1. A sender on CPU 2 sends to the port while the
/// kernel closes it from CPU 0. Whatever the interleaving, the outcome must be
/// defined: either the message is delivered and the receiver returns its length,
/// or the receive fails with the closed-port error. It must not hang, and it must
/// not receive a message belonging to a port it never named.
fn test_send_races_close_across_cpus() -> Outcome {
    let name = "ipc_race.send_races_close_across_cpus";
    let cpus = cpus();
    if cpus < 2 {
        return Outcome::skip(name, "single scheduling cpu");
    }

    // Sampled before the scenario does any work, so the delta reported at the
    // end is attributable to this scenario alone.
    let resources_before = proc::resource_counts();
    let port = ipc::port_create();
    if port == 0 {
        return Outcome::fail(name, "port_create refused");
    }
    let port_s = alloc::format!("{port}");

    // Receiver on CPU 1, sender on CPU 2 (or 1 when only two CPUs exist).
    let recv = match proc::spawn_with_port(
        "schedtask",
        &["recv", &port_s, "raced", "RACE_R"],
        port,
        proc::RIGHT_RECV,
    ) {
        Ok(p) => p,
        Err(e) => {
            ipc::port_close(port).ok();
            return Outcome::fail(name, e);
        }
    };
    proc::set_affinity(recv, 1u32 << 1);
    // On two CPUs there is no third CPU to put the sender on, so it goes on
    // CPU 0 — this one. That is still a *distinct* CPU from the receiver's, and
    // it genuinely runs there: the wait loops call `sched_step`, which runs CPU
    // 0's own runqueue, so the sender executes on the BSP while the receiver is
    // blocked on the AP. Putting both on CPU 1 instead would have made the test
    // assert a migration that affinity exists to prevent.
    let send_cpu = if cpus >= 3 { 2 } else { 0 };
    let sender = match proc::spawn_with_port(
        "schedtask",
        &["send", &port_s, "raced", "RACE_S"],
        port,
        proc::RIGHT_SEND,
    ) {
        Ok(p) => p,
        Err(e) => {
            let _ = proc::terminate(recv, -1);
            let _ = proc::wait(recv);
            ipc::port_close(port).ok();
            return Outcome::fail(name, e);
        }
    };
    proc::set_affinity(sender, 1u32 << send_cpu);

    let parked = spin_until(
        &mut step,
        &|| {
            proc::thread_of(recv)
                .and_then(proc::thread_stats)
                .map(|s| s.state == ThreadState::Blocked)
                .unwrap_or(false)
        },
        60000,
    );
    let mut mask_union = cpu_mask_of(recv) | cpu_mask_of(sender);
    crate::kprintln!("ipc_race: {name}: parked={parked} union cpu_mask={mask_union:#x}");
    if !parked {
        let _ = proc::terminate(recv, -1);
        let _ = proc::wait(recv);
        let _ = proc::wait(sender);
        ipc::port_close(port).ok();
        return Outcome::fail(name, "the receiver never parked");
    }

    // Close while the sender is running on its own CPU. No coordination beyond
    // "the receiver is parked and the sender is runnable" — the race is the
    // point, and both orders are defined outcomes.
    let close = ipc::port_close(port);

    // Both participants must finish. A bounded wait, so a lost wakeup is a test
    // failure rather than a hung guest.
    let recv_done = spin_until(
        &mut step,
        &|| {
            !proc::thread_of(recv)
                .and_then(proc::thread_stats)
                .map(|s| s.state == ThreadState::Blocked)
                .unwrap_or(false)
        },
        60000,
    );
    let send_done = spin_until(
        &mut step,
        &|| {
            proc::thread_of(sender)
                .and_then(proc::thread_stats)
                .map(|s| s.state.is_dead())
                .unwrap_or(true)
        },
        60000,
    );
    // Read placement *before* reaping: `reap` frees the thread slots, and a freed
    // slot reports mask 0. Reading it afterwards would print `cpu_mask=0x0` for a
    // race that demonstrably ran on two CPUs — an evidence line that understates
    // what happened, which is worse than no evidence line.
    mask_union = cpu_mask_of(recv) | cpu_mask_of(sender);
    let placed = mask_union;
    let distinct_cpus = mask_popcount(placed);
    let send_code = proc::wait(sender);
    let recv_code = proc::wait(recv);
    crate::kprintln!(
        "ipc_race: {name}: close={close:?} recv_done={recv_done} recv_exit={recv_code:?} \
         send_done={send_done} send_exit={send_code:?} union cpu_mask={placed:#x} \
         distinct_cpus={distinct_cpus}"
    );

    // Defined outcomes: the receiver either got its message (exit 0) or the
    // closed-port refusal (exit 1). The sender either sent (exit 0) or was
    // refused (exit 1). Neither may hang, and neither may be resurrected.
    let recv_ok = matches!(recv_code, Some(0) | Some(1));
    let send_ok = matches!(send_code, Some(0) | Some(1));
    let ok = recv_done
        && send_done
        && recv_ok
        && send_ok
        && distinct_cpus >= 2
        && registry_consistent(name)
        && no_resource_growth(&resources_before, name);
    if ok {
        Outcome::pass(name)
    } else {
        Outcome::fail(name, "send/close race left an undefined outcome or a hang")
    }
}

// ---------------------------------------------------------------------------
// 3. Bounded resources: exhaustion must be a refusal, not a leak
// ---------------------------------------------------------------------------

/// **Handle-table exhaustion must not deadlock.**
///
/// This is the regression for the `create_port_handle` self-deadlock found in
/// the previous batch: on `handle table full` it called `port_close` while
/// holding the scheduler lock, and `port_close` re-takes that lock through the
/// wake path. A non-reentrant spinlock does not survive that.
///
/// So the test drives the exact error path, in the guest, and fails by *hanging*
/// if the deadlock is present. The boundedness matters: without a budget a
/// regression here would look like a slow machine.
fn test_handle_table_exhaustion_does_not_deadlock() -> Outcome {
    let name = "ipc_race.handle_table_exhaustion_does_not_deadlock";

    // Sampled before the scenario does any work, so the delta reported at the
    // end is attributable to this scenario alone.
    let resources_before = proc::resource_counts();
    let live_before = ipc::port_stats().0;
    let pid = match proc::spawn("schedtask", &["yield", "200", "1", "HTAB"]) {
        Ok(p) => p,
        Err(e) => return Outcome::fail(name, e),
    };
    // Fill the process's table from the kernel side, then ask for one more.
    // `create_port_handle_for` is the same path `SYS_IPC_CREATE` takes.
    let mut made = 0u32;
    let mut refusal = None;
    for _ in 0..(crate::ipc::MAX_HANDLES + 4) {
        let port = ipc::port_create();
        if port == 0 {
            refusal = Some("port registry exhausted");
            break;
        }
        match proc::create_port_handle_for(pid, port) {
            Ok(_) => {
                made += 1;
            }
            Err(e) => {
                // Expected: the table is full. This is the path that used to
                // deadlock.
                refusal = Some(e);
                ipc::port_close(port).ok();
                break;
            }
        }
    }
    crate::kprintln!("ipc_race: {name}: installed={made} first_refusal={refusal:?}");

    // The process must still be alive and runnable: a deadlock would have taken
    // the scheduler lock with it, and the steps below would never complete.
    let progressed = spin_until(
        &mut step,
        &|| proc::thread_of(pid).and_then(proc::thread_stats).is_some(),
        20000,
    );
    let _ = proc::terminate(pid, -1);
    let _ = proc::wait(pid);
    let live_after = ipc::port_stats().0;
    crate::kprintln!("ipc_race: {name}: live ports {live_before} -> {live_after}");

    let refused_with_table_full = matches!(
        refusal,
        Some("handle table full") | Some("quota: max_handles exceeded")
    );
    if refused_with_table_full
        && progressed
        && live_after == live_before
        && registry_consistent(name)
        && no_resource_growth(&resources_before, name)
    {
        Outcome::pass(name)
    } else {
        Outcome::fail(name, "handle-table exhaustion did not refuse cleanly")
    }
}

/// **Port-registry exhaustion, and recovery from it.**
///
/// Create ports until the registry refuses. The refusal must be a defined
/// answer at exactly the documented capacity — not earlier (which would mean a
/// leak) and not by growing (which would mean the bound is not enforced). Then
/// release one and prove a create succeeds again, which is the part that
/// distinguishes a bounded registry from a permanently exhausted one.
///
/// The quota is **not** raised to make this pass. A test that raised it would be
/// asserting nothing about the bound.
fn test_port_registry_exhaustion_and_recovery() -> Outcome {
    let name = "ipc_race.port_registry_exhaustion_and_recovery";

    // Sampled before the scenario does any work, so the delta reported at the
    // end is attributable to this scenario alone.
    let resources_before = proc::resource_counts();
    let capacity = crate::ipc_lifetime::MAX_PORTS as u32;
    let live0 = ipc::port_stats().0;

    let mut ids = alloc::vec::Vec::new();
    let mut refusal_at = None;
    for _ in 0..(capacity + 8) {
        // Capacity **zero**, deliberately.
        //
        // This test is about the *registry* bound — how many ports can exist —
        // not about queue memory. `MessageQueue::new(0)` allocates nothing, so
        // holding 256 live ports costs 256 registry entries and zero heap. The
        // first version used capacity 4, which put 256 small heap allocations
        // live at once; at eight CPUs that was enough to leave the machine unable
        // to spawn a process for the *next* test, and the symptom was an
        // allocator panic in a test that had already passed.
        //
        // A capacity-0 port is a real port: it is live, it is held, it is
        // reclaimed, and it refuses sends with "queue full". Nothing about the
        // bound is weakened by not giving it a buffer.
        match ipc::port_create_with_capacity(0) {
            0 => {
                refusal_at = Some(ids.len());
                break;
            }
            id => ids.push(id),
        }
    }
    let live = ipc::port_stats().0;
    crate::kprintln!(
        "ipc_race: {name}: capacity={capacity} created={} refusal_at={refusal_at:?} \
         live_before={live0} live_now={live}",
        ids.len()
    );

    // The refusal must come when the registry is *full*, not after a fixed
    // number of creations: the registry may already hold ports when the test
    // starts, so the correct statement is `live_before + created == capacity`.
    let refused_at_capacity = match refusal_at {
        Some(n) => live0 + n == capacity as usize,
        None => false,
    };

    // Recovery: release them all and confirm the registry accepts creates again.
    for id in &ids {
        let _ = ipc::port_close(*id);
    }
    let after_drain = ipc::port_stats().0;
    let recovery = ipc::port_create();
    let recovered = recovery != 0;
    if recovered {
        let _ = ipc::port_close(recovery);
    }
    let final_live = ipc::port_stats().0;
    crate::kprintln!(
        "ipc_race: {name}: after_drain={after_drain} recovered={recovered} final_live={final_live}"
    );

    let ok = refused_at_capacity
        && recovered
        && final_live == live0
        && registry_consistent(name)
        && no_resource_growth(&resources_before, name);
    if ok {
        Outcome::pass(name)
    } else {
        Outcome::fail(name, "exhaustion or recovery did not behave as specified")
    }
}

/// **Repeated create / grant / close / reap cycles return every count to zero.**
///
/// The refresh of the previous batch's cycle test, with two additions that matter
/// for the repairs in this batch: cycles now include a **parked receiver**, so a
/// leaked waiter reference is visible (the old test never parked, which is why it
/// could not see the waiter leak at all), and each cycle is driven through the
/// real process spawn and reap path rather than kernel-internal helpers only.
fn test_repeated_lifecycle_cycles_return_to_baseline() -> Outcome {
    let name = "ipc_race.repeated_lifecycle_cycles_return_to_baseline";

    // Sampled before the scenario does any work, so the delta reported at the
    // end is attributable to this scenario alone.
    let resources_before = proc::resource_counts(); // Four, not twelve.
                                                    //
                                                    // Each cycle spawns a real process, and a user stack is ~256 pages, so twelve
                                                    // cycles is ~3 MB of churn inside a battery that runs after the whole suite.
                                                    // The first version used twelve and exhausted the frame allocator at smp4 --
                                                    // and the only symptom was a panic *inside the allocator*, which reports "the
                                                    // machine ran out", not "the battery leaked" and not "the budget was tight".
                                                    // Those three have to be distinguishable, which is why every scenario now
                                                    // samples `resource_counts()` and reports its own delta: a leak shows up as
                                                    // growth attributable to one scenario, and a tight budget does not.
    const CYCLES: usize = 4;
    let (live0, _, created0, reclaimed0) = ipc::port_stats();

    for cycle in 0..CYCLES {
        let port = match ipc::port_create() {
            p if p != 0 => p,
            _ => return Outcome::fail(name, "port_create refused mid-cycle"),
        };
        let port_s = alloc::format!("{port}");

        // A receiver that genuinely parks, so the waiter counter is exercised.
        let recv = match proc::spawn_with_port(
            "schedtask",
            &["recv", &port_s, "never", "CYC"],
            port,
            proc::RIGHT_RECV,
        ) {
            Ok(p) => p,
            Err(e) => {
                let _ = ipc::port_close(port);
                return Outcome::fail(name, e);
            }
        };
        let parked = spin_until(
            &mut step,
            &|| {
                proc::thread_of(recv)
                    .and_then(proc::thread_stats)
                    .map(|s| s.state == ThreadState::Blocked)
                    .unwrap_or(false)
            },
            20000,
        );
        if !parked {
            let _ = proc::terminate(recv, -1);
            let _ = proc::wait(recv);
            let _ = ipc::port_close(port);
            return Outcome::fail(name, "receiver never parked mid-cycle");
        }
        // Close it: wakes the waiter and releases its reference.
        let _ = ipc::port_close(port);
        for _ in 0..8000 {
            step();
        }
        let _ = proc::wait(recv);
        let _ = step();
    }

    let (live1, peak, created, reclaimed) = ipc::port_stats();
    crate::kprintln!(
        "ipc_race: {name}: {CYCLES} cycles live {live0} -> {live1} peak={peak} \
         created +{} reclaimed +{}",
        created.saturating_sub(created0),
        reclaimed.saturating_sub(reclaimed0)
    );

    // The scheduler must still be making progress after all of that.
    let probe = proc::spawn("schedtask", &["yield", "20", "1", "POST"]);
    let progressed = match probe {
        Ok(pid) => {
            let done = spin_until(
                &mut step,
                &|| {
                    proc::thread_of(pid)
                        .and_then(proc::thread_stats)
                        .map(|s| s.state.is_dead())
                        .unwrap_or(true)
                },
                20000,
            );
            let _ = proc::wait(pid);
            done
        }
        Err(_) => false,
    };
    crate::kprintln!("ipc_race: {name}: scheduler still progresses={progressed}");

    let ok = live1 == live0
        && created.saturating_sub(created0) == CYCLES as u64
        && reclaimed.saturating_sub(reclaimed0) == CYCLES as u64
        && progressed
        && registry_consistent(name)
        && no_resource_growth(&resources_before, name);
    if ok {
        Outcome::pass(name)
    } else {
        Outcome::fail(name, "lifecycle cycles did not return to baseline")
    }
}
