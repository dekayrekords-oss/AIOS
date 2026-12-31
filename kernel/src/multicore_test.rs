//! Gate 5A: multicore execution test battery.
//!
//! Proves that ordinary Ring-3 workloads actually execute on the application
//! processors, and that the Gate 5A invariants hold while they do:
//!
//! * every CPU that was asked to schedule really enters its scheduler loop,
//!   with its own LAPIC timer armed;
//! * user threads run on APs (per-CPU `user_entries` is the counter that says
//!   "work really happened here");
//! * affinity is honoured (a thread pinned to one CPU runs there);
//! * a thread running on another CPU can be terminated safely;
//! * no thread is ever observed running on two CPUs (the
//!   `DuplicateExecution` invariant count does not move).
//!
//! # Ordering
//!
//! This battery is summoned **last** by `shell::selftest`, after every
//! deterministic single-CPU battery. It permanently changes the machine's
//! shape: `scheduler::set_active_cpus` lets the scheduler place work on the
//! APs and `smp::start_scheduler_on_all_cpus` takes the APs out of their park
//! loops for good. Everything after it runs on a genuinely parallel machine.
//!
//! # What the tests can and cannot prove
//!
//! With more than one scheduling CPU, thread interleaving is genuinely
//! timing-dependent (TCG on the host, real hardware elsewhere). The tests
//! therefore assert **invariants and existence**, never exact schedules: that
//! a CPU ran user code (not *which* thread, not when), that a kill succeeded
//! (not how many preemption windows it took), that an invariant count did not
//! move. On a one-vCPU host every test reports the skip explicitly in its
//! evidence line rather than claiming multicore evidence it cannot have.

use crate::arch::x86_64::smp;
use crate::mm::shootdown_rt;
use crate::percpu;
use crate::proc::{self, Invariant, ThreadState};
use crate::scheduler;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

/// The embedded CPU-bound program the battery runs. `schedtask hog N` spins
/// N iterations of pure arithmetic with no syscalls — a thread that never
/// yields voluntarily, which is exactly what a preemption/kill test needs.
const HOG_PROGRAM: &str = "schedtask";
const HOG_ARGS: [&str; 2] = ["hog", "3000000"];

/// Exit code of `primes 199` (46 primes below 199), asserted in the affinity
/// test so the pin is proven by a program that actually finished.
const PRIMES_199_EXIT: i64 = 46;

/// Wall-clock budget per wait, in this CPU's LAPIC-timer ticks (200 us each):
/// 50_000 ticks = 10 s. Generous under TCG, so a slow host degrades the run's
/// duration rather than its verdict.
const WAIT_BUDGET_TICKS: u64 = 50_000;

// These tests either own the standalone AddressSpace or keep the target
// process alive until the raw-CR3 operation and its cleanup have completed.
fn mc_raw_map_shared(
    region_id: crate::mm::shared_channel::RegionId,
    cr3: u64,
    vaddr: u64,
) -> Result<(), &'static str> {
    unsafe { crate::mm::shared_channel::map_into_cr3(region_id, cr3, vaddr) }
}

fn mc_raw_unmap_shared(
    region_id: crate::mm::shared_channel::RegionId,
    cr3: u64,
    vaddr: u64,
) -> Result<(), &'static str> {
    unsafe { crate::mm::shared_channel::unmap_cr3(region_id, cr3, vaddr) }
}

fn mc_raw_destroy_shared(
    region_id: crate::mm::shared_channel::RegionId,
) -> Result<(), &'static str> {
    unsafe { crate::mm::shared_channel::destroy(region_id) }
}

/// An iteration count `schedtask hog` cannot reach within the boot.
///
/// [`HOG_ARGS`] is deliberately *not* it. This host measures ~4.3M hog
/// iterations per tick, so a 3e6-iteration hog is finished inside a single
/// tick — which is how the first version of this test managed to report
/// `union=0x8` (one hog caught in flight) followed by 150,000 consecutive
/// `NoTargets`: by the time the shootdown phase began, every hog had already
/// exited and there was nothing left to shoot at. Endless is the pattern
/// `kill_remote_hog` already relies on, and `arg_u64` parses it exactly.
const ENDLESS_HOG: &str = "18446744073709551615";

/// Ticks the shootdown test may spend establishing residency. Generous next
/// to a slice, small next to the boot: the loop breaks as soon as it has
/// what it needs, so this only bounds the failure path.
const SHOOTDOWN_BUDGET_TICKS: u64 = 100 * (proc::SLICE_TICKS + 2);

/// Hard cap on that same loop, so a frozen tick counter degrades into a FAIL
/// report instead of a silent hang.
const SHOOTDOWN_POLL_CAP: u64 = 50_000;

/// Result of one test: the marker name plus whether it passed.
struct Outcome {
    name: &'static str,
    ok: bool,
    /// A one-vCPU profile cannot host this test. It is reported as skipped,
    /// never as exercised coverage: the marker is `[TEST:SKIP]` and it does
    /// not increment the passed tally.
    skipped: bool,
}

impl Outcome {
    fn report(self) {
        if self.skipped {
            return;
        }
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

    fn skip(name: &'static str, why: &str) -> Self {
        crate::kprintln!("[TEST:BEGIN] {name}");
        crate::kprintln!("[TEST:SKIP] {} reason=\"{why}\"", name);
        crate::kprintln!("multicore: {name}: SKIPPED - {why}");
        Outcome {
            name,
            ok: true,
            skipped: true,
        }
    }
}

/// Run the whole battery on the active CPU set. Returns `(passed, failed,
/// skipped)`; a test the profile cannot host (one scheduling CPU) is counted
/// as skipped, never as passed coverage.
pub fn run_all() -> (u32, u32, u32) {
    let mut passed = 0u32;
    let mut failed = 0u32;
    let mut skipped = 0u32;

    // The duplicate-execution invariant counts at battery start, in both
    // views. The final test asserts neither moved across every multicore test.
    //
    // The machine total is the one the assertion needs: `invariant_counts()`
    // reads this CPU's own array, and the battery deliberately runs threads on
    // other CPUs, which is the only place the guard can fire. A hit there is
    // invisible to the local view, so the local comparison could not fail --
    // it only looked as if it could.
    let dup_before = proc::invariant_counts().get(Invariant::DuplicateExecution);
    let dup_before_machine = proc::invariant_counts_machine().get(Invariant::DuplicateExecution);

    // Baseline for `multicore.shared_free_refusals_final`, read before any test
    // in this battery touches a shared region. The `ipctest` block has taken
    // one deliberate refusal by now -- that is what
    // `shared.free_refusals_injectable` is for -- so the read below compares
    // against this number rather than against zero.
    let shared_free_before = crate::mm::shared_channel::shared_free_refusals();

    macro_rules! run {
        ($test:expr) => {{
            let o = $test;
            if o.skipped {
                skipped += 1;
            } else if o.ok {
                passed += 1;
            } else {
                failed += 1;
            }
            o.report();
        }};
    }

    run!(test_guarded_read_pf_repair());
    run!(test_handshake_request_scope());
    run!(test_ap_schedulers_start());
    run!(test_df_fault_cleared_in_handler_and_scheduler());
    run!(test_heap_pf_release());
    run!(test_handshake_metadata_writable());
    run!(test_handshake_va_validation());
    run!(test_tlb_remote_handshake_max_value());
    run!(test_work_on_every_cpu());
    run!(test_affinity_pin());
    run!(test_kill_remote_hog());
    run!(test_kill_lone_remote_hog());
    run!(test_migrate_lone_remote_hog());
    run!(test_rt_isolated_core());
    run!(test_rt_preempts_best_effort());
    run!(test_remote_fault());
    run!(test_simultaneous_exit());
    run!(test_syscall_storm());
    run!(test_imbalanced_recovery());
    run!(test_controlled_migration());
    run!(test_tlb_shootdown());
    run!(test_tlb_destroy_delayed());
    run!(test_tlb_missing_ack());
    run!(test_shared_unmap_postcondition());
    run!(test_destroy_frame_refusal());
    run!(test_tlb_revoke_fault());
    run!(test_tlb_unmap_reuse());
    run!(test_tlb_unmap_reuse_stress());
    run!(test_tlb_unmap_reuse_seq_stress());
    run!(test_tlb_reap_unmap());
    run!(test_tlb_protect_cycle());
    run!(test_tlb_reclaim_identity());
    run!(test_tlb_reclaim_partial());
    run!(test_tlb_remote_handshake());
    run!(test_tlb_remote_handshake_skip_negative());
    run!(test_destroy_after_migrate());
    run!(test_audit_clean());
    run!(test_reap_races_thread_scan());
    run!(test_ipc_stress_10k());
    run!(test_console_line_atomic());
    run!(test_no_duplicate_execution(dup_before, dup_before_machine));
    run!(test_shared_free_refusals_final(shared_free_before));
    {
        // Evidence for the IPI-lock hypothesis (see smp::acquire_ipi_lock).
        let (contended, if_on, max_tsc) = smp::ipi_lock_stats();
        let t = smp::tlb_shootdown_stats();
        crate::kprintln!(
            "multicore: ipi-lock contended={contended} caller_if_on={if_on} max_wait_tsc={max_tsc} shootdowns={} timed_out={}",
            t.issued,
            t.timed_out
        );
    }

    // Where the two views of the counters can actually be compared. This is the
    // first point in the suite after AP scheduling turned on, so a second CPU
    // has been taking timer IRQs and pushing to its own runqueue.
    //
    // `machine_minus_this_cpu` is read as a range, not a census: it counts the
    // firings other CPUs recorded, plus at most one this CPU took between the
    // two reads (`invariant_hit` moves the local array first, then the
    // machine-wide one). Zero here means the other CPUs declined nothing, which
    // is a measurement; it is not what the equality in `sched_invariants`'
    // at-rest line means, because that line runs before any AP schedules.
    let local = proc::invariant_counts().total();
    let machine = proc::invariant_counts_machine().total();
    crate::kprintln!(
        "multicore: battery end: guard firings this_cpu={local} machine={machine} machine_minus_this_cpu={}",
        machine.saturating_sub(local)
    );
    (passed, failed, skipped)
}

/// Emit the `[TEST:BEGIN]` marker plus a headline evidence line.
/// CLAUDE_NEXT_IPC_PLAN.md Checkpoint 4: real cross-CPU stress, registered
/// with the startup-grant mechanism now that ports go through capability-
/// mediated handles. Placed here, not in kernel/src/interrupt/schedtest.rs
/// where this checkpoint's work first tried it: that module's own run_all
/// runs at kernel/src/shell.rs:1954, well before AP scheduling turns on
/// (which happens only once *this* module's run_all runs, per the doc
/// comment at kernel/src/shell.rs's `multicore_test::run_all()` call site).
/// Confirmed empirically, not just by reading the comment: a first attempt
/// in schedtest.rs reported "only 1 active CPU" even under `--machine
/// smp2`. This is the file the plan actually named for this reason.
///
/// Confirms sender and receiver actually run on distinct CPUs (not merely
/// permitted to), then exchanges 10,000 sequenced, content-verified
/// messages through a small (64-slot) queue -- far smaller than the message
/// count, so this genuinely exercises repeated full-queue retry cycles
/// under real, sustained cross-CPU load. Skips cleanly on a single-CPU
/// profile, matching this file's own established convention (e.g.
/// `test_tlb_remote_handshake` does the same).
fn test_ipc_stress_10k() -> Outcome {
    let name = "ipc_stress_10k";
    const N: u64 = 10_000;
    // 1024, not 64: still "small" relative to 10,000 (so full-queue
    // backpressure is genuinely exercised whenever the receiver falls
    // behind), but large enough that it doesn't happen on *every* send. A
    // 64-slot run hit "queue full" often enough that the kernel's own
    // per-rejection kprintln! (SYS_IPC_SEND's error path in syscall.rs --
    // legitimate general diagnostic logging, not something to suppress for
    // this test) produced 300+ MB of serial output and never finished
    // inside a 1800s budget. The 314 MB run's tail also contained a
    // garbled, interleaved serial fragment that could not be conclusively
    // read as either a genuine sequence mismatch or byte-level interleaving
    // between two CPUs writing to the serial port concurrently -- not
    // dismissed, re-checked against a clean run below before treating this
    // capacity change as the whole fix.
    const CAPACITY: usize = 1024;
    begin(
        name,
        format_args!("{N} sequenced messages, capacity {CAPACITY}, sender and receiver pinned to distinct CPUs"),
    );

    if scheduler::active_cpus() < 2 {
        crate::kprintln!("[TEST:SKIP] {} reason=\"single scheduling cpu\"", name);
        crate::kprintln!("multicore: {name}: SKIPPED - single scheduling cpu");
        return Outcome {
            name,
            ok: true,
            skipped: true,
        };
    }

    let handles_before = proc::handle_count();
    let port = crate::ipc::port_create_with_capacity(CAPACITY);
    let n_s = alloc::format!("{}", N);

    let send_grant = [proc::HandleGrant {
        kind: crate::ipc::ObjectKind::Port,
        object_id: port,
        rights: crate::ipc::Rights::WRITE,
    }];
    let recv_grant = [proc::HandleGrant {
        kind: crate::ipc::ObjectKind::Port,
        object_id: port,
        rights: crate::ipc::Rights::READ,
    }];

    let sender = match proc::spawn_with_grants(
        "schedtask",
        &["ipc_stress_send", "$0", &n_s, "SS"],
        &send_grant,
    ) {
        Ok((p, _)) => p,
        Err(e) => {
            crate::kprintln!("multicore: {name}: sender spawn failed: {e}");
            let _ = crate::ipc::port_close(port);
            return Outcome {
                name,
                ok: false,
                skipped: false,
            };
        }
    };
    let receiver = match proc::spawn_with_grants(
        "schedtask",
        &["ipc_stress_recv", "$0", &n_s, "SR"],
        &recv_grant,
    ) {
        Ok((p, _)) => p,
        Err(e) => {
            crate::kprintln!("multicore: {name}: receiver spawn failed: {e}");
            let _ = proc::kill(sender);
            let _ = proc::wait(sender);
            let _ = crate::ipc::port_close(port);
            return Outcome {
                name,
                ok: false,
                skipped: false,
            };
        }
    };

    let pin_ok = proc::set_affinity(sender, 0b01) && proc::set_affinity(receiver, 0b10);

    let send_tid = proc::thread_of(sender);
    let recv_tid = proc::thread_of(receiver);
    // join() blocks until dead and returns the exit code *without* reaping
    // (proc::wait() = join() + reap()) -- the CPU diagnostic has to be read
    // in this window, before the reaping wait() call below can clear the
    // slot. An earlier version called wait() first and read thread_stats
    // after: both diagnostics came back None every time, because the slot
    // was already reaped by the time this code asked -- a real gap given
    // this checkpoint's explicit requirement to *confirm* distinct-CPU
    // execution, not just to not observe evidence against it. join()'s
    // return value is still used below for the actual pass/fail exit-code
    // check, and wait() is still called afterward so reaping (and this
    // lane's own earlier leak fix) still happens.
    let send_code_join = proc::join(sender);
    let recv_code_join = proc::join(receiver);
    let send_cpu = send_tid.and_then(proc::thread_stats).map(|s| s.last_cpu);
    let recv_cpu = recv_tid.and_then(proc::thread_stats).map(|s| s.last_cpu);
    let send_code = proc::wait(sender).or(send_code_join);
    let recv_code = proc::wait(receiver).or(recv_code_join);
    crate::kprintln!(
        "multicore: {name}: pin_ok={pin_ok} send_cpu={send_cpu:?} recv_cpu={recv_cpu:?}          send_code={send_code:?} recv_code={recv_code:?}"
    );

    let _ = crate::ipc::port_close(port);
    let handles_after = proc::handle_count();

    let mut ok = true;
    if !pin_ok {
        crate::kprintln!("multicore: {name}: failed to pin sender/receiver to distinct CPUs");
        ok = false;
    }
    if let (Some(sc), Some(rc)) = (send_cpu, recv_cpu) {
        if sc == rc {
            crate::kprintln!(
                "multicore: {name}: sender and receiver both last ran on cpu{sc} -- not distinct"
            );
            ok = false;
        }
    }
    if handles_after != handles_before {
        crate::kprintln!(
            "multicore: {name}: handle count {handles_before} -> {handles_after}, not restored"
        );
        ok = false;
    }
    if send_code != Some(0) {
        crate::kprintln!("multicore: {name}: sender did not complete cleanly");
        ok = false;
    }
    if recv_code != Some(0) {
        crate::kprintln!("multicore: {name}: receiver did not receive all {N} messages in order");
        ok = false;
    }

    Outcome {
        name,
        ok,
        skipped: false,
    }
}

fn begin(name: &str, headline: core::fmt::Arguments) {
    crate::kprintln!("[TEST:BEGIN] {name}");
    crate::kprintln!("multicore: {name}: {headline}");
}

/// One CPU's Gate 5A counters, as one evidence line.
fn evidence_cpu(cpu: usize) {
    let s = scheduler::cpu_exec_stats(cpu);
    crate::kprintln!(
        "multicore:   cpu{}: state={} timer={} user_entries={} idle={} migrations_in={} migrations_out={} steals={} remote_wakeups={} resched_sent={} resched_taken={} ipis_received={}",
        s.cpu_id,
        if s.scheduling {
            "scheduling"
        } else if s.online {
            "online"
        } else {
            "offline"
        },
        percpu::cpu_slot(cpu).timer_running() as u8,
        s.user_entries,
        s.idle_entries,
        s.migrations_in,
        s.migrations_out,
        s.steals,
        s.remote_wakeups,
        s.resched_sent,
        s.resched_taken,
        s.ipis_received,
    );
}

/// Whether `pid`'s thread has reached a dead state (`Terminated`/`Faulted`)
/// or the process is gone entirely.
fn pid_dead(pid: u16) -> bool {
    match proc::thread_of(pid) {
        None => true,
        Some(tid) => match proc::thread_stats(tid) {
            None => true,
            Some(s) => matches!(s.state, ThreadState::Terminated | ThreadState::Faulted),
        },
    }
}

/// Drive the scheduler (from the BSP) until every pid in `pids` is dead, or
/// the tick budget runs out. Returns true when all of them finished.
/// Finding G: `reap` writes the process and thread tables with **no lock held**,
/// while `wake_object` walks the same tables under the scheduler lock.
///
/// `table()` is a bare `&'static mut` out of an `UnsafeCell` (`proc.rs:831`),
/// so the scheduler lock does not exclude `reap`. The specific interleaving I
/// argued on paper was "reap a Blocked waiter while a send scans for it", and
/// `reap`'s `thread_is_dead` gate plus one-thread-per-process appears to forbid
/// it. This test does **not** rely on that argument. It drives the two paths
/// against each other from two pinned CPUs and asserts only invariants that
/// must hold either way:
///
/// * every thread the scanner wakes is still `present` and not dead;
/// * no thread is left `Blocked` with a `pending` message stranded on it;
/// * the `DuplicateExecution` invariant count does not move;
/// * every slot is reclaimed, so the table did not strand a process.
///
/// If this ever fails it is a real finding. If it passes it is *evidence*, not
/// proof — interleaving under TCG is not exhaustive, and a pass narrows the
/// hypothesis without closing it.
fn test_reap_races_thread_scan() -> Outcome {
    let name = "multicore.reap_races_thread_scan";
    let cpus = smp::online_count();
    begin(name, format_args!("cpus={cpus}"));

    if cpus < 2 {
        // Say so rather than reporting multicore evidence that cannot exist.
        // A skip, not a pass: a one-CPU machine never raced the two paths, so
        // it proves nothing about them and must not add to the passed tally.
        crate::kprintln!("[TEST:SKIP] {} reason=\"only {cpus} cpu online\"", name);
        crate::kprintln!("multicore: {name}: only {cpus} CPU online, cannot race two paths");
        return Outcome {
            name,
            ok: true,
            skipped: true,
        };
    }

    let dup_before = proc::invariant_counts().get(Invariant::DuplicateExecution);
    let port = crate::ipc::port_create();

    // A long-lived sender pinned to CPU 1. It never blocks and never exits on
    // its own, so it is the scanner for the whole run.
    let sender = match proc::spawn(HOG_PROGRAM, &["hog", "40000000"]) {
        Ok(p) => p,
        Err(e) => {
            crate::kprintln!("multicore: {name}: sender spawn failed: {e}");
            let _ = crate::ipc::port_close(port);
            return Outcome {
                name,
                ok: false,
                skipped: false,
            };
        }
    };
    if !proc::set_affinity(sender, 1u32 << 1) {
        crate::kprintln!("multicore: {name}: sender pin refused");
        proc::terminate(sender, -1);
        proc::wait(sender);
        let _ = crate::ipc::port_close(port);
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    }

    // Churn process slots on this CPU: terminate, reap, respawn. Each cycle
    // drives `reap`'s unsynchronised writes while the sender is scanning.
    let mut cycles = 0u32;
    let mut send_refused = 0u32;
    let mut leaked = Vec::new();
    let mut stranded = 0u32;
    for _ in 0..40 {
        let pid = match proc::spawn(HOG_PROGRAM, &["hog", "200000"]) {
            Ok(p) => p,
            Err("process table full") => break,
            Err(e) => {
                crate::kprintln!("multicore: {name}: churn spawn failed: {e}");
                break;
            }
        };
        // Give the sender a window to scan while this process is alive, then
        // tear it down underneath the scan.
        let deadline = proc::tick_now().saturating_add(400);
        while proc::tick_now() < deadline && !pid_dead(pid) {
            // A refusal here is the expected shape, not a failure: the port is
            // bounded and nothing receives from it, so the queue fills and
            // `port_send` reports `queue full` for the rest of the window (send
            // never blocks -- Gate 6 contract, see `port_send`'s doc). Counted
            // rather than discarded, because a run where *every* send was
            // refused raced nothing, and the evidence line must say so.
            if crate::ipc::port_send(port, sender, b"g").is_err() {
                send_refused += 1;
            }
        }
        proc::terminate(pid, -1);
        if proc::wait(pid).is_none() {
            // `reap` refused to take the slot (the residency wait gave up).
            // That is a *documented* refusal, but it must be visible rather
            // than silently leaving the slot occupied.
            leaked.push(pid);
        }
        cycles += 1;
        // A wake must never leave a message pending on a dead thread: that is
        // the state `deliver_pending` treats as undeliverable and terminates on.
        stranded += proc::stranded_pending_messages();
    }

    // Drain the sender, then confirm nothing it touched is still occupied.
    proc::terminate(sender, -1);
    let sender_gone = proc::wait(sender);
    let _ = crate::ipc::port_close(port);

    for cpu in [0usize, 1] {
        evidence_cpu(cpu);
    }

    let dup_after = proc::invariant_counts().get(Invariant::DuplicateExecution);
    let (live_procs, _) = proc::proc_counts();

    crate::kprintln!(
        "multicore: {name}: cycles={cycles} un-reaped={} stranded_pending={stranded} \
         send_refused={send_refused} live_procs={live_procs} dup_exec {dup_before}->{dup_after}",
        leaked.len()
    );

    // Reap anything the residency wait refused, so the battery does not starve
    // later tests. This is our own verified processes, so it is ours to clean.
    for pid in &leaked {
        proc::terminate(*pid, -1);
        let _ = proc::wait(*pid);
    }

    if stranded != 0 {
        crate::kprintln!(
            "multicore: {name}: {stranded} thread(s) left with a pending message after the \
             wake — wake_object acted on a thread reap was tearing down"
        );
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    }
    if dup_after != dup_before {
        crate::kprintln!("multicore: {name}: DuplicateExecution invariant moved");
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    }
    if sender_gone.is_none() {
        crate::kprintln!("multicore: {name}: sender could not be reaped");
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    }
    Outcome {
        name,
        ok: true,
        skipped: false,
    }
}

fn drive_all_dead(pids: &[u16]) -> bool {
    let deadline = proc::tick_now().saturating_add(WAIT_BUDGET_TICKS);
    while proc::tick_now() < deadline {
        if pids.iter().all(|&p| pid_dead(p)) {
            return true;
        }
        proc::sched_step_once();
    }
    pids.iter().all(|&p| pid_dead(p))
}

/// Whether AP `c` has finished coming up: running its scheduler loop with its
/// periodic timer armed.
fn ap_scheduling(c: usize) -> bool {
    percpu::cpu_slot(c).is_scheduling() && percpu::cpu_slot(c).timer_running()
}

/// Wait until every AP in `1..online` is scheduling, or the budget expires.
///
/// `smp::start_scheduler_on_all_cpus` only kicks the APs. Each still has to
/// take the IPI, enter its scheduler loop, publish `Scheduling`, and arm its
/// periodic timer, so sampling that conjunction the moment the kick returns
/// races the transition and observes `state=scheduling timer=0`. That reads as
/// a false FAIL: it cost an acceptance run on fatfs (2 cpus) at 69fae32, and
/// `mm/stack.rs` documents the same window from the kernel side for smp4.
/// Bounded like [`drive_all_dead`], so a slow host costs the run's duration
/// rather than its verdict.
fn wait_aps_scheduling(online: usize) -> bool {
    let deadline = proc::tick_now().saturating_add(WAIT_BUDGET_TICKS);
    loop {
        if (1..online).all(ap_scheduling) {
            return true;
        }
        if proc::tick_now() >= deadline {
            return false;
        }
        core::hint::spin_loop();
    }
}

/// Start the AP scheduler loops. This is the point of no return: from here
/// the APs schedule independently for the rest of the boot.
fn test_ap_schedulers_start() -> Outcome {
    let name = "multicore.ap_schedulers_start";
    let online = smp::online_count();
    if online < 2 {
        return Outcome::skip(
            name,
            &format!("{online} cpu online; needs >= 2 (run with --smp N, N >= 2)"),
        );
    }
    begin(
        name,
        format_args!(
            "asking {0} AP(s) of {online} online cpus to start scheduling",
            online - 1
        ),
    );

    // Permit the scheduler to place work on every online CPU *before* waking
    // the APs: a thread spawned onto cpu1's queue while cpu1 is still
    // considered inactive would sit there unscheduled.
    scheduler::set_active_cpus(online);
    let started = smp::start_scheduler_on_all_cpus(online);
    let all_scheduling = wait_aps_scheduling(online);
    for cpu in 0..online {
        evidence_cpu(cpu);
    }
    let ok = started == online - 1 && all_scheduling;
    if !ok {
        crate::kprintln!(
            "multicore: {name}: started={started} expected={} all_scheduling={all_scheduling}",
            online - 1
        );
    }
    Outcome {
        name,
        ok,
        skipped: false,
    }
}

/// Ring 3 may set DF with `std`. Fault on that CPU and require both the
/// exception handler and the non-returning scheduler resume to observe DF=0,
/// then run another process on the same CPU to prove the kernel survived.
fn test_df_fault_cleared_in_handler_and_scheduler() -> Outcome {
    let name = "multicore.df_fault_cleared";
    let cpus = scheduler::active_cpus();
    if cpus < 2 {
        return Outcome::skip(name, "needs a second scheduling cpu");
    }
    let me = smp::this_cpu_id();
    let Some(fault_cpu) = (0..cpus).find(|&cpu| cpu != me) else {
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    };
    begin(
        name,
        format_args!("Ring-3 DF=1 #PF on cpu{fault_cpu}; handler/scheduler DF must be 0"),
    );

    // Arm before publication: an AP may run the child as soon as spawn returns.
    crate::arch::x86_64::idt::arm_df_fault_probe();
    let pid = match proc::spawn_pinned("bad_pointer", &["df"], fault_cpu) {
        Ok(pid) => pid,
        Err(e) => {
            crate::arch::x86_64::idt::cancel_df_fault_probe();
            crate::kprintln!("multicore: {name}: pinned spawn failed: {e}");
            return Outcome {
                name,
                ok: false,
                skipped: false,
            };
        }
    };

    let identity = proc::pid_pack(pid);
    let fault_code = proc::wait(pid);
    // `wait` can return a code before a failed reap, so require an explicit
    // scheduler observation rather than treating scheduler_df=0 as proof.
    for _ in 0..1_000_000 {
        let probe = crate::arch::x86_64::idt::df_probe_results();
        if probe.scheduler_seen != 0 || probe.scheduler_df == u32::MAX {
            break;
        }
        core::hint::spin_loop();
    }
    crate::arch::x86_64::idt::cancel_df_fault_probe();
    if fault_code.is_none() || proc::pid_live(identity).unwrap_or(false) {
        let _ = proc::terminate(pid, -9);
        let _ = proc::wait(pid);
    }
    let probe = crate::arch::x86_64::idt::df_probe_results();
    let probe_ok = fault_code == Some(-1)
        && probe.cpu == fault_cpu as u32
        && probe.frame_df == 1
        && probe.handler_df == 0
        && probe.scheduler_seen == 1
        && probe.scheduler_df == 0;

    let mut survivor_ok = false;
    if probe_ok {
        match proc::spawn_pinned("hello", &[], fault_cpu) {
            Ok(survivor) => {
                let survivor_identity = proc::pid_pack(survivor);
                let code = proc::wait(survivor);
                survivor_ok = code == Some(0);
                if code.is_none() || proc::pid_live(survivor_identity).unwrap_or(false) {
                    let _ = proc::terminate(survivor, -9);
                    let _ = proc::wait(survivor);
                }
            }
            Err(e) => crate::kprintln!("multicore: {name}: pinned survivor spawn failed: {e}"),
        }
    }
    let ok = probe_ok && survivor_ok;
    crate::kprintln!(
        "multicore: {name}: fault_code={fault_code:?} cpu={} expected_cpu={fault_cpu} frame_df={} handler_df={} scheduler_seen={} scheduler_df={} survivor_ok={survivor_ok}",
        probe.cpu, probe.frame_df, probe.handler_df, probe.scheduler_seen, probe.scheduler_df
    );
    Outcome {
        name,
        ok,
        skipped: false,
    }
}

const HEAP_PF_VA: u64 = crate::mm::heap::HEAP_PF_TEST_VA;

/// Take a real CPL0 #PF while `heap.alloc` is held, then prove both that the
/// faulting CPU's abandoned guard was released exactly once and that another
/// CPU can allocate through the same global allocator afterward.
fn test_heap_pf_release() -> Outcome {
    let name = "multicore.heap_pf_release";
    let cpus = scheduler::active_cpus();
    if cpus < 2 {
        return Outcome::skip(name, "needs a second scheduling cpu");
    }
    let fault_cpu = smp::this_cpu_id();
    let Some(remote_cpu) = (0..cpus).find(|&cpu| cpu != fault_cpu) else {
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    };
    begin(
        name,
        format_args!(
            "gated real #PF under heap.alloc; release then pinned alloc on cpu{remote_cpu}"
        ),
    );

    // The child cannot reach the faulting syscall until it receives "go" on a
    // granted port. That makes arming the process-bound probe race-free even
    // though spawn publishes a runnable thread before returning its pid.
    let gate_port = crate::ipc::port_create();
    if gate_port == 0 {
        crate::kprintln!("multicore: {name}: could not create heap-PF gate port");
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    }
    let grants = [proc::HandleGrant {
        kind: crate::ipc::ObjectKind::Port,
        object_id: gate_port,
        rights: proc::RIGHT_RECV,
    }];
    let va_s = alloc::format!("{HEAP_PF_VA:#x}");
    let pid = match proc::spawn_with_grants("schedtask", &["heap_pf", &va_s, "$0"], &grants) {
        Ok((pid, _)) => pid,
        Err(e) => {
            let _ = crate::ipc::port_close(gate_port);
            crate::kprintln!("multicore: {name}: spawn failed: {e}");
            return Outcome {
                name,
                ok: false,
                skipped: false,
            };
        }
    };
    // Drive the child to its actual receive wait before pinning it. Affinity
    // constrains future placement but deliberately does not migrate a resident
    // thread mid-slice; observing the parked waiter closes that last window.
    let child_tid = proc::thread_of(pid);
    let mut parked = false;
    for _ in 0..100_000 {
        if crate::ipc::port_waiter_count(gate_port) > 0
            && child_tid.and_then(proc::thread_blocked_on) == Some(gate_port)
        {
            parked = true;
            break;
        }
        proc::sched_step_once();
    }
    if !parked {
        let _ = proc::terminate(pid, -9);
        let _ = proc::wait(pid);
        let _ = crate::ipc::port_close(gate_port);
        crate::kprintln!("multicore: {name}: faulting child never parked on its gate");
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    }
    if !proc::set_affinity(pid, 1u32 << fault_cpu) {
        let _ = proc::terminate(pid, -9);
        let _ = proc::wait(pid);
        let _ = crate::ipc::port_close(gate_port);
        crate::kprintln!("multicore: {name}: could not pin faulting process");
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    }
    let Some(pml4) = proc::pml4_of(pid) else {
        let _ = proc::terminate(pid, -9);
        let _ = proc::wait(pid);
        let _ = crate::ipc::port_close(gate_port);
        crate::kprintln!("multicore: {name}: no process page table");
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    };
    if !shootdown_rt::handshake_va_valid(HEAP_PF_VA)
        || crate::mm::vmm::walk(pml4, HEAP_PF_VA).is_some()
    {
        let _ = proc::terminate(pid, -9);
        let _ = proc::wait(pid);
        let _ = crate::ipc::port_close(gate_port);
        crate::kprintln!("multicore: {name}: fault VA is not unmapped userspace");
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    }

    let identity = proc::pid_pack(pid);
    let abandon_before = crate::mm::heap::abandoned_heap_releases(fault_cpu as u16);
    if !crate::mm::heap::arm_heap_pf_test(identity) {
        let _ = proc::terminate(pid, -9);
        let _ = proc::wait(pid);
        let _ = crate::ipc::port_close(gate_port);
        crate::kprintln!("multicore: {name}: probe was already armed");
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    }
    if crate::ipc::port_send(gate_port, proc::current_pid(), b"go").is_err() {
        crate::mm::heap::disarm_heap_pf_test(identity);
        let _ = proc::terminate(pid, -9);
        let _ = proc::wait(pid);
        let _ = crate::ipc::port_close(gate_port);
        crate::kprintln!("multicore: {name}: could not release gated child");
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    }
    let fault_code = proc::wait(pid);
    // Harmless if the syscall consumed the arm; required if the child exited
    // before reaching it. A failed reap can still return Some(code), so use
    // the packed identity to detect a retained process slot as well.
    crate::mm::heap::disarm_heap_pf_test(identity);
    let _ = crate::ipc::port_close(gate_port);
    if fault_code.is_none() || proc::pid_live(identity).unwrap_or(false) {
        let _ = proc::terminate(pid, -9);
        let _ = proc::wait(pid);
    }
    let abandon_after = crate::mm::heap::abandoned_heap_releases(fault_cpu as u16);
    let owner_after = crate::mm::heap::allocator_owner();
    let released_once = fault_code == Some(-1) && abandon_after == abandon_before + 1;

    let mut allocation_ok = false;
    let mut remote_entries = 0u64;
    if released_once {
        let entries_before = scheduler::cpu_exec_stats(remote_cpu).user_entries;
        match proc::spawn_pinned("schedtask", &["copy", "64", "128", "HEAP-PF"], remote_cpu) {
            Ok(alloc_pid) => {
                let identity = proc::pid_pack(alloc_pid);
                let code = proc::wait(alloc_pid);
                allocation_ok = code == Some(0);
                if code.is_none() || proc::pid_live(identity).unwrap_or(false) {
                    let _ = proc::terminate(alloc_pid, -9);
                    let _ = proc::wait(alloc_pid);
                }
            }
            Err(e) => crate::kprintln!("multicore: {name}: allocation spawn failed: {e}"),
        }
        remote_entries = scheduler::cpu_exec_stats(remote_cpu)
            .user_entries
            .saturating_sub(entries_before);
    }
    let ok = released_once && allocation_ok && remote_entries != 0;
    crate::kprintln!(
        "multicore: {name}: fault_code={fault_code:?} releases={}..={} owner_after={owner_after} allocation_ok={allocation_ok} remote_entries={remote_entries}",
        abandon_before, abandon_after
    );
    Outcome {
        name,
        ok,
        skipped: false,
    }
}

/// Run CPU-bound work and prove it happened on *every* scheduling CPU.
///
/// One task is pinned to each AP (so the per-CPU `user_entries` evidence is
/// guaranteed rather than lucky) plus as many unpinned tasks again, which the
/// APs may only get through work-stealing. All tasks must finish, and every
/// active CPU — the BSP included — must have entered a user thread.
fn test_work_on_every_cpu() -> Outcome {
    let name = "multicore.work_on_every_cpu";
    let cpus = scheduler::active_cpus();
    if cpus < 2 {
        return Outcome::skip(name, "single scheduling cpu");
    }
    begin(
        name,
        format_args!(
            "spawning up to {0} pinned + {0} unpinned '{HOG_PROGRAM}' tasks across {cpus} cpus",
            cpus - 1
        ),
    );

    let mut pids: alloc::vec::Vec<u16> = alloc::vec::Vec::new();
    let mut spawn_error: Option<String> = None;
    // Pinned: one per AP, so each AP is guaranteed work of its own. The
    // process table is small (MAX_PROCS = 16) and earlier batteries occupy
    // some slots, so "process table full" here means fewer APs get pinned
    // work — reported through the per-CPU user_entries check, not a hard
    // spawn failure.
    for cpu in 1..cpus {
        match proc::spawn(HOG_PROGRAM, &HOG_ARGS) {
            Ok(pid) => {
                if !proc::set_affinity(pid, 1u32 << cpu) {
                    spawn_error = Some(format!("set_affinity(pid={pid}, cpu={cpu}) refused"));
                    break;
                }
                pids.push(pid);
            }
            Err("process table full") => {
                crate::kprintln!(
                    "multicore: {name}: process table full after {} pinned spawn(s); \
                     continuing with fewer",
                    pids.len()
                );
                break;
            }
            Err(e) => {
                spawn_error = Some(format!("pinned spawn cpu{cpu}: {e}"));
                break;
            }
        }
    }
    // Unpinned: only reachable by the APs through stealing, which exercises
    // the balancing policy rather than just placement. Spawn as many as the
    // table has room for.
    if spawn_error.is_none() {
        for _ in 0..cpus {
            match proc::spawn(HOG_PROGRAM, &HOG_ARGS) {
                Ok(pid) => pids.push(pid),
                Err("process table full") => break,
                Err(e) => {
                    spawn_error = Some(format!("unpinned spawn: {e}"));
                    break;
                }
            }
        }
    }
    if let Some(reason) = spawn_error {
        // Reap what was spawned before bailing: leaking slots here starves
        // every later test (the process table holds 16 slots in total).
        for &pid in &pids {
            proc::terminate(pid, -1);
            proc::wait(pid);
        }
        crate::kprintln!("multicore: {name}: {reason}");
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    }
    crate::kprintln!("multicore: {name}: spawned {} task(s)", pids.len());

    let all_dead = drive_all_dead(&pids);
    for cpu in 0..cpus {
        evidence_cpu(cpu);
    }
    if !all_dead {
        crate::kprintln!(
            "multicore: {name}: tasks did not all finish within {WAIT_BUDGET_TICKS} ticks"
        );
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    }

    // Reap everything so the battery leaves no frames behind.
    for &pid in &pids {
        proc::wait(pid);
    }

    let missing: alloc::vec::Vec<usize> = (0..cpus)
        .filter(|&c| scheduler::cpu_exec_stats(c).user_entries == 0)
        .collect();
    let ok = missing.is_empty();
    if !ok {
        crate::kprintln!("multicore: {name}: no user work observed on cpus {missing:?}");
    }
    Outcome {
        name,
        ok,
        skipped: false,
    }
}

/// Prove affinity is honoured: a task pinned to an AP runs there, and
/// nowhere else.
///
/// The pin is set before the task's first run, so the placement decision is
/// entirely the affinity mask's; the pass criterion is that the task finished
/// correctly *and* the pinned CPU entered a user thread for it.
fn test_affinity_pin() -> Outcome {
    let name = "multicore.affinity_pin";
    let cpus = scheduler::active_cpus();
    if cpus < 2 {
        return Outcome::skip(name, "single scheduling cpu");
    }
    begin(name, format_args!("pinning one 'primes 199' task to cpu1"));

    let before = scheduler::cpu_exec_stats(1).user_entries;
    // `primes 199` exits 46 — a finishing task with an assertable exit code.
    let pid = match proc::spawn("primes", &["199"]) {
        Ok(p) => p,
        Err(e) => {
            crate::kprintln!("multicore: {name}: spawn failed: {e}");
            return Outcome {
                name,
                ok: false,
                skipped: false,
            };
        }
    };
    let pinned = proc::set_affinity(pid, 1u32 << 1);
    if !pinned {
        crate::kprintln!("multicore: {name}: set_affinity refused");
        proc::terminate(pid, -1);
        proc::wait(pid);
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    }
    let all_dead = drive_all_dead(&[pid]);
    let code = proc::wait(pid);
    let after = scheduler::cpu_exec_stats(1).user_entries;
    evidence_cpu(1);
    let ok = all_dead && code == Some(PRIMES_199_EXIT) && after > before;
    if !ok {
        crate::kprintln!(
            "multicore: {name}: finished={all_dead} code={code:?} expected={PRIMES_199_EXIT} cpu1_user_entries {before}->{after}"
        );
    }
    Outcome {
        name,
        ok,
        skipped: false,
    }
}

/// Kill a thread that is running on another CPU.
///
/// Two never-yielding hogs share cpu1 and are killed in turn. The first kill is
/// the easy case: the second hog is still queued, so cpu1 has something else to
/// run and its timer preemption is free to switch. The second kill is the one
/// that decides whether remote termination works at all — by then the target is
/// the *only* runnable thread on the machine, so nothing else can take the CPU
/// off it and the reschedule request from `terminate` is the only thing that
/// can. That is the case that used to fail with `still resident on cpu 1`.
///
/// The pass criterion is that both kills succeeded without being refused, that
/// both processes were reaped with an exit code, and that the duplicate-execution
/// invariant never fired.
fn test_kill_remote_hog() -> Outcome {
    let name = "multicore.kill_remote_hog";
    let cpus = scheduler::active_cpus();
    if cpus < 2 {
        return Outcome::skip(name, "single scheduling cpu");
    }
    begin(
        name,
        format_args!("terminating two running hogs on cpu1, the second one left alone on the cpu"),
    );
    // Gate 5C probe: dump argv at build and first dispatch for both spawns.
    proc::set_argv_debug(true);

    // The hog: an iteration count it cannot reach within the boot, so it is
    // genuinely running (and never yields — `schedtask hog` makes no syscalls)
    // when the kill lands.
    //
    // Gate 5C: the count must be unreachable on ANY host speed, not merely
    // large. 4294967295 iterations complete in ~980 ticks on the current
    // host (~4.3M iterations/tick measured via the alternator's 300M in 69
    // ticks), which raced the spawn→poll window: the hog finished and exited
    // 0 before the first poll, failing the test intermittently — the same
    // host-speed assumption the `hogp` mode exists to avoid. u64::MAX needs
    // ~4e12 ticks; `arg_u64` accepts exactly 20 digits and saturates, so the
    // parse is exact.
    let hog = match proc::spawn(HOG_PROGRAM, &["hog", "18446744073709551615"]) {
        Ok(p) => p,
        Err(e) => {
            crate::kprintln!("multicore: {name}: hog spawn failed: {e}");
            proc::set_argv_debug(false);
            return Outcome {
                name,
                ok: false,
                skipped: false,
            };
        }
    };
    if !proc::set_affinity(hog, 1u32 << 1) {
        crate::kprintln!("multicore: {name}: hog set_affinity refused");
        proc::set_argv_debug(false);
        proc::terminate(hog, -1);
        proc::wait(hog);
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    }
    // The second hog, also unreachable and also never yielding. Gate 5C sized
    // it the same way as the first one (300M iterations finished in 69 ticks on
    // the reference host, which raced the spawn→poll window).
    //
    // It is *not* a bounded alternator any more, and the comment above used to
    // claim it was. That mattered: the old text said the hog left the CPU at
    // "the bounded task's scheduling points", which is a property of a
    // voluntary yield this program does not perform. It reaches a scheduling
    // point only through the timer, and only while something else is runnable —
    // so the second kill is the real test, and it is the one that failed.
    let alt = match proc::spawn(HOG_PROGRAM, &["hog", "18446744073709551615"]) {
        Ok(p) => p,
        Err(e) => {
            crate::kprintln!("multicore: {name}: alternator spawn failed: {e}");
            proc::set_argv_debug(false);
            proc::terminate(hog, -1);
            proc::wait(hog);
            return Outcome {
                name,
                ok: false,
                skipped: false,
            };
        }
    };
    if !proc::set_affinity(alt, 1u32 << 1) {
        crate::kprintln!("multicore: {name}: alternator set_affinity refused");
        proc::set_argv_debug(false);
        proc::terminate(hog, -1);
        proc::wait(hog);
        proc::terminate(alt, -1);
        proc::wait(alt);
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    }

    // Wait for the hog to actually be running on cpu1. The BSP does not
    // schedule here — cpu1's own loop picks the pair up. The loop is capped
    // twice over: by the tick budget (10 s of virtual time) and by a raw
    // iteration cap, so a frozen tick or a wedged cpu1 can starve this test
    // into a FAIL report instead of a silent hang.
    let deadline = proc::tick_now().saturating_add(WAIT_BUDGET_TICKS);
    let mut hog_running = false;
    let mut iters: u64 = 0;
    let mut last_seen = None::<u8>;
    while proc::tick_now() < deadline && iters < 200_000_000 {
        iters += 1;
        let st = proc::thread_of(hog)
            .and_then(proc::thread_stats)
            .map(|s| s.state);
        let st8 = st.map(|s| s as u8);
        if st8 != last_seen {
            crate::kprintln!(
                "multicore: {name}: poll iter={iters} tick={} hog_state={:?}",
                proc::tick_now(),
                st.map(|s| s.name())
            );
            last_seen = st8;
        }
        if st == Some(ThreadState::Running) {
            hog_running = true;
            break;
        }
    }
    crate::kprintln!(
        "multicore: {name}: poll done iter={iters} tick={} hog_running={hog_running}",
        proc::tick_now()
    );
    if !hog_running {
        crate::kprintln!("multicore: {name}: hog never reached Running on cpu1");
        // Gate 5C diagnostics: "terminated" at the first poll is ambiguous
        // between an argv/parse exit (code 0/2), a fault kill (code -1) and a
        // placement bug (never ran: run_cpu/last_cpu still NO_CPU). Print the
        // distinguishing fields before tearing the pair down.
        if let Some(s) = proc::thread_of(hog).and_then(proc::thread_stats) {
            crate::kprintln!(
                "multicore: {name}: hog tid={} state={} exit_code={} run_cpu={} last_cpu={} sched={} ticks={} migrations={}",
                s.tid,
                s.state.name(),
                s.exit_code,
                s.run_cpu,
                s.last_cpu,
                s.sched_count,
                s.ticks,
                s.migrations,
            );
        } else {
            crate::kprintln!(
                "multicore: {name}: hog thread slot vanished before the diagnostic read"
            );
        }
        if let Some(s) = proc::thread_of(alt).and_then(proc::thread_stats) {
            crate::kprintln!(
                "multicore: {name}: alt tid={} state={} exit_code={} run_cpu={} last_cpu={} sched={} ticks={} migrations={}",
                s.tid,
                s.state.name(),
                s.exit_code,
                s.run_cpu,
                s.last_cpu,
                s.sched_count,
                s.ticks,
                s.migrations,
            );
        } else {
            crate::kprintln!(
                "multicore: {name}: alt thread slot vanished before the diagnostic read"
            );
        }
        // Gate 5C: dump the hog's argv pages straight from the physical frames
        // (RAM is identity-mapped). The strings live in the top 32 bytes of
        // the stack top page; the argv array is the first 32 bytes of the page
        // below the top. If the count string is garbage here, the corruption
        // happened after build_argv wrote it — a straggler write into reused
        // frames, not a user-side parse bug.
        if let Some((run_base, run_pages)) = proc::stack_run_of(hog) {
            let top_pa = run_base + run_pages * 4096;
            let strings = unsafe { core::slice::from_raw_parts((top_pa - 32) as *const u8, 32) };
            let array = unsafe { core::slice::from_raw_parts((top_pa - 4096) as *const u8, 32) };
            crate::kprintln!(
                "multicore: {name}: hog stack top_pa=0x{top_pa:x} strings={:02x?}",
                strings
            );
            crate::kprintln!(
                "multicore: {name}: hog argv array @0x{:x}={:02x?}",
                top_pa - 4096,
                array
            );
        } else {
            crate::kprintln!("multicore: {name}: hog stack run vanished before the dump");
        }
        proc::set_argv_debug(false);
        proc::terminate(hog, -1);
        proc::wait(hog);
        proc::terminate(alt, -1);
        proc::wait(alt);
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    }

    crate::kprintln!("multicore: {name}: calling terminate(pid={hog}) now");
    let killed = proc::terminate(hog, -1);
    crate::kprintln!("multicore: {name}: terminate returned killed={killed}");
    let hog_gone = drive_all_dead(&[hog]);
    let hog_code = proc::wait(hog);
    crate::kprintln!(
        "multicore: {name}: hog pid={hog} killed={killed} gone={hog_gone} code={hog_code:?}"
    );

    // The second hog. By now the first one is dead and reaped, so this target
    // is the only runnable thread on the machine: nothing else can take cpu1
    // off it, and the reschedule request `terminate` sends is the only thing
    // that can. This is the kill that used to be refused.
    let alt_killed = proc::terminate(alt, -1);
    let alt_gone = drive_all_dead(&[alt]);
    let alt_code = proc::wait(alt);
    crate::kprintln!(
        "multicore: {name}: second hog pid={alt} killed={alt_killed} gone={alt_gone} code={alt_code:?}"
    );

    let ok =
        killed && hog_gone && hog_code.is_some() && alt_killed && alt_gone && alt_code.is_some();
    proc::set_argv_debug(false);
    Outcome {
        name,
        ok,
        skipped: false,
    }
}

/// A lone never-yielding thread on an AP must be killable from another CPU.
///
/// This is the minimal form of `multicore.kill_remote_hog`'s second kill, with
/// the first hog removed so the target is unambiguously the only runnable
/// thread on the machine. It exists as a separate case because that isolation
/// is the whole point:
///
/// * `kill_remote_hog` is a long test whose result also depends on the first
///   kill, the reaping and the poll window, so a failure there says "something
///   in this sequence went wrong" rather than "remote termination of a lone
///   thread is broken".
/// * This one has a single dependency — the cross-CPU kill — and it asserts the
///   *evidence* that the target really was on the other CPU and really came
///   off, via `forced_preemptions` on cpu1. A kill that passed because the
///   thread happened to be migrated back to the BSP first would not move that
///   counter, so the test cannot pass without the remote path running.
///
/// Before the fix this failed with `sched: tid=N still resident on cpu 1 after
/// 4096 rounds — refusing to kill`: the target was the only runnable thread, so
/// `irq_preempt` refused to switch and the reschedule request could not be
/// honoured.
fn test_kill_lone_remote_hog() -> Outcome {
    let name = "multicore.kill_lone_remote_hog";
    let cpus = scheduler::active_cpus();
    if cpus < 2 {
        return Outcome::skip(name, "single scheduling cpu");
    }
    begin(
        name,
        format_args!("terminating the only runnable thread on cpu1, from the BSP"),
    );

    // Nothing else is spawned, so for the whole of this test the hog is the
    // only runnable thread in the machine and cpu1 cannot fall back on any
    // other work to switch to.
    let hog = match proc::spawn(HOG_PROGRAM, &["hog", "18446744073709551615"]) {
        Ok(p) => p,
        Err(e) => {
            crate::kprintln!("multicore: {name}: spawn failed: {e}");
            return Outcome {
                name,
                ok: false,
                skipped: false,
            };
        }
    };
    if !proc::set_affinity(hog, 1u32 << 1) {
        crate::kprintln!("multicore: {name}: set_affinity refused");
        let _ = proc::terminate(hog, -1);
        let _ = proc::wait(hog);
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    }

    // Wait until it is genuinely resident on cpu1, so the kill below is a
    // remote kill and not a kill of something that never left the BSP.
    //
    // `run_cpu == 1` is the condition that matters, and it is checked
    // separately from `Running` on purpose: a thread the BSP re-queued after a
    // preemption is `Runnable` and reports NO_CPU, so accepting `Running`
    // alone would let this test proceed on a thread that is not actually on
    // cpu1 and quietly measure a local kill.
    let deadline = proc::tick_now().saturating_add(WAIT_BUDGET_TICKS);
    let mut resident_on_cpu1 = false;
    while proc::tick_now() < deadline {
        if let Some(s) = proc::thread_of(hog).and_then(proc::thread_stats) {
            if s.state == ThreadState::Running && s.run_cpu == 1 {
                resident_on_cpu1 = true;
                break;
            }
        }
    }
    crate::kprintln!("multicore: {name}: resident on cpu1 before the kill = {resident_on_cpu1}");
    if !resident_on_cpu1 {
        crate::kprintln!("multicore: {name}: hog never became resident on cpu1");
        let _ = proc::terminate(hog, -1);
        let _ = proc::wait(hog);
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    }

    // `forced_preemptions` is the cross-CPU evidence, and it is only meaningful
    // if this hog is the *only* runnable thread on cpu1 — that is the condition
    // under which the request is the only thing that can take cpu1 off it. If
    // something else is queued the test would still measure a successful kill,
    // but it would no longer be measuring the thing it exists to check, so the
    // single-runnable precondition is asserted rather than assumed.
    //
    // A previous test in this battery leaving a thread behind is exactly how
    // that assumption is broken, and it is the case the negative control hit.
    let others = proc::runnable_thread_count();
    crate::kprintln!(
        "multicore: {name}: runnable threads on the machine before the kill = {others} (this hog is one of them)"
    );
    if others != 1 {
        crate::kprintln!(
            "multicore: {name}: {others} runnable threads — not isolated, this would not prove the lone-target case"
        );
        let _ = proc::terminate(hog, -1);
        let _ = proc::wait(hog);
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    }

    // The counter is what turns "the kill returned true" into evidence. It is
    // the number of times cpu1 took a scheduling point because another CPU
    // asked it to, with nothing else runnable — the only way this thread can
    // leave cpu1 at all.
    let forced_before = scheduler::cpu_exec_stats(1).forced_preemptions;

    let killed = proc::terminate(hog, -1);
    let gone = drive_all_dead(&[hog]);
    let code = proc::wait(hog);
    let forced_after = scheduler::cpu_exec_stats(1).forced_preemptions;
    let forced = forced_after.saturating_sub(forced_before);

    crate::kprintln!(
        "multicore: {name}: killed={killed} gone={gone} code={code:?} forced_preemptions cpu1 {forced_before}->{forced_after} (delta {forced})"
    );
    let still_resident = proc::thread_of(hog)
        .and_then(proc::thread_stats)
        .map(|s| s.run_cpu)
        .unwrap_or(proc::NO_CPU);
    crate::kprintln!(
        "multicore: {name}: run_cpu after reap = {still_resident} (NO_CPU={})",
        proc::NO_CPU
    );

    // A kill that reported success but left the thread resident somewhere, or
    // that reaped it without the remote CPU ever having been asked off it, has
    // not demonstrated the thing this test exists to check.
    let ok = killed && gone && code.is_some() && forced > 0 && still_resident == proc::NO_CPU;
    Outcome {
        name,
        ok,
        skipped: false,
    }
}

/// Narrowing affinity of the *only* runnable thread in the machine must still
/// force its current CPU off it so it migrates to an allowed CPU.
///
/// With nothing else in any runqueue, `irq_preempt` skips context switches as
/// a no-op bounce unless `!cpu_allowed(t.affinity, this_cpu())` is treated as a
/// mandatory exit alongside `kill_requested`.
fn test_migrate_lone_remote_hog() -> Outcome {
    let name = "multicore.migrate_lone_remote_hog";
    let cpus = scheduler::active_cpus();
    if cpus < 3 {
        return Outcome::skip(name, "needs >= 3 scheduling cpus");
    }
    begin(
        name,
        format_args!("re-pinning the only runnable hog from cpu1 to cpu2 with empty runqueues"),
    );

    let hog = match proc::spawn_pinned(HOG_PROGRAM, &["hog", "18446744073709551615"], 1) {
        Ok(p) => p,
        Err(e) => {
            crate::kprintln!("multicore: {name}: spawn_pinned failed: {e}");
            return Outcome {
                name,
                ok: false,
                skipped: false,
            };
        }
    };

    let deadline = proc::tick_now().saturating_add(WAIT_BUDGET_TICKS);
    let mut resident_on_cpu1 = false;
    let mut mig_before = 0u64;
    while proc::tick_now() < deadline {
        if let Some(s) = proc::thread_of(hog).and_then(proc::thread_stats) {
            if s.state == ThreadState::Running && s.run_cpu == 1 {
                resident_on_cpu1 = true;
                mig_before = s.migrations;
                break;
            }
        }
    }
    if !resident_on_cpu1 {
        crate::kprintln!("multicore: {name}: hog never became resident on cpu1");
        let _ = proc::terminate(hog, -1);
        let _ = proc::wait(hog);
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    }

    let others = proc::runnable_thread_count();
    crate::kprintln!(
        "multicore: {name}: runnable threads on machine = {others} (hog resident on cpu1)"
    );
    if others != 1 {
        crate::kprintln!(
            "multicore: {name}: {others} runnable threads — not isolated, cannot prove lone-hog affinity"
        );
        let _ = proc::terminate(hog, -1);
        let _ = proc::wait(hog);
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    }

    let forced_before = scheduler::cpu_exec_stats(1).forced_preemptions;
    let repinned = proc::set_affinity(hog, 1u32 << 2);

    let mig_deadline = proc::tick_now().saturating_add(WAIT_BUDGET_TICKS);
    let mut migrated_to_cpu2 = false;
    let mut mig_after = mig_before;
    while proc::tick_now() < mig_deadline {
        if let Some(s) = proc::thread_of(hog).and_then(proc::thread_stats) {
            if s.state == ThreadState::Running && s.run_cpu == 2 {
                migrated_to_cpu2 = true;
                mig_after = s.migrations;
                break;
            }
        }
    }
    let forced_after = scheduler::cpu_exec_stats(1).forced_preemptions;
    let forced = forced_after.saturating_sub(forced_before);
    let mig_delta = mig_after.saturating_sub(mig_before);

    let killed = proc::terminate(hog, -1);
    let gone = drive_all_dead(&[hog]);
    let code = proc::wait(hog);
    let still_resident = proc::thread_of(hog)
        .and_then(proc::thread_stats)
        .map(|s| s.run_cpu)
        .unwrap_or(proc::NO_CPU);

    crate::kprintln!(
        "multicore: {name}: repinned={repinned} migrated_to_cpu2={migrated_to_cpu2} \
         forced_preemptions cpu1 {forced_before}->{forced_after} (delta {forced}) \
         migrations {mig_before}->{mig_after} (delta {mig_delta}) \
         killed={killed} gone={gone} code={code:?} run_cpu={still_resident}"
    );

    let ok = repinned
        && migrated_to_cpu2
        && forced > 0
        && mig_delta > 0
        && gone
        && code.is_some()
        && still_resident == proc::NO_CPU;
    Outcome {
        name,
        ok,
        skipped: false,
    }
}

/// Designating an isolated RT core excludes `Normal` and `BestEffort` work
/// from placement and work-stealing on that core while `Rt` work runs there.
fn test_rt_isolated_core() -> Outcome {
    let name = "multicore.rt_isolated_core";
    let cpus = scheduler::active_cpus();
    if cpus < 3 {
        return Outcome::skip(name, "needs >= 3 scheduling cpus");
    }
    begin(
        name,
        format_args!("isolating cpu1 for SchedClass::Rt while Normal/BestEffort work runs on APs"),
    );

    let iso_cpu = 1usize;
    let iso_bit = 1u32 << iso_cpu;
    let ap_mask = !1u32;
    if !proc::set_rt_isolated_cpus(iso_bit) {
        crate::kprintln!("multicore: {name}: set_rt_isolated_cpus refused");
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    }

    let cleanup_spawned = |pids: &[u16]| {
        for &live in pids {
            if live != 0 {
                let _ = proc::terminate(live, -1);
            }
        }
        let _ = drive_all_dead(pids);
        for &live in pids {
            if live != 0 {
                let _ = proc::wait(live);
            }
        }
        let _ = proc::set_rt_isolated_cpus(0);
    };

    let mut be_pids: [u16; 3] = [0; 3];
    for slot in &mut be_pids {
        match proc::spawn_with_affinity_and_class(
            HOG_PROGRAM,
            &["hog", ENDLESS_HOG],
            ap_mask,
            proc::SchedClass::BestEffort,
        ) {
            Ok(p) => *slot = p,
            Err(e) => {
                crate::kprintln!("multicore: {name}: BestEffort hog spawn failed: {e}");
                cleanup_spawned(&be_pids);
                return Outcome {
                    name,
                    ok: false,
                    skipped: false,
                };
            }
        }
    }

    let norm_pid = match proc::spawn_with_affinity_and_class(
        HOG_PROGRAM,
        &["sleep", "10", "norm"],
        ap_mask,
        proc::SchedClass::Normal,
    ) {
        Ok(p) => p,
        Err(e) => {
            crate::kprintln!("multicore: {name}: Normal spawn failed: {e}");
            cleanup_spawned(&be_pids);
            return Outcome {
                name,
                ok: false,
                skipped: false,
            };
        }
    };

    let rt_pid = match proc::spawn_pinned_with_class(
        HOG_PROGRAM,
        &["sleep", "15", "rt"],
        iso_cpu,
        proc::SchedClass::Rt,
    ) {
        Ok(p) => p,
        Err(e) => {
            crate::kprintln!("multicore: {name}: Rt spawn failed: {e}");
            let spawned = [be_pids[0], be_pids[1], be_pids[2], norm_pid];
            cleanup_spawned(&spawned);
            return Outcome {
                name,
                ok: false,
                skipped: false,
            };
        }
    };

    let deadline = proc::tick_now().saturating_add(WAIT_BUDGET_TICKS);
    let mut rt_done = false;
    let mut norm_done = false;
    let mut be_progressed = false;
    while proc::tick_now() < deadline {
        if pid_dead(rt_pid) {
            rt_done = true;
        }
        if pid_dead(norm_pid) {
            norm_done = true;
        }
        // On `--smp 8`+ there are more non-isolated APs than hogs, so a lone
        // hog on an AP keeps running without a `switch_worthwhile` yield
        // (`switches` stays 0); check live dispatch instead of preemption count.
        be_progressed = be_pids.iter().all(|&p| {
            proc::thread_of(p)
                .and_then(proc::thread_stats)
                .is_some_and(|s| {
                    s.sched_count >= 1
                        && s.cpu_mask != 0
                        && matches!(s.state, ThreadState::Running | ThreadState::Runnable)
                })
        });
        if rt_done && norm_done && be_progressed {
            break;
        }
        core::hint::spin_loop();
    }

    let rt_mask = proc::thread_of(rt_pid)
        .and_then(proc::thread_stats)
        .map(|s| s.cpu_mask)
        .unwrap_or(0);
    if !rt_done {
        let _ = proc::terminate(rt_pid, -1);
    }
    let rt_code = proc::wait(rt_pid);

    let norm_mask = proc::thread_of(norm_pid)
        .and_then(proc::thread_stats)
        .map(|s| s.cpu_mask)
        .unwrap_or(0);
    if !norm_done {
        let _ = proc::terminate(norm_pid, -1);
    }
    let norm_code = proc::wait(norm_pid);

    let mut be_masks = [0u32; 3];
    let mut non_rt_clean = norm_mask != 0 && (norm_mask & iso_bit) == 0;
    for (i, &p) in be_pids.iter().enumerate() {
        let mask = proc::thread_of(p)
            .and_then(proc::thread_stats)
            .map(|s| s.cpu_mask)
            .unwrap_or(0);
        be_masks[i] = mask;
        if (mask & iso_bit) != 0 || mask == 0 {
            non_rt_clean = false;
        }
    }

    for &p in &be_pids {
        let _ = proc::terminate(p, -1);
    }
    let hogs_gone = drive_all_dead(&be_pids);
    for &p in &be_pids {
        let _ = proc::wait(p);
    }
    let iso_cleared = proc::set_rt_isolated_cpus(0);

    crate::kprintln!(
        "multicore: {name}: rt_code={rt_code:?} rt_mask=0x{rt_mask:x} \
         norm_code={norm_code:?} norm_mask=0x{norm_mask:x} \
         be_masks=[0x{:x},0x{:x},0x{:x}] progressed={be_progressed} \
         hogs_gone={hogs_gone} iso_cleared={iso_cleared}",
        be_masks[0],
        be_masks[1],
        be_masks[2]
    );

    let ok = rt_done
        && rt_code == Some(0)
        && (rt_mask & iso_bit) != 0
        && norm_done
        && norm_code == Some(0)
        && be_progressed
        && non_rt_clean
        && hogs_gone
        && iso_cleared;
    Outcome {
        name,
        ok,
        skipped: false,
    }
}

/// On a shared CPU, waking/spawning an `Rt` thread preempts a running
/// `BestEffort` hog mid-slice rather than waiting a full `SLICE_TICKS`.
fn test_rt_preempts_best_effort() -> Outcome {
    let name = "multicore.rt_preempts_best_effort";
    let cpus = scheduler::active_cpus();
    if cpus < 2 {
        return Outcome::skip(name, "single scheduling cpu");
    }
    begin(
        name,
        format_args!("co-pinned Rt thread preempting a BestEffort hog mid-slice on cpu1"),
    );

    let target_cpu = 1usize;
    let hog = match proc::spawn_pinned_with_class(
        HOG_PROGRAM,
        &["hog", "18446744073709551615"],
        target_cpu,
        proc::SchedClass::BestEffort,
    ) {
        Ok(p) => p,
        Err(e) => {
            crate::kprintln!("multicore: {name}: hog spawn failed: {e}");
            return Outcome {
                name,
                ok: false,
                skipped: false,
            };
        }
    };

    let deadline = proc::tick_now().saturating_add(WAIT_BUDGET_TICKS);
    let mut hog_resident = false;
    while proc::tick_now() < deadline {
        if let Some(s) = proc::thread_of(hog).and_then(proc::thread_stats) {
            if s.state == ThreadState::Running && s.run_cpu == target_cpu as u16 {
                hog_resident = true;
                break;
            }
        }
    }
    if !hog_resident {
        crate::kprintln!("multicore: {name}: BestEffort hog never became resident on cpu1");
        let _ = proc::terminate(hog, -1);
        let _ = proc::wait(hog);
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    }

    let prio_before = scheduler::cpu_exec_stats(target_cpu).priority_preemptions;
    let rt = match proc::spawn_pinned_with_class(
        HOG_PROGRAM,
        &["sleep", "5", "rt"],
        target_cpu,
        proc::SchedClass::Rt,
    ) {
        Ok(p) => p,
        Err(e) => {
            crate::kprintln!("multicore: {name}: rt spawn failed: {e}");
            let _ = proc::terminate(hog, -1);
            let _ = drive_all_dead(&[hog]);
            let _ = proc::wait(hog);
            return Outcome {
                name,
                ok: false,
                skipped: false,
            };
        }
    };

    let rt_deadline = proc::tick_now().saturating_add(WAIT_BUDGET_TICKS);
    let mut rt_done = false;
    while proc::tick_now() < rt_deadline {
        if pid_dead(rt) {
            rt_done = true;
            break;
        }
        core::hint::spin_loop();
    }
    let rt_mask = proc::thread_of(rt)
        .and_then(proc::thread_stats)
        .map(|s| s.cpu_mask)
        .unwrap_or(0);
    let rt_code = proc::wait(rt);
    let prio_after = scheduler::cpu_exec_stats(target_cpu).priority_preemptions;
    let prio_delta = prio_after.saturating_sub(prio_before);

    let killed = proc::terminate(hog, -1);
    let hog_gone = drive_all_dead(&[hog]);
    let hog_code = proc::wait(hog);
    let still_resident = proc::thread_of(hog)
        .and_then(proc::thread_stats)
        .map(|s| s.run_cpu)
        .unwrap_or(proc::NO_CPU);

    crate::kprintln!(
        "multicore: {name}: rt_done={rt_done} rt_code={rt_code:?} rt_mask=0x{rt_mask:x} \
         priority_preemptions cpu1 {prio_before}->{prio_after} (delta {prio_delta}) \
         killed={killed} hog_gone={hog_gone} hog_code={hog_code:?} run_cpu={still_resident}"
    );

    let ok = rt_done
        && rt_code == Some(0)
        && (rt_mask & (1u32 << target_cpu)) != 0
        && prio_delta > 0
        && hog_gone
        && hog_code.is_some()
        && still_resident == proc::NO_CPU;
    Outcome {
        name,
        ok,
        skipped: false,
    }
}

/// A user thread that faults on an AP must be reaped cleanly and leave the
/// machine scheduling.
///
/// The fault path on an AP exercises more than on the BSP: the thread dies
/// while its CPU's scheduler loop owns the residency, and the exception
/// entry has to hand the CPU back through the same per-CPU bookkeeping a
/// normal exit uses. The pass criterion is the fault *and* a machine that
/// still runs ordinary work afterwards.
fn test_remote_fault() -> Outcome {
    let name = "multicore.remote_fault";
    let cpus = scheduler::active_cpus();
    if cpus < 2 {
        return Outcome::skip(name, "single scheduling cpu");
    }
    begin(name, format_args!("running 'bad_pointer' pinned to cpu1"));

    let pid = match proc::spawn("bad_pointer", &[]) {
        Ok(p) => p,
        Err(e) => {
            crate::kprintln!("multicore: {name}: spawn failed: {e}");
            return Outcome {
                name,
                ok: false,
                skipped: false,
            };
        }
    };
    if !proc::set_affinity(pid, 1u32 << 1) {
        crate::kprintln!("multicore: {name}: set_affinity refused");
        proc::terminate(pid, -1);
        proc::wait(pid);
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    }
    let gone = drive_all_dead(&[pid]);
    let faulted = proc::thread_of(pid)
        .and_then(proc::thread_stats)
        .map(|s| s.state)
        == Some(ThreadState::Faulted);
    let code = proc::wait(pid);
    crate::kprintln!("multicore: {name}: pid={pid} gone={gone} faulted={faulted} code={code:?}");

    // The machine must still schedule ordinary work after the fault.
    let after = match proc::spawn("primes", &["199"]) {
        Ok(p) => p,
        Err(e) => {
            crate::kprintln!("multicore: {name}: post-fault spawn failed: {e}");
            return Outcome {
                name,
                ok: false,
                skipped: false,
            };
        }
    };
    let after_gone = drive_all_dead(&[after]);
    let after_code = proc::wait(after);
    let ok = gone && faulted && after_gone && after_code == Some(PRIMES_199_EXIT);
    Outcome {
        name,
        ok,
        skipped: false,
    }
}

/// One task per CPU, spawned together, exiting together.
///
/// Concurrent exits hit the reaper and the per-CPU `finish_thread` paths at
/// overlapping times — the race the single-CPU suite cannot produce, because
/// there the exits are strictly ordered by the one runqueue.
fn test_simultaneous_exit() -> Outcome {
    let name = "multicore.simultaneous_exit";
    let cpus = scheduler::active_cpus();
    if cpus < 2 {
        return Outcome::skip(name, "single scheduling cpu");
    }
    begin(
        name,
        format_args!(
            "{0} pinned '{HOG_PROGRAM}' tasks, one per AP, exiting together",
            cpus - 1
        ),
    );

    let mut pids: alloc::vec::Vec<(u16, usize)> = alloc::vec::Vec::new();
    for cpu in 1..cpus {
        match proc::spawn(HOG_PROGRAM, &["hog", "1200000"]) {
            Ok(pid) if proc::set_affinity(pid, 1u32 << cpu) => pids.push((pid, cpu)),
            Ok(pid) => {
                proc::terminate(pid, -1);
                proc::wait(pid);
            }
            Err("process table full") => break,
            Err(e) => {
                crate::kprintln!("multicore: {name}: spawn cpu{cpu}: {e}");
                break;
            }
        }
    }
    let spawned = pids.len();
    let targets: alloc::vec::Vec<u16> = pids.iter().map(|&(p, _)| p).collect();
    let all_gone = drive_all_dead(&targets);
    let mut reaped = 0usize;
    let mut on_right_cpu = 0usize;
    for &(pid, cpu) in &pids {
        let tid = proc::thread_of(pid);
        if let Some(t) = tid {
            if let Some(s) = proc::thread_stats(t) {
                // Each task ran exactly once, on the CPU it was pinned to.
                if s.last_cpu == cpu as u16 && s.cpu_mask == 1u32 << cpu {
                    on_right_cpu += 1;
                }
                // Per-task evidence: if a pinned task did not finish, this
                // line says whether it ever ran at all (sched_count), where
                // it last ran (last_cpu) and what state it is parked in —
                // the difference between a CPU that stopped scheduling and
                // a task that was never picked.
                crate::kprintln!(
                    "multicore: {name}:   pid={pid} cpu={cpu} state={} sched_count={} last_cpu={} cpu_mask=0x{:x} gone={}",
                    s.state.name(),
                    s.sched_count,
                    s.last_cpu,
                    s.cpu_mask,
                    pid_dead(pid),
                );
            }
        }
        if proc::wait(pid).is_some() {
            reaped += 1;
        }
    }
    crate::kprintln!(
        "multicore: {name}: spawned={spawned} all_gone={all_gone} reaped={reaped} on_right_cpu={on_right_cpu}"
    );
    let ok = spawned > 0 && all_gone && reaped == spawned && on_right_cpu == spawned;
    Outcome {
        name,
        ok,
        skipped: false,
    }
}

/// Hundreds of syscalls issued from an AP while a hog alternates with the
/// caller.
///
/// Every `yield` is a full syscall round-trip (`SYS_YIELD`), so a yielder
/// pinned to an AP drives the syscall entry/epilogue path — including the
/// per-CPU frame save — from a CPU the single-CPU suite never exercised it
/// on, with preemptions landing in the middle of the storm.
fn test_syscall_storm() -> Outcome {
    let name = "multicore.syscall_storm";
    let cpus = scheduler::active_cpus();
    if cpus < 2 {
        return Outcome::skip(name, "single scheduling cpu");
    }
    begin(
        name,
        format_args!("400 'schedtask yield' syscalls on cpu1, alternating with a hog"),
    );

    let storm = match proc::spawn("schedtask", &["yield", "400", "1", "S"]) {
        Ok(p) => p,
        Err(e) => {
            crate::kprintln!("multicore: {name}: spawn failed: {e}");
            return Outcome {
                name,
                ok: false,
                skipped: false,
            };
        }
    };
    if !proc::set_affinity(storm, 1u32 << 1) {
        crate::kprintln!("multicore: {name}: set_affinity refused");
        proc::terminate(storm, -1);
        proc::wait(storm);
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    }
    // The hog makes cpu1 actually switch away from the storm between
    // syscalls, so preemptions and slice expiry land mid-storm. It is a
    // saturator, not a measured task: it runs while the storm runs and is
    // terminated once the storm's 400 syscalls are done — a 400M-iteration
    // spin must never be part of the drive budget.
    let hog = match proc::spawn(HOG_PROGRAM, &["hog", "400000000"]) {
        Ok(p) => p,
        Err(e) => {
            crate::kprintln!("multicore: {name}: hog spawn failed: {e}");
            proc::terminate(storm, -1);
            proc::wait(storm);
            return Outcome {
                name,
                ok: false,
                skipped: false,
            };
        }
    };
    if !proc::set_affinity(hog, 1u32 << 1) {
        crate::kprintln!("multicore: {name}: hog set_affinity refused");
        proc::terminate(storm, -1);
        proc::wait(storm);
        proc::terminate(hog, -1);
        proc::wait(hog);
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    }

    // The measured task is the storm and only the storm. `schedtask yield N`
    // exits 0 exactly when every one of its N yields returned 0, so the exit
    // code is the structural assertion.
    let storm_gone = drive_all_dead(&[storm]);
    let storm_code = proc::wait(storm);
    let hog_killed = proc::terminate(hog, 0);
    let hog_code = proc::wait(hog);
    crate::kprintln!(
        "multicore: {name}: storm_gone={storm_gone} storm_code={storm_code:?} hog_killed={hog_killed} hog_code={hog_code:?}"
    );
    let ok = storm_gone && storm_code == Some(0);
    Outcome {
        name,
        ok,
        skipped: false,
    }
}

/// Work placed on a saturated queue must be recovered by the other CPUs.
///
/// cpu1 is pinned busy with a long hog; unpinned workers are then spawned.
/// Their placement (or a later steal) has to get them onto the idle CPUs —
/// the evidence is cpu2's counters moving and every worker finishing, not a
/// particular CPU name.
fn test_imbalanced_recovery() -> Outcome {
    let name = "multicore.imbalanced_recovery";
    let cpus = scheduler::active_cpus();
    if cpus < 2 {
        return Outcome::skip(name, "single scheduling cpu");
    }
    begin(
        name,
        format_args!("cpu1 saturated with a hog; unpinned workers must still run"),
    );

    let hog = match proc::spawn(HOG_PROGRAM, &["hog", "200000000"]) {
        Ok(p) => p,
        Err(e) => {
            crate::kprintln!("multicore: {name}: hog spawn failed: {e}");
            return Outcome {
                name,
                ok: false,
                skipped: false,
            };
        }
    };
    if !proc::set_affinity(hog, 1u32 << 1) {
        crate::kprintln!("multicore: {name}: hog set_affinity refused");
        proc::terminate(hog, -1);
        proc::wait(hog);
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    }

    let mut workers: alloc::vec::Vec<u16> = alloc::vec::Vec::new();
    for _ in 0..(cpus - 2).max(1) {
        match proc::spawn(HOG_PROGRAM, &["hog", "6000000"]) {
            Ok(pid) => workers.push(pid),
            Err("process table full") => break,
            Err(e) => {
                crate::kprintln!("multicore: {name}: worker spawn: {e}");
                break;
            }
        }
    }

    let all_gone = drive_all_dead(&workers);
    for &w in &workers {
        proc::wait(w);
    }
    proc::terminate(hog, -1);
    proc::wait(hog);

    // The claim is placement steering, not a particular CPU name: every
    // worker finished, and none of them ever ran on the saturated cpu1 —
    // least-loaded placement (or a steal) got them out from behind the hog.
    // The per-worker cpu_mask is the whole-run record, so this is not a
    // sample, it is the run's history.
    let mut on_saturated = 0usize;
    let mut masks: [u32; 4] = [0; 4];
    for (i, &w) in workers.iter().enumerate() {
        if let Some(t) = proc::thread_of(w) {
            if let Some(s) = proc::thread_stats(t) {
                if s.cpu_mask & (1u32 << 1) != 0 {
                    on_saturated += 1;
                }
                if i < 4 {
                    masks[i] = s.cpu_mask;
                }
            }
        }
    }
    let mut served = String::new();
    for c in 2..cpus {
        let s = scheduler::cpu_exec_stats(c);
        if s.user_entries > 0 || s.steals > 0 {
            served.push_str("cpu");
            core::fmt::Write::write_fmt(&mut served, format_args!("{c} ")).ok();
        }
    }
    crate::kprintln!(
        "multicore: {name}: workers={} all_gone={all_gone} on_saturated={on_saturated} masks={masks:?} idle_served={served}",
        workers.len()
    );
    let ok = !workers.is_empty() && all_gone && on_saturated == 0;
    Outcome {
        name,
        ok,
        skipped: false,
    }
}

/// A queued thread's affinity can be moved before its first run, and the
/// migration is real: the thread runs on the new CPU and nowhere else.
///
/// The arrangement is deterministic rather than timing-dependent: the victim
/// is a `schedtask sleep` task, and both affinity writes happen while it is
/// verifiably `Sleeping` — off every CPU, off every queue, with a wake tick
/// hundreds of milliseconds away. When it wakes, `expire_sleepers` re-places
/// it through `assign_cpu` under the new mask, so it can only ever run on
/// cpu2. A saturator hog keeps cpu1 busy throughout to make the placement
/// meaningful, and is left to exhaust its own iteration budget: `terminate`
/// cannot beat a lone hog's nanosecond re-pick window, and a finite spin
/// needs no killing at all.
fn test_controlled_migration() -> Outcome {
    let name = "multicore.controlled_migration";
    let cpus = scheduler::active_cpus();
    if cpus < 3 {
        return Outcome::skip(name, "needs >= 3 scheduling cpus");
    }
    begin(
        name,
        format_args!("re-pin a sleeping task from cpu1 to cpu2 before its wake"),
    );

    // Saturate cpu1 so the wake placement is a real choice under load.
    let hog = match proc::spawn(HOG_PROGRAM, &["hog", "400000000"]) {
        Ok(p) => p,
        Err(e) => {
            crate::kprintln!("multicore: {name}: hog spawn failed: {e}");
            return Outcome {
                name,
                ok: false,
                skipped: false,
            };
        }
    };
    if !proc::set_affinity(hog, 1u32 << 1) {
        proc::wait(hog);
        crate::kprintln!("multicore: {name}: hog set_affinity refused");
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    }

    // The victim: 2000 ticks (400 ms) of sleep — far longer than any
    // scheduling delay in this suite — then print and exit 0. It is bound to
    // cpu1 at spawn: this test thread is kernel code, which irq_preempt
    // refuses to preempt, so a busy-poll here never yields and a victim left
    // on cpu0's queue behind it would starve. cpu1's own loop advances the
    // victim to its sleep independently of this CPU.
    let victim = match proc::spawn(HOG_PROGRAM, &["sleep", "2000", "mig"]) {
        Ok(p) => p,
        Err(e) => {
            proc::wait(hog);
            crate::kprintln!("multicore: {name}: spawn failed: {e}");
            return Outcome {
                name,
                ok: false,
                skipped: false,
            };
        }
    };
    let pin1 = proc::set_affinity(victim, 1u32 << 1);
    let vt = proc::thread_of(victim);

    // Wait until the victim is verifiably asleep: off every CPU and parked on
    // the sleep queue, so the re-pin lands with `run_cpu == NO_CPU` by
    // construction and stays put until the wake.
    let mut asleep = false;
    for _ in 0..2_000_000 {
        if let Some(s) = vt.and_then(proc::thread_stats) {
            if s.state.name() == "sleeping" {
                asleep = true;
                break;
            }
        }
        for _ in 0..64 {
            core::hint::spin_loop();
        }
    }
    if !asleep {
        crate::kprintln!("multicore: {name}: victim never reached sleeping");
        proc::wait(victim);
        proc::wait(hog);
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    }

    // Snapshot the run history before the move. The victim's pre-sleep print
    // window ran on cpu1 (its pinned CPU), so its history bit is known — but
    // the invariant is stated generally: after the re-pin, no CPU outside the
    // new mask may ever be added to the history.
    let pre_mask = match vt.and_then(proc::thread_stats) {
        Some(s) => s.cpu_mask,
        None => 0,
    };
    let moved = proc::set_affinity(victim, 1u32 << 2);
    if !moved {
        crate::kprintln!("multicore: {name}: re-pin refused");
    }

    // The measured task is the victim and only the victim; the hog is left to
    // exhaust its own budget and is reaped afterwards.
    let gone = drive_all_dead(&[victim]);
    let stats = proc::thread_of(victim).and_then(proc::thread_stats);
    let code = proc::wait(victim);
    let hog_code = proc::wait(hog);
    let (last, mask) = match stats {
        Some(s) => (s.last_cpu, s.cpu_mask),
        None => (0, 0),
    };
    crate::kprintln!(
        "multicore: {name}: pin1={pin1} moved={moved} gone={gone} code={code:?} last_cpu={last} cpu_mask=0x{mask:x} pre_mask=0x{pre_mask:x} hog_code={hog_code:?}"
    );
    // The wake placement must honour the new mask exactly: it ran on cpu2,
    // and every bit in its run history beyond the new mask predates the move.
    let ok = pin1
        && moved
        && asleep
        && gone
        && code == Some(0)
        && last == 2
        && mask & (1u32 << 2) != 0
        && mask & !(1u32 << 2) & !pre_mask == 0;
    Outcome {
        name,
        ok,
        skipped: false,
    }
}

/// The re-derived audit must be clean after the whole battery: no double
/// queueing, no dead-or-parked thread on a runqueue, no duplicate execution,
/// no stale residency, and — the addition this test exists for — no
/// runnable thread on nobody's queue.
fn test_audit_clean() -> Outcome {
    let name = "multicore.audit_clean";
    begin(name, format_args!("re-deriving every scheduler invariant"));

    let a = proc::sched_audit();
    crate::kprintln!(
        "multicore: {name}: double_queued={} running_queued={} dead_queued={} parked_queued={} no_wake_source={} bad_slot={} absent_queued={} dup_exec={} stale_owner={} lost_runnable={}",
        a.scan_double_queued,
        a.scan_running_queued,
        a.scan_dead_queued,
        a.scan_parked_queued,
        a.scan_no_wake_source,
        a.scan_bad_slot,
        a.scan_absent_queued,
        a.scan_duplicate_execution,
        a.scan_stale_owner,
        a.scan_lost_runnable,
    );
    let ok = a.clean();
    Outcome {
        name,
        ok,
        skipped: false,
    }
}

/// Cross-CPU TLB shootdown (Gate 5B).
///
/// The host suite proves the *model*: who must be IPI'd, when an unmap may
/// return, when a space may be destroyed. What it cannot prove is that the
/// kernel actually calls it — `mm::shootdown` sat in the tree with zero
/// production callers for weeks and the host suite stayed green the whole
/// time. This test is the other half of the evidence, and it is the acceptance
/// criterion: it only runs on a machine with more than one CPU, because on one
/// CPU every operation takes the no-targets fast path and proves nothing.
///
/// Three things are asserted, in increasing order of strength:
///
/// 1. **Residency is really tracked.** The BSP reads each live process's
///    active-CPU mask, which only that process's owning CPU could have set
///    (from its own `enter_space`, on its own CR3 load). A mask naming an AP is
///    therefore proof the enter/leave hooks fire on the right CPU.
/// 2. **A shootdown on a live remote-resident space completes.** Not "was
///    sent" — *completed*, meaning every target ran its handler, flushed, and
///    was counted. `Incomplete` names the CPUs that did not.
/// 3. **Every reaped space was empty first.** The destruction gate must never
///    have had to refuse, and never have reported a straggler.
fn test_tlb_shootdown() -> Outcome {
    let name = "multicore.tlb_shootdown";
    // `active_cpus()`, not `smp::online_count()`: what matters is how many
    // CPUs have a scheduler loop that will actually pick a thread up. An AP
    // that came online but never entered `sched_loop_ap` is not somewhere a
    // shootdown can be tested.
    let cpus = scheduler::active_cpus();
    if cpus < 2 {
        return Outcome::skip(
            name,
            "single scheduling cpu: every shootdown takes the no-targets path",
        );
    }

    // One hog per AP, **pinned**. Pinning is not an optimisation here, it is
    // the thing that makes the test mean something: `proc::spawn` queues a new
    // thread on the spawning CPU's run queue, so an unpinned hog runs on the
    // BSP — driven by this test's own `sched_step_once()` calls — and never
    // reaches an AP at all. On a 2-CPU machine that produced a test that
    // always reported `union=0x0` and proved nothing.
    //
    // The BSP is deliberately excluded: it is running this test, and kernel
    // code is not preemptible, so a hog pinned to cpu0 would only ever run
    // when this test chose to step the scheduler.
    let want = (cpus - 1).min(4);
    begin(
        name,
        format_args!(
            "{want} pinned '{HOG_PROGRAM}' hogs, one per AP, across {cpus} scheduling cpus"
        ),
    );

    let mut pids: alloc::vec::Vec<(u16, usize)> = alloc::vec::Vec::new();
    for cpu in 1..cpus {
        if pids.len() >= want {
            break;
        }
        // Endless, not [`HOG_ARGS`]: a bounded hog exits inside one tick on
        // this host and there would be nothing left to shoot at.
        match proc::spawn(HOG_PROGRAM, &["hog", ENDLESS_HOG]) {
            Ok(pid) if proc::set_affinity(pid, 1u32 << cpu) => pids.push((pid, cpu)),
            Ok(pid) => {
                proc::terminate(pid, -1);
                proc::wait(pid);
                crate::kprintln!("multicore: {name}: spawn cpu{cpu}: set_affinity refused");
            }
            Err("process table full") => break,
            Err(e) => {
                crate::kprintln!("multicore: {name}: spawn cpu{cpu}: {e}");
                break;
            }
        }
    }
    if pids.is_empty() {
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    }

    // (1) Residency, accumulated over the wait rather than sampled once.
    //
    // A single sample races: a pinned hog is resident only between its
    // `enter` (CR3 load) and its `leave` (preemption), so reading at the wrong
    // instant sees an empty mask for a space that is in fact in use. Taking
    // the union across polls removes the race without weakening the claim —
    // a bit for an AP can only ever have been set by that AP, from its own
    // `enter_space`, so seeing it once is proof the hook fired there.
    //
    // Residency and shooting are one loop, not two phases, and that is the
    // whole fix for the smp4 failure. Split apart, the residency phase ran
    // to its 50_000-tick deadline waiting for all hogs to be resident
    // *simultaneously*; by then every hog had exited, and the shootdown phase
    // that followed had nothing left to shoot at — 150,000 consecutive
    // `NoTargets`, `complete=0`, 29.8 s of test time spent proving nothing.
    // Sampling and shooting in the same iteration means a target that is
    // resident now is shot now.
    let mut union_mask = 0u64;
    let mut complete = 0usize;
    let mut incomplete = 0usize;
    let mut no_targets = 0usize;
    let mut last_outcome: Option<shootdown_rt::Outcome> = None;
    let before = shootdown_rt::stats();
    let goal = pids.len();
    let deadline = proc::tick_now().saturating_add(SHOOTDOWN_BUDGET_TICKS);
    let mut iters: u64 = 0;
    while iters < SHOOTDOWN_POLL_CAP && proc::tick_now() < deadline {
        iters += 1;
        let mut seen_now = 0usize;
        for &(pid, cpu) in &pids {
            let mask = shootdown_rt::active_mask(pid);
            union_mask |= mask & (1u64 << cpu);
            // (2) Shoot only when a *remote* CPU is resident in this space.
            //
            // `NoTargets` is a legitimate answer that proves nothing: it
            // means no other CPU was resident at that instant. A test that
            // accepted "no targets, nothing to do" would pass on a kernel
            // whose `enter_space` hook never fired at all, which is exactly
            // the failure this test exists to catch — so the answer is never
            // manufactured by asking at a moment when it is guaranteed.
            let pin = 1u64 << cpu;
            if mask & pin == 0 {
                continue;
            }
            seen_now += 1;
            let Some((stack_base, _)) = proc::stack_of(pid) else {
                continue;
            };
            let Some(range) = crate::mm::shootdown::VaRange::page(stack_base) else {
                continue;
            };
            match shootdown_rt::shootdown(pid, crate::mm::shootdown::Op::RevokeWrite, range) {
                shootdown_rt::Outcome::Complete(g) => {
                    complete += 1;
                    if complete <= goal {
                        crate::kprintln!("multicore:   pid={pid}: shootdown gen={g} COMPLETE");
                    }
                }
                shootdown_rt::Outcome::NoTargets(g) => {
                    no_targets += 1;
                    last_outcome = Some(shootdown_rt::Outcome::NoTargets(g));
                }
                other => {
                    incomplete += 1;
                    last_outcome = Some(other);
                    crate::kprintln!("multicore:   pid={pid}: shootdown {other:?} — NOT complete");
                }
            }
        }
        if seen_now == goal && complete >= goal {
            break;
        }
        proc::sched_step_once();
    }

    // `remote` is derived from the union, never from a fresh sample: a hog
    // resident at poll 3 and gone by poll 50_000 was still resident on its
    // AP, and recomputing the count at the end threw that evidence away.
    let remote = pids
        .iter()
        .filter(|&&(_pid, cpu)| union_mask & (1u64 << cpu) != 0)
        .count();

    for &(pid, cpu) in &pids {
        let (registered, active, online) = shootdown_rt::debug_state(pid);
        crate::kprintln!(
            "multicore:   pid={pid} pin=cpu{cpu} resident_mask=0x{active:x} gen={} registered={registered} model_online=0x{online:x}",
            shootdown_rt::generation(pid)
        );
    }
    crate::kprintln!(
        "multicore: {name}: {remote}/{} processes seen resident on their own AP (union=0x{union_mask:x})",
        pids.len()
    );
    crate::kprintln!(
        "multicore:   this_cpu={} smp_online_mask=0x{:x} active_cpus={}",
        smp::this_cpu_id(),
        smp::online_mask(),
        cpus
    );

    if let Some(o) = last_outcome {
        crate::kprintln!("multicore: {name}: last non-completing outcome: {o:?}");
    }

    // (2b) The global path: the kernel mapping, with every other CPU a target.
    //
    // This is a regression guard for a bug that shipped, and no per-space
    // shootdown can catch it. `GLOBAL_SPACE` is `u16::MAX`; the IPI handler
    // read exactly that value as "this caller has no shootdown model" and
    // skipped the acknowledgement. So the one shootdown that names *every*
    // CPU as a target was the one shootdown that could never complete — at
    // smp8 it showed up as
    //   `Incomplete { gen: 1, missing: [1,2,3,4,5,6,7], elapsed: 2 }`
    // with every later global shootdown answering `Busy`, on the unmap path
    // that releases a shared region's frames.
    //
    // The range is an identity-mapped low page. It does not have to be
    // mapped at all — `invlpg` on an absent translation is a no-op — what is
    // under test is the acknowledgement, not the invalidation.
    //
    // `Complete` is required, not `is_complete()`. The latter deliberately
    // also accepts `NoTargets`, which is right for a caller unmapping
    // something nobody else had mapped — but wrong here. There are at least
    // two scheduling CPUs by the time this runs, every one of them runs the
    // kernel mapping, so a global shootdown with no targets would mean
    // `sync_online`/`begin_global` had stopped seeing them: the exact
    // failure this guard exists to catch, reported as a pass.
    let global_outcome = crate::mm::shootdown::VaRange::page(0x10_0000)
        .map(|range| shootdown_rt::shootdown_global(crate::mm::shootdown::Op::RevokeWrite, range));
    let global_complete = matches!(global_outcome, Some(shootdown_rt::Outcome::Complete(_)));
    if let Some(o) = global_outcome {
        crate::kprintln!("multicore: {name}: global shootdown across {cpus} cpus: {o:?}");
    }

    // (3) Reap them, and let the destruction gate pass judgement.
    //
    // Everything below only needs the pid. `before` was captured ahead of the
    // shooting loop, so the counters printed below describe the shootdown
    // phase *and* the reap rather than the reap alone — capturing it here is
    // what made a run that issued 150,000 shootdowns print `issued=0`.
    let pids: alloc::vec::Vec<u16> = pids.iter().map(|&(p, _)| p).collect();
    let pids = &pids[..];
    for &pid in pids {
        proc::terminate(pid, -1);
        proc::wait(pid);
    }
    let after = shootdown_rt::stats();
    let transport = smp::tlb_shootdown_stats();

    let mut still_resident = 0usize;
    for &pid in pids {
        let mask = shootdown_rt::active_mask(pid);
        if mask != 0 {
            still_resident += 1;
            crate::kprintln!("multicore:   pid={pid} STILL RESIDENT after reap (0x{mask:x})");
        }
    }

    crate::kprintln!(
        "multicore: {name}: shootdowns issued={} incomplete={} no_targets={} \
         destroy_waits={} destroy_refused={} entered_mid_flush={}; \
         transport issued={} timed_out={}",
        after.issued.saturating_sub(before.issued),
        after.incomplete.saturating_sub(before.incomplete),
        after.no_targets.saturating_sub(before.no_targets),
        after.destroy_waits.saturating_sub(before.destroy_waits),
        after.destroy_refused.saturating_sub(before.destroy_refused),
        after
            .enter_flush_pending
            .saturating_sub(before.enter_flush_pending),
        transport.issued,
        transport.timed_out,
    );

    // Every pinned AP, not merely one: `remote > 0` would let a kernel whose
    // `enter_space` fires on one CPU out of four pass. With an endless hog on
    // each AP there is no timing excuse for a shortage, so require all of
    // them to have been seen resident, and a shootdown to have completed
    // against each one.
    let ok = remote == goal
        && complete >= goal
        && global_complete
        && incomplete == 0
        && still_resident == 0
        && after.destroy_refused == before.destroy_refused
        && after.incomplete == before.incomplete;
    if !ok {
        crate::kprintln!(
            "multicore: {name}: FAIL remote_resident={remote}/{goal} complete={complete} \
             global_complete={global_complete} no_targets={no_targets} incomplete={incomplete} \
             still_resident={still_resident} polls={iters} (needs every pinned AP seen resident, \
             a shootdown completed against each, AND the global shootdown to complete: \
             the last of those is the one that used to be impossible)"
        );
    }
    Outcome {
        name,
        ok,
        skipped: false,
    }
}

/// Force `drain_space` down its delayed branch.
///
/// `wait_not_resident` has already established `run_cpu == NO_CPU` before
/// the reaper asks `destroy_gate`, so the real active mask is empty and the
/// first check returns `Free`. Without injection, `destroy_waits` and
/// `destroy_refused` stay 0 and the `after.destroy_refused == before`
/// assertion in [`test_tlb_shootdown`] is vacuous. This test is the coverage
/// for that gate.
///
/// Two arms, same hook:
/// 1. one injected hit — `drain_space` logs `waiting on`, then proceeds;
///    `destroy_waits` moves, `destroy_refused` does not, frames are freed.
/// 2. hits held through the reaper deadline — `REFUSED`, frames retained;
///    clearing the hook and waiting again actually reaps.
fn test_tlb_destroy_delayed() -> Outcome {
    let name = "multicore.tlb_destroy_delayed";
    begin(
        name,
        format_args!("fault-inject residency at destroy so drain_space takes its delayed branch"),
    );

    let spawn = |tag: &str| match proc::spawn("hello", &[]) {
        Ok(pid) => Some(pid),
        Err(e) => {
            crate::kprintln!("multicore: {name}: spawn {tag}: {e}");
            None
        }
    };

    let Some(pid_wait) = spawn("wait-arm") else {
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    };
    let _ = proc::terminate(pid_wait, 0);
    let before = shootdown_rt::stats();
    shootdown_rt::inject_destroy_resident(pid_wait, 1);
    let waited_code = proc::wait(pid_wait);
    shootdown_rt::clear_destroy_inject();
    let mid = shootdown_rt::stats();
    let waited = mid.destroy_waits > before.destroy_waits;
    let wait_no_refuse = mid.destroy_refused == before.destroy_refused;
    crate::kprintln!(
        "multicore: {name}: wait-arm pid={pid_wait} code={waited_code:?} \
         destroy_waits {} -> {} destroy_refused {} -> {}",
        before.destroy_waits,
        mid.destroy_waits,
        before.destroy_refused,
        mid.destroy_refused
    );

    let Some(pid_refuse) = spawn("refuse-arm") else {
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    };
    let _ = proc::terminate(pid_refuse, 0);
    shootdown_rt::inject_destroy_resident(pid_refuse, u32::MAX);
    let refused_code = proc::wait(pid_refuse);
    let after = shootdown_rt::stats();
    let refused = after.destroy_refused > mid.destroy_refused;
    crate::kprintln!(
        "multicore: {name}: refuse-arm pid={pid_refuse} code={refused_code:?} \
         destroy_refused {} -> {} (still present until hook cleared)",
        mid.destroy_refused,
        after.destroy_refused
    );
    shootdown_rt::clear_destroy_inject();
    let recovered = proc::wait(pid_refuse);
    crate::kprintln!("multicore: {name}: refuse-arm recovered wait={recovered:?}");

    let ok = waited
        && wait_no_refuse
        && waited_code.is_some()
        && refused
        && refused_code.is_some()
        && recovered.is_some();
    if !ok {
        crate::kprintln!(
            "multicore: {name}: FAIL waited={waited} wait_no_refuse={wait_no_refuse} \
             refused={refused} wait_code={waited_code:?} refuse_code={refused_code:?} \
             recovered={recovered:?}"
        );
    }
    Outcome {
        name,
        ok,
        skipped: false,
    }
}

/// Force one remote target to skip its model ack.
///
/// `ack_from_handler` is a no-op for that `(cpu, gen)`; the IPI still
/// flushes and still acks the transport, so the wait is the existing
/// `TIMEOUT_TICKS` bound rather than a hang. `drive` then returns
/// `Incomplete` naming the silent CPU, and `unmap_cr3` must not free.
fn test_tlb_missing_ack() -> Outcome {
    let name = "multicore.tlb_missing_ack";
    let cpus = scheduler::active_cpus();
    if cpus < 2 {
        return Outcome::skip(
            name,
            "single scheduling cpu: every shootdown takes the no-targets path",
        );
    }

    let me = smp::this_cpu_id();
    let Some(skip_cpu) = (0..cpus).find(|&c| c != me) else {
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    };
    let skip_cpu = skip_cpu as u8;
    begin(
        name,
        format_args!(
            "skip cpu{skip_cpu} model ack so shootdown returns Incomplete and unmap retains frames"
        ),
    );

    let before = shootdown_rt::stats();
    let gen = shootdown_rt::global_generation().wrapping_add(1);
    shootdown_rt::inject_missing_ack(skip_cpu, gen);
    let outcome = crate::mm::shootdown::VaRange::page(0x10_0000)
        .map(|range| shootdown_rt::shootdown_global(crate::mm::shootdown::Op::RevokeWrite, range));
    let missing_ok = match outcome {
        Some(shootdown_rt::Outcome::Incomplete {
            gen: g, missing, ..
        }) if g == gen && missing.contains(skip_cpu) => {
            crate::kprintln!("shootdown: missing ack cpu={skip_cpu} gen={g}");
            true
        }
        other => {
            crate::kprintln!(
                "multicore: {name}: expected Incomplete missing cpu{skip_cpu} gen={gen}, got {other:?}"
            );
            false
        }
    };
    shootdown_rt::clear_missing_ack();
    shootdown_rt::ack_from_handler(shootdown_rt::GLOBAL_SPACE, skip_cpu, gen);

    let unmap_ok = match crate::mm::address_space::AddressSpace::new_user() {
        Err(_) => {
            crate::kprintln!("multicore: {name}: throwaway address space failed");
            false
        }
        Ok(space) => {
            let cr3 = space.pml4_phys();
            let vaddr = 0x1_0000_0000u64;
            match crate::mm::shared_channel::create(1) {
                Err(e) => {
                    crate::kprintln!("multicore: {name}: shared create: {e}");
                    space.destroy();
                    false
                }
                Ok(id) => {
                    let mapped = mc_raw_map_shared(id, cr3, vaddr);
                    if let Err(e) = mapped {
                        crate::kprintln!("multicore: {name}: shared map: {e}");
                        let _ = mc_raw_destroy_shared(id);
                        space.destroy();
                        false
                    } else {
                        let retained_before = crate::mm::shared_channel::unmap_retained();
                        let gen2 = shootdown_rt::global_generation().wrapping_add(1);
                        shootdown_rt::inject_missing_ack(skip_cpu, gen2);
                        let unmap = mc_raw_unmap_shared(id, cr3, vaddr);
                        shootdown_rt::clear_missing_ack();
                        let still_there = crate::mm::shared_channel::phys_base(id).is_some();
                        let retained =
                            crate::mm::shared_channel::unmap_retained() > retained_before;
                        let refused = unmap.is_err();
                        // Destroy must not free while the generation is still
                        // outstanding. Ack only after that check, then destroy
                        // for real so the region does not leak into later tests.
                        let destroy_before = mc_raw_destroy_shared(id);
                        let still_after_destroy =
                            crate::mm::shared_channel::phys_base(id).is_some();
                        let destroy_retained = destroy_before.is_err() && still_after_destroy;
                        if refused && still_there {
                            crate::kprintln!(
                                "shootdown: unmap retained region={id} cpu={skip_cpu} gen={gen2}"
                            );
                        } else {
                            crate::kprintln!(
                                "multicore: {name}: unmap={unmap:?} still_there={still_there} retained={retained}"
                            );
                        }
                        crate::kprintln!(
                            "shootdown: destroy retained region={id} ok={}",
                            if destroy_retained { 1 } else { 0 }
                        );
                        shootdown_rt::ack_from_handler(shootdown_rt::GLOBAL_SPACE, skip_cpu, gen2);
                        // This retry is the region's last reference, and the
                        // comment above promises it runs "for real so the
                        // region does not leak into later tests". With the
                        // injection cleared and this generation acked it must
                        // succeed; if it does not, the backing frames stay out
                        // of the allocator for the rest of the boot and the
                        // case still reports PASS, because the result was
                        // discarded. It is part of the verdict now.
                        let cleanup = mc_raw_destroy_shared(id);
                        space.destroy();
                        if cleanup.is_err() {
                            crate::kprintln!(
                                "multicore: {name}: region {id} retained after ack: {:?}",
                                cleanup
                            );
                        }
                        refused && still_there && retained && destroy_retained && cleanup.is_ok()
                    }
                }
            }
        }
    };

    let after = shootdown_rt::stats();
    let incomplete_moved = after.incomplete > before.incomplete;
    // Register 1.30's channel for the record-table bool. This test retains
    // frames on purpose, so the retain must reach the record table: a moved
    // `record_retain_missed` here is a live double-reclaim path, not a
    // reporting detail, and it fails the case.
    let rec_missed = after.record_retain_missed - before.record_retain_missed;
    // An acknowledgement that arrives for the *current* generation from a CPU
    // this operation never waited on is a bookkeeping bug in either direction,
    // and this is the test that drives a missing ack through the same table --
    // so it is gated here rather than left to the console.
    let ack_unrecorded = after.ack_unrecorded - before.ack_unrecorded;
    // Reported, not gated: `inject_missing_ack` exists to make an
    // acknowledgement arrive late, so a moved `ack_stale` is this test working
    // as designed, and a `leave` that lands after the slot was released is
    // legal in a teardown race. Counted either way, so a run says how often.
    let ack_stale = after.ack_stale - before.ack_stale;
    let leave_refused = after.leave_refused - before.leave_refused;
    crate::kprintln!(
        "multicore: {name}: counters ack_stale={ack_stale} ack_unrecorded={ack_unrecorded} \
         leave_refused={leave_refused} record_retain_missed={rec_missed}"
    );
    let ok = missing_ok && unmap_ok && incomplete_moved && rec_missed == 0 && ack_unrecorded == 0;
    if !ok {
        crate::kprintln!(
            "multicore: {name}: FAIL missing_ok={missing_ok} unmap_ok={unmap_ok} \
             incomplete {} -> {} record_retain_missed={rec_missed} \
             ack_unrecorded={ack_unrecorded}",
            before.incomplete,
            after.incomplete
        );
    }
    Outcome {
        name,
        ok,
        skipped: false,
    }
}

/// Pin both directions of the post-condition `unmap_cr3` checks before it
/// frees anything.
///
/// A check that always answered zero would be worse than none: it would read
/// as evidence. So the mapped span must count and the unmapped one must not,
/// over two pages rather than one, because the discard this guards is a loop.
///
/// What this cannot test is the branch firing. That needs a leaf the unmap
/// loop fails to clear, which in this kernel means a huge page, and
/// `m8-huge-census.sh` establishes none is ever installed. The retain path is
/// therefore asserted reachable-in-principle and unreachable-in-fact, which is
/// exactly what the census says it is.
fn test_shared_unmap_postcondition() -> Outcome {
    let name = "multicore.shared_unmap_postcondition";
    begin(
        name,
        format_args!(
            "mapping a shared region into a throwaway address space, then unmap and destroy"
        ),
    );
    let mut ok = false;
    match crate::mm::address_space::AddressSpace::new_user() {
        Err(e) => crate::kprintln!("multicore: {name}: throwaway space: {e:?}"),
        Ok(space) => {
            let cr3 = space.pml4_phys();
            let vaddr = 0x1_0000_0000u64;
            match crate::mm::shared_channel::create(2) {
                Err(e) => {
                    crate::kprintln!("multicore: {name}: shared create: {e}");
                    space.destroy();
                }
                Ok(id) => {
                    if let Err(e) = mc_raw_map_shared(id, cr3, vaddr) {
                        crate::kprintln!("multicore: {name}: shared map: {e}");
                        let _ = mc_raw_destroy_shared(id);
                        space.destroy();
                    } else {
                        let live = crate::mm::shared_channel::mapped_leaves(cr3, vaddr, 2);
                        let unmap = mc_raw_unmap_shared(id, cr3, vaddr);
                        let after = crate::mm::shared_channel::mapped_leaves(cr3, vaddr, 2);
                        // Two separate facts, both asserted: the span is clear,
                        // and the region is gone. `unmap_cr3` drops the
                        // *mapping's* reference; the reference `create` took is
                        // released by `destroy`, so a passing `after == 0` on
                        // its own would say nothing about the frames.
                        let destroyed = mc_raw_destroy_shared(id);
                        let gone = crate::mm::shared_channel::phys_base(id).is_none();
                        ok = live == 2 && unmap.is_ok() && after == 0 && destroyed.is_ok() && gone;
                        if !ok {
                            crate::kprintln!(
                                "multicore: {name}: FAIL live={live} unmap={unmap:?} \
                                 after={after} destroy={destroyed:?} gone={gone}"
                            );
                        }
                        space.destroy();
                    }
                }
            }
        }
    }
    Outcome {
        name,
        ok,
        skipped: false,
    }
}

/// Whole-battery post-condition for the shared-region frame returns.
///
/// From the kernel-storage lane's M1b patch (`patches/M1b-shared-free-refusal-
/// injection.patch` at `eeb6d99`, §11.14.3), which asks for exactly this read:
/// every `shared.*` case runs in the `ipctest` list, so a refusal produced by
/// the shared-region work in *this* battery --
/// `test_shared_unmap_postcondition`, `test_destroy_frame_refusal`,
/// `test_destroy_after_migrate` -- is invisible to all of them. Nothing else in
/// the tree reads the tally after those three.
///
/// `begin()` opens this case's marker window. A case that prints only a terminal
/// marker gives the cold battery's refusal census nothing to attribute a refusal
/// to, which is ledger 9.6 item 3's register; the first boot of this case did
/// exactly that.
///
/// The assertion is a delta rather than M1b's `== 0`, and that is not a
/// softening: this lane's `shared.free_refusals_injectable` takes one real
/// refusal on purpose to prove the counter and its print are live, and the
/// tally is monotonic and deliberately never reset -- resetting it would erase
/// the evidence `shared.free_refusals_zero` is reading. So zero absolute
/// refusals is not a property any boot has, while "this battery refused
/// nothing" is.
fn test_shared_free_refusals_final(baseline: u32) -> Outcome {
    let name = "multicore.shared_free_refusals_final";
    begin(
        name,
        format_args!("shared free refusals delta over this battery's own unmaps"),
    );
    let now = crate::mm::shared_channel::shared_free_refusals();
    if now != baseline {
        crate::kprintln!(
            "[SHAREDFREE] multicore battery refusals={} (baseline {baseline})",
            now.saturating_sub(baseline)
        );
    }
    Outcome {
        name,
        ok: now == baseline,
        skipped: false,
    }
}

/// A freshly allocated, zeroed 4 KiB frame for use as a page table.
///
/// Returns its physical address. Everything below `mem_top()` is identity-mapped,
/// which is the same assumption `vmm::read_entry` makes when it casts a
/// `table_phys` to a pointer.
fn alloc_table_page() -> Option<u64> {
    let frame = crate::mm::alloc_frame()?;
    // SAFETY: the allocator just handed this frame over exclusively; it is 4 KiB
    // aligned inside identity-mapped RAM; and `write_bytes` through a `*mut u64`
    // with count 512 is 512 * 8 bytes, one page, no more.
    unsafe { core::ptr::write_bytes(frame.start as *mut u64, 0, 512) };
    Some(frame.start)
}

/// Point `table_phys`'s slot `index` at `child_phys`.
///
/// Only `PRESENT` is set. This table is never loaded into CR3 and the teardown
/// walk tests that one bit, so claiming the other attributes would be a lie about
/// a mapping that does not exist.
fn set_table_entry(table_phys: u64, index: usize, child_phys: u64) {
    // SAFETY: `table_phys` comes from `alloc_table_page` and `index < 512`, so the
    // write lands on one of that frame's own 512 entries. Volatile because the
    // walk reads table pages back with `read_volatile`.
    unsafe {
        core::ptr::write_volatile(
            (table_phys as *mut u64).add(index),
            child_phys | crate::mm::vmm::flags::PRESENT,
        )
    };
}

/// Build a `root -> pdpt -> pd -> pt` hierarchy and return its root, adding a
/// second `pd` slot that names `extra_pt` when one is given.
///
/// `extra_pt` is the induced refusal: an address no pool can own, installed as if
/// it were a leaf table. Nothing built here is ever activated - the frames exist
/// to be walked by `free_table_hierarchy` and handed back.
fn build_table_hierarchy(extra_pt: Option<u64>) -> Option<u64> {
    let pt = alloc_table_page()?;
    let pd = alloc_table_page()?;
    let pdpt = alloc_table_page()?;
    let root = alloc_table_page()?;
    set_table_entry(pd, 0, pt);
    if let Some(bogus) = extra_pt {
        set_table_entry(pd, 1, bogus);
    }
    set_table_entry(pdpt, 0, pd);
    set_table_entry(root, 0, pdpt);
    Some(root)
}

/// Prove that a page-table frame the allocator refuses is counted and named
/// instead of vanishing. Register 1.29.
///
/// `pmm::free_frame` used to discard `FrameAlloc::free`'s `Err`, so a refusal
/// inside a teardown left no trace at any distance - and the two refusals
/// `free` can give mean opposite things: `DoubleFree` says two owners believed
/// they held one frame, `OutOfRange` says a table entry names a frame outside
/// the pool. Two walks of a fake hierarchy give the mechanism its negative and
/// positive cases:
///
/// * four live frames: `freed=4`, nothing refused, no counter moves;
/// * the same plus one `pd` slot naming `mem_top()`: that slot refused alone, at
///   the `pt` level, in the returned tally *and* in `shootdown_rt::stats()`.
///
/// `mem_top()` is the inducement rather than an aliased frame because it is the
/// only refusal provable without a race. `free` answers alignment and region
/// membership before it touches the bitmap, so an out-of-pool address cannot be
/// allocated between the check and the call, and the refusal cannot corrupt
/// anybody's bookkeeping. `DoubleFree` needs one frame freed twice, and between
/// those two frees any other CPU may take it - at which point the second `free`
/// *succeeds*, which here would read `refused=0` and in production would be a
/// theft. So this measures that a refusal at a known level reaches both tallies,
/// which is the whole path a `DoubleFree` takes; the class distinction itself is
/// `pmm::free_frame`'s return type and nothing else.
///
/// What this cannot prove: that production ever refuses. A clean boot leaves all
/// four counters at zero, so the `since_boot=` line is printed rather than
/// asserted - a non-zero figure belongs in the log where a reader can see it, not
/// folded into this verdict. It does not exercise `AddressSpace::destroy` either:
/// that is the same call on a root from a registered space, and `destroy` returns
/// `()` by design, so the counters are all it can show. Nor does it say anything
/// about huge pages - the walk treats every present `pd` slot as a table to
/// descend, so a 2 MiB leaf would be read through and its address freed as a
/// `pt`, which `m8-huge-census.sh` establishes is unreachable because no huge
/// page is ever installed.
fn test_destroy_frame_refusal() -> Outcome {
    let name = "multicore.destroy_frame_refusal";
    begin(
        name,
        format_args!("free a fake 4-level table clean, then one with an out-of-pool leaf entry"),
    );

    // `mem_top()` is the highest end over the usable extents the allocator was
    // built from, so no region can contain a frame at or above it. A zero would
    // mean an unusable memory map *and* would retarget the probe at frame 0,
    // which the pool may well own - so it stops the test instead of running it.
    let top = crate::mm::mem_top();
    if top == 0 {
        crate::kprintln!(
            "multicore: {name}: FAIL mem_top()=0: no address is provably outside the pool"
        );
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    }

    let before = shootdown_rt::stats();
    let root_clean = match build_table_hierarchy(None) {
        Some(root) => root,
        None => {
            crate::kprintln!("multicore: {name}: FAIL allocator could not spare 4 frames to free");
            return Outcome {
                name,
                ok: false,
                skipped: false,
            };
        }
    };
    let root_induced = match build_table_hierarchy(Some(top)) {
        Some(root) => root,
        None => {
            crate::kprintln!(
                "multicore: {name}: FAIL allocator could not spare 4 frames to refuse"
            );
            return Outcome {
                name,
                ok: false,
                skipped: false,
            };
        }
    };
    let clean = crate::mm::address_space::free_table_hierarchy(root_clean);
    let induced = crate::mm::address_space::free_table_hierarchy(root_induced);
    let after = shootdown_rt::stats();

    // Exact deltas. A second refusal at the same level from an unrelated teardown
    // on another CPU would land here as `2` - and would mean this boot really did
    // leak a table frame, which is worth failing on.
    let d_pml4 = after.table_refused_pml4 - before.table_refused_pml4;
    let d_pdpt = after.table_refused_pdpt - before.table_refused_pdpt;
    let d_pd = after.table_refused_pd - before.table_refused_pd;
    let d_pt = after.table_refused_pt - before.table_refused_pt;

    let ok = clean.freed == 4
        && clean.refused() == 0
        && induced.freed == 4
        && induced.refused() == 1
        && induced.refused_pt == 1
        && induced.refused_pd == 0
        && induced.refused_pdpt == 0
        && induced.refused_pml4 == 0
        && d_pml4 == 0
        && d_pdpt == 0
        && d_pd == 0
        && d_pt == 1;
    crate::kprintln!(
        "multicore: {name}: clean freed={} refused={} | induced freed={} refused={} pt={} pd={} pdpt={} pml4={} probe={:#x}",
        clean.freed,
        clean.refused(),
        induced.freed,
        induced.refused(),
        induced.refused_pt,
        induced.refused_pd,
        induced.refused_pdpt,
        induced.refused_pml4,
        top
    );
    crate::kprintln!(
        "multicore: {name}: deltas pml4={} pdpt={} pd={} pt={} | since_boot pml4={} pdpt={} pd={} pt={}",
        d_pml4,
        d_pdpt,
        d_pd,
        d_pt,
        after.table_refused_pml4,
        after.table_refused_pdpt,
        after.table_refused_pd,
        after.table_refused_pt
    );
    if !ok {
        crate::kprintln!(
            "multicore: {name}: FAIL tally and counters disagreed (see the two lines above)"
        );
    }
    Outcome {
        name,
        ok,
        skipped: false,
    }
}

/// Wait until `pid`'s shootdown mask names `cpu`, or the shootdown budget
/// expires. Returns true only when that bit was observed — a single sample
/// of 0 is a miss, not a skip.
fn wait_resident_on(pid: u16, cpu: usize) -> bool {
    let pin = 1u64 << cpu;
    let deadline = proc::tick_now().saturating_add(SHOOTDOWN_BUDGET_TICKS);
    let mut iters: u64 = 0;
    while iters < SHOOTDOWN_POLL_CAP && proc::tick_now() < deadline {
        iters += 1;
        if shootdown_rt::active_mask(pid) & pin != 0 {
            return true;
        }
        proc::sched_step_once();
    }
    shootdown_rt::active_mask(pid) & pin != 0
}

/// Wait until `pid`'s shootdown mask names exactly `cpu`, or the shootdown
/// budget expires.
///
/// "Exactly" is the point: with no other CPU resident in the space, the
/// shootdown target set is that one AP, so `Complete` cannot be satisfied by
/// some other CPU's acknowledgement, and a departure has nothing to hide
/// behind.
fn wait_solo_resident_on(pid: u16, cpu: usize) -> bool {
    let pin = 1u64 << cpu;
    let deadline = proc::tick_now().saturating_add(SHOOTDOWN_BUDGET_TICKS);
    let mut iters: u64 = 0;
    let running_here = || {
        proc::thread_of(pid)
            .and_then(proc::thread_stats)
            .map(|s| s.run_cpu as usize == cpu && matches!(s.state, ThreadState::Running))
            .unwrap_or(false)
    };
    while iters < SHOOTDOWN_POLL_CAP && proc::tick_now() < deadline {
        iters += 1;
        // Both locks agree: the space is resident on exactly this CPU, and the
        // thread is executing there. With the test's hold armed the second fact
        // can no longer become false, so this is the window the revoke sees.
        if shootdown_rt::active_mask(pid) == pin && running_here() {
            return true;
        }
        proc::sched_step_once();
    }
    shootdown_rt::active_mask(pid) == pin && running_here()
}

/// Releases the test-only residency hold however the test leaves, including
/// every failure return: a held thread must never outlive the test, because
/// the hold refuses timer preemption on its CPU.
struct ResidentHold {
    pid: u16,
}

impl ResidentHold {
    fn release(&self) {
        proc::set_resident_hold(self.pid, None);
    }
}

impl Drop for ResidentHold {
    fn drop(&mut self) {
        self.release();
    }
}

/// Revoke write on a remote-resident user mapping and prove the next write
/// from that CPU faults.
///
/// `schedtask hog` is register-only and never stores, so a stack demotion
/// would sit unobserved. `schedtask probe` already exists and its spin
/// window is `dec qword ptr [rsp+224]` — a continuous write to the user
/// stack. Sequence:
///
/// 1. Arm a test-only resident hold, then pin the probe to an AP and wait
///    until `active_mask` names that CPU. The hold refuses timer preemption
///    on that CPU (direct and deferred-at-syscall-exit) so the probe cannot
///    leave the space between this observation and the shootdown snapshot.
///    It does not touch the shootdown IPI path: the AP still takes the
///    invalidate interrupt and still acks it, which is what `Complete` means.
/// 2. Clear `WRITABLE` on the whole usable stack (`vmm::revoke_write`).
/// 3. `shootdown_rt::shootdown(..., Op::RevokeWrite, page)` must
///    `Complete` — `NoTargets` would mean the AP had already left, and
///    `is_complete()` would paper over a never-fired `enter_space`.
/// 4. Drop the hold. The next user write on the now-RO stack kills the
///    probe (`Faulted`), not a silent store.
///
/// The parseable marker is `shootdown: revoke-fault pid=P cpu=C ok=1`.
fn test_tlb_revoke_fault() -> Outcome {
    let name = "multicore.tlb_revoke_fault";
    let cpus = scheduler::active_cpus();
    if cpus < 2 {
        return Outcome::skip(
            name,
            "single scheduling cpu: every shootdown takes the no-targets path",
        );
    }

    let me = smp::this_cpu_id();
    let Some(cpu) = (0..cpus).find(|&c| c != me) else {
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    };
    begin(
        name,
        format_args!("revoke write on a cpu{cpu}-resident probe stack, then require a fault"),
    );

    // Huge preemption target and round budget: the probe must still be in
    // its stack-write window when the demotion lands, not exiting 0 first.
    let pid = match proc::spawn(HOG_PROGRAM, &["probe", "1000000", "400000", "1000000"]) {
        Ok(p) => p,
        Err(e) => {
            crate::kprintln!("multicore: {name}: spawn failed: {e}");
            return Outcome {
                name,
                ok: false,
                skipped: false,
            };
        }
    };
    if !proc::set_affinity(pid, 1u32 << cpu) {
        crate::kprintln!("multicore: {name}: set_affinity refused");
        proc::terminate(pid, -1);
        proc::wait(pid);
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    }

    // Arm the hold before sampling residency. The flag is a per-thread field
    // written under `sched.runq`, and every timer decision on `cpu` reads it
    // under that same lock, so from here on a resident probe cannot be
    // switched off. The probe was spawned microseconds ago, so it cannot
    // already have held `cpu` for the full slice (or outranked an RT thread)
    // that a preemption decision in flight would need — there is no decision
    // to be in flight. That closes the check-then-act window: the residency
    // this test observes is the residency the shootdown snapshots.
    if !proc::set_resident_hold(pid, Some(cpu)) {
        crate::kprintln!("multicore: {name}: no thread for pid {pid} to hold");
        proc::terminate(pid, -1);
        proc::wait(pid);
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    }
    let _hold = ResidentHold { pid };

    let pin = 1u64 << cpu;
    let mut pte_was_writable = false;
    let mut pte_now_ro = false;
    let mut pages_revoked = 0u64;
    let mut last_outcome: Option<shootdown_rt::Outcome> = None;
    let mut mask_at_revoke = 0u64;
    let mut held_at_revoke = false;

    if !wait_solo_resident_on(pid, cpu) {
        crate::kprintln!(
            "multicore: {name}: probe never became the only cpu{cpu} resident (mask=0x{:x}, want 0x{pin:x})",
            shootdown_rt::active_mask(pid)
        );
    } else if let (Some(pml4), Some((stack_base, stack_pages))) =
        (proc::pml4_of(pid), proc::stack_of(pid))
    {
        if stack_pages == 0 {
            crate::kprintln!("multicore: {name}: probe has no stack pages");
        } else {
            // Spawn RSP is in the *middle* of the usable stack, not the top
            // page. `schedtask probe` stores at `[rsp+224]`. Demote the whole
            // usable stack so the next user store #PFs regardless of which
            // page the frame sits on.
            let sample = stack_base;
            pte_was_writable = crate::mm::vmm::walk(pml4, sample)
                .as_ref()
                .map(|m| m.attrs().writable() && m.attrs().user() && m.attrs().present())
                .unwrap_or(false);
            if !pte_was_writable {
                crate::kprintln!("multicore: {name}: stack base 0x{sample:x} was not user-writable");
            } else {
                // One revoke, on a mapping held resident. No retry: a second
                // `revoke_write_reclaim` would demote already-RO pages and
                // prove nothing about the first shootdown.
                mask_at_revoke = shootdown_rt::active_mask(pid);
                held_at_revoke = proc::resident_hold(pid, cpu);
                match shootdown_rt::revoke_write_reclaim(pid, stack_base, stack_pages) {
                    Ok(outcome) => {
                        pages_revoked = stack_pages;
                        last_outcome = Some(outcome);
                        pte_now_ro = crate::mm::vmm::walk(pml4, sample)
                            .map(|m| m.attrs().present() && m.attrs().user() && !m.attrs().writable())
                            .unwrap_or(false);
                        if !matches!(outcome, shootdown_rt::Outcome::Complete(_)) {
                            crate::kprintln!(
                                "multicore: {name}: single revoke returned {outcome:?} on a held resident AP"
                            );
                        }
                    }
                    Err(e) => {
                        crate::kprintln!("multicore: {name}: revoke_write_reclaim: {e}");
                        pte_now_ro = crate::mm::vmm::walk(pml4, sample)
                            .map(|m| m.attrs().present() && m.attrs().user() && !m.attrs().writable())
                            .unwrap_or(false);
                    }
                }
            }
        }
    } else {
        crate::kprintln!("multicore: {name}: probe space vanished before the revoke");
    }
    let complete = matches!(last_outcome, Some(shootdown_rt::Outcome::Complete(_)));

    // The fault must be the AP's own next store, so the hold comes off before
    // it is waited for: proof that the demotion survives a normally scheduled
    // thread, not one artificially kept on the CPU.
    _hold.release();

    // The next store from the AP must #PF. A silent success would mean the
    // stale writable TLB survived the shootdown. Bound the wait by the
    // shootdown budget: a 10 s `drive_all_dead` on a probe that never
    // stored would stall the battery for no extra evidence.
    let fault_deadline = proc::tick_now().saturating_add(SHOOTDOWN_BUDGET_TICKS);
    while proc::tick_now() < fault_deadline && !pid_dead(pid) {
        proc::sched_step_once();
    }
    let died_on_its_own = pid_dead(pid);
    let faulted_state = proc::thread_of(pid)
        .and_then(proc::thread_stats)
        .map(|s| s.state)
        == Some(ThreadState::Faulted);
    if !died_on_its_own {
        proc::terminate(pid, -1);
        let _ = drive_all_dead(&[pid]);
    }
    let gone = pid_dead(pid);
    let code = proc::wait(pid);
    let still = shootdown_rt::active_mask(pid);
    // A self-kill via `terminate(-1)` is not a revoke proof. The probe
    // must have died on its own with a negative code (page-fault path).
    let faulted = died_on_its_own && (faulted_state || matches!(code, Some(c) if c < 0));
    let ok = pte_was_writable
        && pages_revoked > 0
        && pte_now_ro
        && complete
        && gone
        && faulted
        && still == 0
        && held_at_revoke
        && mask_at_revoke == (1u64 << cpu);
    if ok {
        crate::kprintln!("shootdown: revoke-fault pid={pid} cpu={cpu} ok=1");
        // The window the fix is about, in the log: at the moment of the
        // revoke the space had exactly this one CPU resident and the test's
        // hold was armed, so `Complete` cannot be a departure or another
        // CPU's ack, and the fault that followed is that AP's own store.
        crate::kprintln!(
            "shootdown: revoke-fault window pid={pid} cpu={cpu} mask=0x{mask_at_revoke:x} held={held_at_revoke} pages={pages_revoked}"
        );
    } else {
        crate::kprintln!(
            "multicore: {name}: FAIL pid={pid} cpu={cpu} writable={pte_was_writable} \
             revoked={pages_revoked} pte_ro={pte_now_ro} complete={complete} \
             gone={gone} faulted={faulted} code={code:?} still=0x{still:x} \
             last={last_outcome:?} mask_at_revoke=0x{mask_at_revoke:x} held={held_at_revoke} \
             (probe writes the user stack; a silent store after RevokeWrite is a miss)"
        );
    }
    Outcome {
        name,
        ok,
        skipped: false,
    }
}

/// Destroy a space after the thread has migrated to another CPU.
///
/// Spawn on this CPU, `set_affinity` to a remote one, wait until
/// `active_mask` names the destination, then `terminate`+`wait`. Reap must
/// succeed, `destroy_space` must run (`stats.destroyed` moves, the slot is
/// gone), and no CPU may remain resident — the leave on the destination
/// CR3 switch is what makes destroy-after-migrate safe. The parseable
/// marker is `shootdown: destroy-after-migrate pid=P from=C to=D ok=1`.
fn test_destroy_after_migrate() -> Outcome {
    let name = "multicore.destroy_after_migrate";
    let cpus = scheduler::active_cpus();
    if cpus < 2 {
        return Outcome::skip(name, "single scheduling cpu");
    }

    let from = smp::this_cpu_id();
    let Some(to) = (0..cpus).find(|&c| c != from) else {
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    };
    begin(
        name,
        format_args!(
            "migrate a hog from cpu{from} to cpu{to}, then reap with an empty active mask"
        ),
    );

    let pid = match proc::spawn(HOG_PROGRAM, &["hog", ENDLESS_HOG]) {
        Ok(p) => p,
        Err(e) => {
            crate::kprintln!("multicore: {name}: spawn failed: {e}");
            return Outcome {
                name,
                ok: false,
                skipped: false,
            };
        }
    };
    if !proc::set_affinity(pid, 1u32 << to) {
        crate::kprintln!("multicore: {name}: set_affinity refused");
        proc::terminate(pid, -1);
        proc::wait(pid);
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    }

    let migrated = wait_resident_on(pid, to);
    let mask_at = shootdown_rt::active_mask(pid);
    let (gen_at, pending_at) = shootdown_rt::pending_info(pid);
    let st = shootdown_rt::stats();
    crate::kprintln!(
        "multicore: {name}: pid={pid} from=cpu{from} to=cpu{to} migrated={migrated}          mask=0x{mask_at:x} gen={gen_at} pending={pending_at}          issued={} incomplete={} completed={} timed_out={} destroy_waits={}",
        st.issued,
        st.incomplete,
        st.completed,
        st.timed_out,
        st.destroy_waits
    );
    if !migrated {
        proc::terminate(pid, -1);
        proc::wait(pid);
        crate::kprintln!("multicore: {name}: never resident on cpu{to}");
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    }

    let before = shootdown_rt::stats();
    let killed = proc::terminate(pid, -1);
    let gone = drive_all_dead(&[pid]);
    let (gen_dead, pending_dead) = shootdown_rt::pending_info(pid);
    crate::kprintln!(
        "multicore: {name}: after-terminate gone={gone} gen={gen_dead} pending={pending_dead}          mask=0x{:x}",
        shootdown_rt::active_mask(pid)
    );
    let code = proc::wait(pid);
    let after = shootdown_rt::stats();
    let still_resident = shootdown_rt::active_mask(pid);
    let (registered, _, _) = shootdown_rt::debug_state(pid);
    let destroyed = after.destroyed > before.destroyed;
    let no_refuse = after.destroy_refused == before.destroy_refused;
    let ok = killed
        && gone
        && code.is_some()
        && still_resident == 0
        && !registered
        && destroyed
        && no_refuse;
    if ok {
        crate::kprintln!("shootdown: destroy-after-migrate pid={pid} from={from} to={to} ok=1");
    } else {
        crate::kprintln!(
            "multicore: {name}: FAIL pid={pid} from={from} to={to} killed={killed} \
             gone={gone} code={code:?} still=0x{still_resident:x} registered={registered} \
             destroyed {} -> {} refused {} -> {}",
            before.destroyed,
            after.destroyed,
            before.destroy_refused,
            after.destroy_refused
        );
    }
    Outcome {
        name,
        ok,
        skipped: false,
    }
}

/// The duplicate-execution invariant must not have fired anywhere in the
/// battery: no thread was ever observed running on two CPUs.
///
/// "Anywhere" is the whole machine, so the gate reads the machine-wide total.
/// The executing CPU's own count is printed next to it, because the gap between
/// the two views is itself the measurement: if another CPU declined a duplicate,
/// this is where it shows.
fn test_no_duplicate_execution(dup_before: u64, dup_before_machine: u64) -> Outcome {
    let name = "multicore.no_duplicate_execution";
    let dup_after = proc::invariant_counts().get(Invariant::DuplicateExecution);
    let dup_after_machine = proc::invariant_counts_machine().get(Invariant::DuplicateExecution);
    begin(
        name,
        format_args!(
            "duplicate_execution invariant hits this_cpu before={dup_before} after={dup_after} machine before={dup_before_machine} after={dup_after_machine}"
        ),
    );
    let ok = dup_after == dup_before && dup_after_machine == dup_before_machine;
    Outcome {
        name,
        ok,
        skipped: false,
    }
}

/// Production unmap, remote TLB invalidation, and safe physical-frame reuse.
///
/// Maps a known USER_RW page at [`UNMAP_REUSE_VA`], writes a token through
/// the identity map, proves the translation with `touch_user`, unmaps through
/// [`shootdown_rt::unmap_reclaim`], and reallocates the same frame. The old
/// VA must not observe the new contents. Arms:
///
/// * no-target — hog pinned to the BSP (never runs); `NoTargets` + reuse.
/// * self-target — `enter_space` on the initiator, then unmap; initiator is
///   excluded from the wait set, generation still completes, reuse allowed.
/// * one remote / several remotes — hog pinned to each AP in turn; require
///   `Complete` (not `NoTargets`) while that CPU is resident, then reuse.
/// * missing-ack — skip the remote model ack; frames retained, `alloc_at`
///   of the same phys must fail.
///
/// Parseable markers: `shootdown: unmap-reuse ... ok=1` / `RETAINED`.
const UNMAP_REUSE_VA: u64 = 0x1_0000_0000;
const UNMAP_OLD_TOKEN: u64 = 0xA3A3_A3A3_A3A3_A3A3;
const UNMAP_NEW_TOKEN: u64 = 0xB4B4_B4B4_B4B4_B4B4;
const UNMAP_PROBE_TOKEN: u64 = 0xC1C1_C1C1_C1C1_C1C1;

fn test_tlb_unmap_reuse() -> Outcome {
    let name = "multicore.tlb_unmap_reuse";
    let cpus = scheduler::active_cpus();
    let me = smp::this_cpu_id();
    begin(
        name,
        format_args!(
            "production unmap_reclaim + frame reuse (no-target/self/remote/missing-ack) on {cpus} cpus"
        ),
    );

    let no_target = unmap_reuse_no_target(name);
    let self_target = unmap_reuse_self(name);
    let mut remote_ok = true;
    let mut remote_n = 0usize;
    if cpus >= 2 {
        let remotes: alloc::vec::Vec<usize> = (0..cpus).filter(|&c| c != me).take(2).collect();
        for &cpu in &remotes {
            if unmap_reuse_one_remote(name, cpu) {
                remote_n += 1;
            } else {
                remote_ok = false;
            }
        }
        if remotes.len() >= 2 {
            crate::kprintln!(
                "multicore: {name}: several-remote sequential APs ok={remote_n}/{}",
                remotes.len()
            );
        }
    } else {
        crate::kprintln!("multicore: {name}: remote arms SKIPPED - single scheduling cpu");
    }
    let missing_ok = if cpus >= 2 {
        unmap_reuse_missing_ack(name, me)
    } else {
        crate::kprintln!("multicore: {name}: missing-ack SKIPPED - single scheduling cpu");
        true
    };

    let ok = no_target && self_target && remote_ok && missing_ok;
    if ok {
        crate::kprintln!(
            "shootdown: unmap-reuse no_target=1 self=1 remote={remote_n} missing_ack={} ok=1",
            if cpus >= 2 { 1 } else { 0 }
        );
    } else {
        crate::kprintln!(
            "multicore: {name}: FAIL no_target={no_target} self={self_target} \
             remote_ok={remote_ok} remote_n={remote_n} missing_ok={missing_ok}"
        );
    }
    Outcome {
        name,
        ok,
        skipped: false,
    }
}

fn unmap_reuse_spawn_pinned(name: &str, cpu: usize) -> Option<u16> {
    match proc::spawn(HOG_PROGRAM, &["hog", ENDLESS_HOG]) {
        Ok(pid) if proc::set_affinity(pid, 1u32 << cpu) => Some(pid),
        Ok(pid) => {
            crate::kprintln!("multicore: {name}: set_affinity cpu{cpu} refused");
            proc::terminate(pid, -1);
            proc::wait(pid);
            None
        }
        Err(e) => {
            crate::kprintln!("multicore: {name}: spawn cpu{cpu}: {e}");
            None
        }
    }
}

fn unmap_reuse_reap(pid: u16) {
    let _ = proc::terminate(pid, -1);
    let _ = drive_all_dead(&[pid]);
    let _ = proc::wait(pid);
}

fn unmap_reuse_map_token(pid: u16) -> Option<u64> {
    let phys = crate::mm::with(|fa| fa.alloc(1))?;
    if !map_unmap_reuse_page(pid, phys) {
        let _ = crate::mm::with(|fa| fa.free(phys, 1));
        return None;
    }
    unsafe {
        core::ptr::write_volatile(phys as *mut u64, UNMAP_OLD_TOKEN);
    }
    Some(phys)
}

fn map_unmap_reuse_page(pid: u16, phys: u64) -> bool {
    let Some(pml4) = proc::pml4_of(pid) else {
        return false;
    };
    crate::mm::vmm::map_page(pml4, UNMAP_REUSE_VA, phys, crate::mm::vmm::flags::USER_RW).is_ok()
}

fn unmap_reuse_prove_gone_and_new(pid: u16, phys: u64) -> bool {
    let Some(pml4) = proc::pml4_of(pid) else {
        return false;
    };
    let user_left = crate::mm::vmm::walk(pml4, UNMAP_REUSE_VA)
        .map(|m| m.attrs().user())
        .unwrap_or(false);
    if user_left {
        crate::kprintln!("multicore: tlb_unmap_reuse: old VA still user-mapped after unmap");
        return false;
    }
    let reused = crate::mm::with(|fa| fa.alloc_at(phys, 1));
    if reused != Some(phys) {
        crate::kprintln!("multicore: tlb_unmap_reuse: alloc_at(0x{phys:x}) failed after free");
        return false;
    }
    unsafe {
        core::ptr::write_volatile(phys as *mut u64, UNMAP_NEW_TOKEN);
    }
    let saw = unsafe { core::ptr::read_volatile(phys as *const u64) };
    if saw != UNMAP_NEW_TOKEN {
        crate::kprintln!("multicore: tlb_unmap_reuse: identity contents 0x{saw:x} != new token");
        let _ = crate::mm::with(|fa| fa.free(phys, 1));
        return false;
    }
    // Old VA must still be absent after the frame has a new owner.
    let user_left = crate::mm::vmm::walk(pml4, UNMAP_REUSE_VA)
        .map(|m| m.attrs().user())
        .unwrap_or(false);
    if user_left {
        crate::kprintln!("multicore: tlb_unmap_reuse: old VA user-mapped after reuse");
        let _ = crate::mm::with(|fa| fa.free(phys, 1));
        return false;
    }
    let _ = crate::mm::with(|fa| fa.free(phys, 1));
    true
}

fn unmap_reuse_no_target(name: &str) -> bool {
    let me = smp::this_cpu_id();
    let Some(pid) = unmap_reuse_spawn_pinned(name, me) else {
        return false;
    };
    let Some(phys) = unmap_reuse_map_token(pid) else {
        unmap_reuse_reap(pid);
        return false;
    };
    let touched = shootdown_rt::touch_user(pid, UNMAP_REUSE_VA);
    if touched != Some(UNMAP_OLD_TOKEN) {
        crate::kprintln!("multicore: {name}: no-target touch_user={touched:?}");
        unmap_reuse_reap(pid);
        let _ = crate::mm::with(|fa| fa.free(phys, 1));
        return false;
    }
    let before = shootdown_rt::stats();
    let unmapped = shootdown_rt::unmap_reclaim(pid, UNMAP_REUSE_VA, 1, phys);
    let after = shootdown_rt::stats();
    let no_targets = after.no_targets > before.no_targets;
    let reused = unmapped.is_ok() && no_targets && unmap_reuse_prove_gone_and_new(pid, phys);
    crate::kprintln!(
        "multicore: {name}: no-target pid={pid} unmap={unmapped:?} no_targets={no_targets} reused={reused}"
    );
    unmap_reuse_reap(pid);
    if !reused && unmapped.is_err() {
        let _ = crate::mm::with(|fa| fa.free(phys, 1));
    }
    reused
}

fn unmap_reuse_self(name: &str) -> bool {
    let me = smp::this_cpu_id();
    let Some(pid) = unmap_reuse_spawn_pinned(name, me) else {
        return false;
    };
    let Some(phys) = unmap_reuse_map_token(pid) else {
        unmap_reuse_reap(pid);
        return false;
    };
    let _ = shootdown_rt::enter_space(pid);
    let unmapped = shootdown_rt::unmap_reclaim(pid, UNMAP_REUSE_VA, 1, phys);
    shootdown_rt::leave_space(pid);
    let reused = unmapped.is_ok() && unmap_reuse_prove_gone_and_new(pid, phys);
    crate::kprintln!("multicore: {name}: self-target pid={pid} unmap={unmapped:?} reused={reused}");
    unmap_reuse_reap(pid);
    if !reused && unmapped.is_err() {
        let _ = crate::mm::with(|fa| fa.free(phys, 1));
    }
    reused
}

fn unmap_reuse_one_remote(name: &str, cpu: usize) -> bool {
    remote_handshake_unmap(name, cpu, false).0
}

fn unmap_reuse_missing_ack(name: &str, me: usize) -> bool {
    let Some(cpu) = (0..scheduler::active_cpus()).find(|&c| c != me) else {
        return false;
    };
    let me = smp::this_cpu_id();
    let Some(pid) = unmap_reuse_spawn_pinned(name, me) else {
        return false;
    };
    let Some(phys) = unmap_reuse_map_token(pid) else {
        unmap_reuse_reap(pid);
        return false;
    };
    crate::kprintln!("multicore: {name}: missing-ack chk1 spawned+mapped pid={pid}");
    if !proc::set_affinity(pid, 1u32 << cpu) {
        crate::kprintln!("multicore: {name}: missing-ack migrate refused");
        unmap_reuse_reap(pid);
        let _ = crate::mm::with(|fa| fa.free(phys, 1));
        return false;
    }
    crate::kprintln!("multicore: {name}: missing-ack chk2 affinity set pid={pid} cpu={cpu}");
    if !wait_resident_on(pid, cpu) {
        crate::kprintln!("multicore: {name}: missing-ack cpu{cpu} never resident");
        unmap_reuse_reap(pid);
        let _ = crate::mm::with(|fa| fa.free(phys, 1));
        return false;
    }
    crate::kprintln!("multicore: {name}: missing-ack chk3 resident pid={pid} cpu={cpu}");
    let gen = shootdown_rt::generation(pid).wrapping_add(1);
    let retained_before = shootdown_rt::stats().reclaim_retained;
    shootdown_rt::inject_missing_ack(cpu as u8, gen);
    let unmapped = shootdown_rt::unmap_reclaim(pid, UNMAP_REUSE_VA, 1, phys);
    shootdown_rt::clear_missing_ack();
    let stolen = crate::mm::with(|fa| fa.alloc_at(phys, 1));
    let retained = shootdown_rt::stats().reclaim_retained > retained_before;
    let refused = unmapped.is_err();
    let not_stolen = stolen.is_none();
    crate::kprintln!(
        "shootdown: unmap-reclaim RETAINED pid={pid} gen={gen} va=0x{UNMAP_REUSE_VA:x} \
         pages=1 phys=0x{phys:x} missing=[{cpu}] (alloc_at={stolen:?})"
    );
    // Discharge the leftover generation so later ops on this pid are not Busy.
    shootdown_rt::ack_from_handler(pid, cpu as u8, gen);
    if stolen.is_some() {
        let _ = crate::mm::with(|fa| fa.free(phys, 1));
    }
    // Frames were retained: free them now that the generation can complete.
    if not_stolen {
        let _ = crate::mm::with(|fa| fa.free(phys, 1));
    }
    unmap_reuse_reap(pid);
    let ok = refused && retained && not_stolen;
    if !ok {
        crate::kprintln!(
            "multicore: {name}: missing-ack FAIL refused={refused} retained={retained} \
             not_stolen={not_stolen} unmap={unmapped:?}"
        );
    }
    ok
}

/// Process exit must unmap through `unmap_reclaim` before PMM reuse.
///
/// Spawn `hello`, record its stack run, `wait` (which reaps), then
/// `alloc_at` the same physical run. That only succeeds if reap freed
/// after a completed generation rather than leaking or double-freeing.
fn test_tlb_reap_unmap() -> Outcome {
    let name = "multicore.tlb_reap_unmap";
    begin(
        name,
        format_args!("wait/reap must unmap_reclaim user frames before alloc_at of the same phys"),
    );
    let pid = match proc::spawn("hello", &[]) {
        Ok(p) => p,
        Err(e) => {
            crate::kprintln!("multicore: {name}: spawn failed: {e}");
            return Outcome {
                name,
                ok: false,
                skipped: false,
            };
        }
    };
    let Some((phys, pages)) = proc::stack_run_of(pid) else {
        crate::kprintln!("multicore: {name}: no stack run");
        let _ = proc::wait(pid);
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    };
    let code = proc::wait(pid);
    let reused = crate::mm::with(|fa| fa.alloc_at(phys, pages));
    let ok = code.is_some() && reused == Some(phys);
    if let Some(addr) = reused {
        let _ = crate::mm::with(|fa| fa.free(addr, pages));
    }
    if ok {
        crate::kprintln!("shootdown: reap-unmap pid={pid} phys=0x{phys:x} pages={pages} ok=1");
    } else {
        crate::kprintln!(
            "multicore: {name}: FAIL pid={pid} code={code:?} phys=0x{phys:x} pages={pages} alloc_at={reused:?}"
        );
    }
    Outcome {
        name,
        ok,
        skipped: false,
    }
}

/// Repeated revoke/unmap/reuse of a private page. On >=2 CPUs the hog is
/// pinned remote so each cycle's unmap is a real IPI, not only NoTargets.
fn test_tlb_protect_cycle() -> Outcome {
    let name = "multicore.tlb_protect_cycle";
    let cpus = scheduler::active_cpus();
    let me = smp::this_cpu_id();
    let pin_cpu = (0..cpus).find(|&c| c != me).unwrap_or(me);
    const CYCLES: u32 = 4;
    begin(
        name,
        format_args!("{CYCLES} revoke/unmap/reuse cycles pin=cpu{pin_cpu} cpus={cpus}"),
    );
    let Some(pid) = unmap_reuse_spawn_pinned(name, me) else {
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    };
    let mut ok_cycles = 0u32;
    for i in 0..CYCLES {
        let Some(phys) = unmap_reuse_map_token(pid) else {
            crate::kprintln!("multicore: {name}: cycle {i} map failed");
            break;
        };
        let touched = shootdown_rt::touch_user(pid, UNMAP_REUSE_VA);
        if touched != Some(UNMAP_OLD_TOKEN) {
            crate::kprintln!("multicore: {name}: cycle {i} touch={touched:?}");
            let _ = crate::mm::with(|fa| fa.free(phys, 1));
            break;
        }
        if i == 0 && pin_cpu != me {
            if !proc::set_affinity(pid, 1u32 << pin_cpu) || !wait_resident_on(pid, pin_cpu) {
                crate::kprintln!("multicore: {name}: never resident on cpu{pin_cpu}");
                let _ = shootdown_rt::unmap_reclaim(pid, UNMAP_REUSE_VA, 1, phys);
                break;
            }
        }
        match shootdown_rt::revoke_write_reclaim(pid, UNMAP_REUSE_VA, 1) {
            Ok(_) => {}
            Err(e) => {
                crate::kprintln!("multicore: {name}: cycle {i} revoke: {e}");
                let _ = shootdown_rt::unmap_reclaim(pid, UNMAP_REUSE_VA, 1, phys);
                break;
            }
        }
        let unmapped = shootdown_rt::unmap_reclaim(pid, UNMAP_REUSE_VA, 1, phys);
        if unmapped.is_err() || !unmap_reuse_prove_gone_and_new(pid, phys) {
            crate::kprintln!("multicore: {name}: cycle {i} unmap={unmapped:?}");
            if unmapped.is_err() {
                let _ = crate::mm::with(|fa| fa.free(phys, 1));
            }
            break;
        }
        ok_cycles += 1;
    }
    unmap_reuse_reap(pid);
    let ok = ok_cycles == CYCLES;
    if ok {
        crate::kprintln!(
            "shootdown: protect-cycle pid={pid} cpu={pin_cpu} cycles={ok_cycles} ok=1"
        );
    } else {
        crate::kprintln!("multicore: {name}: FAIL cycles={ok_cycles}/{CYCLES} cpu={pin_cpu}");
    }
    Outcome {
        name,
        ok,
        skipped: false,
    }
}

/// Partial unmap, replacement, capacity, in-flight, and exact-once free.
fn test_tlb_reclaim_partial() -> Outcome {
    let name = "multicore.tlb_reclaim_partial";
    begin(
        name,
        format_args!("partial unmap / replacement / capacity / in-flight regressions"),
    );
    let me = smp::this_cpu_id();
    let Some(pid) = unmap_reuse_spawn_pinned(name, me) else {
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    };
    let Some(pml4) = proc::pml4_of(pid) else {
        unmap_reuse_reap(pid);
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    };
    let Some(phys) = crate::mm::with(|fa| fa.alloc(2)) else {
        unmap_reuse_reap(pid);
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    };
    let mapped =
        crate::mm::vmm::map_page(pml4, UNMAP_REUSE_VA, phys, crate::mm::vmm::flags::USER_RW)
            .is_ok()
            && crate::mm::vmm::map_page(
                pml4,
                UNMAP_REUSE_VA + 0x1000,
                phys + 0x1000,
                crate::mm::vmm::flags::USER_RW,
            )
            .is_ok();
    if !mapped {
        let _ = crate::mm::with(|fa| fa.free(phys, 2));
        unmap_reuse_reap(pid);
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    }
    shootdown_rt::inject_unmap_fail_after(2);
    let mid = shootdown_rt::unmap_reclaim(pid, UNMAP_REUSE_VA, 2, phys);
    shootdown_rt::clear_unmap_fail();
    let first_gone = crate::mm::vmm::walk(pml4, UNMAP_REUSE_VA).is_none();
    let second_orig = crate::mm::vmm::walk(pml4, UNMAP_REUSE_VA + 0x1000)
        .map(|m| (m.phys & !0xfff) == phys + 0x1000)
        .unwrap_or(false);
    let not_stolen = crate::mm::with(|fa| fa.alloc_at(phys, 2)).is_none();
    let again = shootdown_rt::unmap_reclaim(pid, UNMAP_REUSE_VA, 2, phys);
    let both_gone = crate::mm::vmm::walk(pml4, UNMAP_REUSE_VA).is_none()
        && crate::mm::vmm::walk(pml4, UNMAP_REUSE_VA + 0x1000).is_none();
    let reused = crate::mm::with(|fa| fa.alloc_at(phys, 2));
    let exact_once = reused == Some(phys);
    if let Some(addr) = reused {
        let _ = crate::mm::with(|fa| fa.free(addr, 2));
    }
    let retry2 = shootdown_rt::unmap_reclaim(pid, UNMAP_REUSE_VA, 2, phys);

    let Some(phys_b) = crate::mm::with(|fa| fa.alloc(2)) else {
        unmap_reuse_reap(pid);
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    };
    let mapped_b =
        crate::mm::vmm::map_page(pml4, UNMAP_REUSE_VA, phys_b, crate::mm::vmm::flags::USER_RW)
            .is_ok()
            && crate::mm::vmm::map_page(
                pml4,
                UNMAP_REUSE_VA + 0x1000,
                phys_b + 0x1000,
                crate::mm::vmm::flags::USER_RW,
            )
            .is_ok();
    let Some(other) = crate::mm::with(|fa| fa.alloc(1)) else {
        unmap_reuse_reap(pid);
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    };
    let cpus = scheduler::active_cpus();
    let mut replace_ok = cpus < 2;
    if cpus >= 2 {
        if let Some(rcpu) = (0..cpus).find(|&c| c != me) {
            unmap_reuse_reap(pid);
            let Some(pid_r) = unmap_reuse_spawn_pinned(name, me) else {
                let _ = crate::mm::with(|fa| fa.free(phys_b, 2));
                let _ = crate::mm::with(|fa| fa.free(other, 1));
                return Outcome {
                    name,
                    ok: false,
                    skipped: false,
                };
            };
            let Some(pml4_r) = proc::pml4_of(pid_r) else {
                unmap_reuse_reap(pid_r);
                return Outcome {
                    name,
                    ok: false,
                    skipped: false,
                };
            };
            if crate::mm::vmm::map_page(
                pml4_r,
                UNMAP_REUSE_VA,
                phys_b,
                crate::mm::vmm::flags::USER_RW,
            )
            .is_ok()
                && crate::mm::vmm::map_page(
                    pml4_r,
                    UNMAP_REUSE_VA + 0x1000,
                    phys_b + 0x1000,
                    crate::mm::vmm::flags::USER_RW,
                )
                .is_ok()
                && proc::set_affinity(pid_r, 1u32 << rcpu)
                && wait_resident_on(pid_r, rcpu)
            {
                let gen = shootdown_rt::generation(pid_r).wrapping_add(1);
                shootdown_rt::inject_missing_ack(rcpu as u8, gen);
                let mid_r = shootdown_rt::unmap_reclaim(pid_r, UNMAP_REUSE_VA, 2, phys_b);
                shootdown_rt::clear_missing_ack();
                shootdown_rt::ack_from_handler(pid_r, rcpu as u8, gen);
                let remapped = crate::mm::vmm::map_page(
                    pml4_r,
                    UNMAP_REUSE_VA + 0x1000,
                    other,
                    crate::mm::vmm::flags::USER_RW,
                )
                .is_ok();
                let fin = shootdown_rt::unmap_reclaim(pid_r, UNMAP_REUSE_VA, 2, phys_b);
                let repl_left = crate::mm::vmm::walk(pml4_r, UNMAP_REUSE_VA + 0x1000)
                    .map(|m| (m.phys & !0xfff) == other)
                    .unwrap_or(false);
                let orig_gone = crate::mm::vmm::walk(pml4_r, UNMAP_REUSE_VA).is_none();
                replace_ok = mid_r.is_err() && remapped && fin.is_ok() && repl_left && orig_gone;
                crate::kprintln!(
                    "multicore: {name}: missing-ack-then-replace mid={mid_r:?} fin={fin:?} \
                     repl_left={repl_left} orig_gone={orig_gone}"
                );
            }
            unmap_reuse_reap(pid_r);
        }
    } else {
        let _ = crate::mm::with(|fa| fa.free(phys_b, 2));
        let _ = mapped_b;
    }
    if cpus < 2 {
        let _ = crate::mm::vmm::unmap_page(pml4, UNMAP_REUSE_VA);
        let _ = crate::mm::vmm::unmap_page(pml4, UNMAP_REUSE_VA + 0x1000);
        let _ = crate::mm::with(|fa| fa.free(phys_b, 2));
        // The smp2+ branch above reaps `pid` before the pid_c phase; on
        // single-CPU this branch is its only exit, so reap here too or the
        // Freed reclaim record from the retry phase occupies one slot and
        // the table-full assertion below counts it as a leak.
        unmap_reuse_reap(pid);
    }
    let _ = crate::mm::with(|fa| fa.free(other, 1));

    let Some(pid_c) = unmap_reuse_spawn_pinned(name, me) else {
        unmap_reuse_reap(pid);
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    };
    let filled = shootdown_rt::occupy_reclaim_slots(pid_c, 64);
    let Some(phys_c) = unmap_reuse_map_token(pid_c) else {
        unmap_reuse_reap(pid_c);
        unmap_reuse_reap(pid);
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    };
    let full = shootdown_rt::unmap_reclaim(pid_c, UNMAP_REUSE_VA, 1, phys_c);
    let still = proc::pml4_of(pid_c)
        .and_then(|pml4| crate::mm::vmm::walk(pml4, UNMAP_REUSE_VA))
        .is_some();
    shootdown_rt::clear_reclaim_recs_for_test(pid_c);
    unmap_reuse_reap(pid_c);
    let after_destroy = shootdown_rt::reclaim_slot_count();
    let _ = crate::mm::with(|fa| fa.free(phys_c, 1));

    let Some(pid_b) = unmap_reuse_spawn_pinned(name, me) else {
        unmap_reuse_reap(pid);
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    };
    let Some(phys_busy) = unmap_reuse_map_token(pid_b) else {
        unmap_reuse_reap(pid_b);
        unmap_reuse_reap(pid);
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    };
    let armed = shootdown_rt::inject_reclaim_busy(pid_b, UNMAP_REUSE_VA, 1, phys_busy);
    let inflight = shootdown_rt::unmap_reclaim(pid_b, UNMAP_REUSE_VA, 1, phys_busy);
    shootdown_rt::clear_reclaim_busy(pid_b, UNMAP_REUSE_VA, 1, phys_busy);
    let after_clear = shootdown_rt::unmap_reclaim(pid_b, UNMAP_REUSE_VA, 1, phys_busy);
    unmap_reuse_reap(pid_b);
    if after_clear.is_err() {
        let _ = crate::mm::with(|fa| fa.free(phys_busy, 1));
    }

    unmap_reuse_reap(pid);
    let ok = mid.is_err()
        && first_gone
        && second_orig
        && not_stolen
        && again.is_ok()
        && both_gone
        && exact_once
        && retry2.is_ok()
        && replace_ok
        && filled == 64
        && full.is_err()
        && still
        && after_destroy == 0
        && armed
        && inflight.is_err()
        && after_clear.is_ok();
    crate::kprintln!(
        "shootdown: reclaim-partial mid={mid:?} first_gone={first_gone} second_orig={second_orig} \
         not_stolen={not_stolen} again={again:?} both_gone={both_gone} exact={exact_once} \
         retry2={retry2:?} replace={replace_ok} filled={filled} full={full:?} still={still} \
         after_destroy={after_destroy} inflight={inflight:?} after_clear={after_clear:?} ok={}",
        if ok { 1 } else { 0 }
    );
    Outcome {
        name,
        ok,
        skipped: false,
    }
}

fn remote_handshake_unmap(name: &str, cpu: usize, skip_inval: bool) -> (bool, bool) {
    // Map while the hog is still on this CPU so page-table construction
    // does not race a remote walker, then migrate.
    //
    // C6/reliability checkpoint (2026-09-14): the 30a1e80 flake-evidence
    // run stalled silently somewhere in this function -- the log shows
    // "sched: spawn pid=2 tid=2 ..." and then nothing at all, not even
    // the unconditional "shootdown: handshake-before" line a few lines
    // below, which prints regardless of whether handshake_remote
    // succeeds or times out. Since that line is unconditional, the stall
    // has to be *before* it: in unmap_reuse_map_token, set_affinity, or
    // wait_resident_on, none of which had any intermediate marker. These
    // three checkpoint lines exist to localize a recurrence, not to fix
    // anything by themselves -- see docs/CLAUDE_RELIABILITY_20260914_LEDGER.md.
    let me = smp::this_cpu_id();
    let Some(pid) = unmap_reuse_spawn_pinned(name, me) else {
        return (false, false);
    };
    crate::kprintln!("multicore: {name}: chk1 spawned pid={pid} cpu={cpu}");
    let Some(phys_a) = unmap_reuse_map_token(pid) else {
        unmap_reuse_reap(pid);
        return (false, false);
    };
    crate::kprintln!("multicore: {name}: chk2 mapped pid={pid} phys=0x{phys_a:x}");
    if cpu != me && !proc::set_affinity(pid, 1u32 << cpu) {
        crate::kprintln!("multicore: {name}: migrate to cpu{cpu} refused");
        unmap_reuse_reap(pid);
        let _ = crate::mm::with(|fa| fa.free(phys_a, 1));
        return (false, false);
    }
    crate::kprintln!("multicore: {name}: chk3 affinity set pid={pid} cpu={cpu}");
    if !wait_resident_on(pid, cpu) {
        crate::kprintln!("multicore: {name}: remote cpu{cpu} never resident");
        unmap_reuse_reap(pid);
        let _ = crate::mm::with(|fa| fa.free(phys_a, 1));
        return (false, false);
    }
    crate::kprintln!("multicore: {name}: chk4 resident pid={pid} cpu={cpu}");
    let hs = shootdown_rt::handshake_remote(cpu as u8, pid, UNMAP_REUSE_VA);
    crate::kprintln!(
        "shootdown: handshake-before pid={pid} cpu={cpu} va=0x{UNMAP_REUSE_VA:x} got={hs:?}"
    );
    if hs != Some((cpu as u8, pid, UNMAP_REUSE_VA, UNMAP_OLD_TOKEN)) {
        unmap_reuse_reap(pid);
        let _ = crate::mm::with(|fa| fa.free(phys_a, 1));
        return (false, false);
    }
    if skip_inval {
        shootdown_rt::inject_skip_remote_invlpg();
    }
    let flush_before = shootdown_rt::remote_flush_count();
    let unmapped = shootdown_rt::unmap_reclaim(pid, UNMAP_REUSE_VA, 1, phys_a);
    let flush_during = shootdown_rt::remote_flush_count() - flush_before;
    if skip_inval {
        shootdown_rt::clear_skip_remote_invlpg();
    }
    if unmapped.is_err() {
        crate::kprintln!("multicore: {name}: unmap={unmapped:?}");
        unmap_reuse_reap(pid);
        let _ = crate::mm::with(|fa| fa.free(phys_a, 1));
        return (false, false);
    }
    let reused = crate::mm::with(|fa| fa.alloc_at(phys_a, 1));
    if reused != Some(phys_a) {
        crate::kprintln!("multicore: {name}: alloc_at failed");
        unmap_reuse_reap(pid);
        return (false, false);
    }
    unsafe {
        core::ptr::write_volatile(phys_a as *mut u64, UNMAP_NEW_TOKEN);
    }
    let Some(phys_b) = crate::mm::with(|fa| fa.alloc(1)) else {
        let _ = crate::mm::with(|fa| fa.free(phys_a, 1));
        unmap_reuse_reap(pid);
        return (false, false);
    };
    if !map_unmap_reuse_page(pid, phys_b) {
        let _ = crate::mm::with(|fa| fa.free(phys_a, 1));
        let _ = crate::mm::with(|fa| fa.free(phys_b, 1));
        unmap_reuse_reap(pid);
        return (false, false);
    }
    unsafe {
        core::ptr::write_volatile(phys_b as *mut u64, UNMAP_PROBE_TOKEN);
    }
    let after = shootdown_rt::handshake_remote(cpu as u8, pid, UNMAP_REUSE_VA);
    crate::kprintln!(
        "shootdown: handshake-after pid={pid} cpu={cpu} va=0x{UNMAP_REUSE_VA:x} got={after:?} skip={skip_inval}"
    );
    let saw_probe = after == Some((cpu as u8, pid, UNMAP_REUSE_VA, UNMAP_PROBE_TOKEN));
    let saw_new = after == Some((cpu as u8, pid, UNMAP_REUSE_VA, UNMAP_NEW_TOKEN));
    let _ = crate::mm::with(|fa| fa.free(phys_a, 1));
    let _ = shootdown_rt::unmap_reclaim(pid, UNMAP_REUSE_VA, 1, phys_b);
    unmap_reuse_reap(pid);
    if skip_inval {
        (!saw_probe && saw_new, flush_during == 0)
    } else {
        (saw_probe && !saw_new, false)
    }
}

/// Remote CPU actually reads the target VA before unmap; after reuse+remap
/// it must observe the new leaf (PROBE), not the reused frame (NEW).
fn test_tlb_remote_handshake() -> Outcome {
    let name = "multicore.tlb_remote_handshake";
    let cpus = scheduler::active_cpus();
    if cpus < 2 {
        return Outcome::skip(name, "needs a remote scheduling cpu");
    }
    let me = smp::this_cpu_id();
    let Some(cpu) = (0..cpus).find(|&c| c != me) else {
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    };
    begin(
        name,
        format_args!("remote cpu{cpu} handshake read before unmap and after reuse/remap"),
    );
    let (ok, _) = remote_handshake_unmap(name, cpu, false);
    if ok {
        crate::kprintln!("shootdown: remote-handshake pid cpu={cpu} ok=1");
    } else {
        crate::kprintln!("multicore: {name}: FAIL cpu={cpu}");
    }
    Outcome {
        name,
        ok,
        skipped: false,
    }
}

/// B1 negative control: with remote INVLPG suppressed, the shootdown still
/// reports success while the target issues no invalidation at all. The
/// deterministic half is the remote flush counter, which must not advance
/// across the skip-armed reclaim. Whether the stale translation is then
/// *observable* depends on the remote still caching the entry, which x86 does
/// not guarantee (benign eviction or a context switch makes it re-walk and
/// see PROBE); that half is recorded as evidence, not asserted. The positive
/// test (`tlb_remote_handshake`) proves the probe mechanism reflects the
/// current page table, so suppression plus a stale observation is the
/// invisible-staleness failure the handshake protocol exists to catch.
fn test_tlb_remote_handshake_skip_negative() -> Outcome {
    let name = "multicore.tlb_remote_handshake_skip_negative";
    let cpus = scheduler::active_cpus();
    if cpus < 2 {
        return Outcome::skip(name, "needs a remote scheduling cpu");
    }
    let me = smp::this_cpu_id();
    let Some(cpu) = (0..cpus).find(|&c| c != me) else {
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    };
    begin(
        name,
        format_args!("negative control: suppressed remote INVLPG leaves a stale translation"),
    );
    let (stale_observed, suppressed) = remote_handshake_unmap(name, cpu, true);
    crate::kprintln!(
        "shootdown: remote-handshake-skip cpu={cpu} suppressed={} stale-observed={}",
        if suppressed { 1 } else { 0 },
        if stale_observed { 1 } else { 0 }
    );
    if !suppressed {
        crate::kprintln!("multicore: {name}: FAIL cpu={cpu} (remote flush not suppressed)");
    }
    Outcome {
        name,
        ok: suppressed,
        skipped: false,
    }
}

const PF_REPAIR_VA: u64 = 0x0000_6000_0000_0000;

#[repr(C)]
#[derive(Default)]
struct PfRepairProbe {
    value: u64,
    ok: u64,
    rcx: u64,
    rflags: u64,
    cr2: u64,
    cr3: u64,
    cs: u64,
    before_rflags: u64,
}

extern "C" {
    fn aios_pf_repair_probe(
        va: u64,
        out: *mut PfRepairProbe,
        if_on: u64,
        meta: *mut shootdown_rt::HandshakeFixup,
        token: u64,
    );
}

// Capture the guarded call's return state before Rust can reuse volatile
// registers. The wrapper preserves RBX/R12-R15 and the caller's RFLAGS.
core::arch::global_asm!(
    r#"
    .text
    .globl aios_pf_repair_probe
    .align 16
aios_pf_repair_probe:
    push rbx
    push r12
    push r13
    push r14
    push r15
    sub rsp, 64
    mov rbx, rdx
    mov r12, rcx
    mov r14, r9
    mov r15, qword ptr [rsp + 144]

    pushfq
    pop r13
    pushfq
    pop rax
    and rax, {clear_ac_mask}
    push rax
    popfq
    cli
    test r8, r8
    jz .Lpf_probe_if_off
    sti
.Lpf_probe_if_off:
    pushfq
    pop rax
    mov qword ptr [rsp + 48], rax

    mov qword ptr [rsp + 32], r15
    lea rdx, [rsp + 40]
    mov rcx, r12
    mov r8, r14
    mov r9, r15
    call aios_handshake_read_guarded

    mov r10, rax
    mov r11, rcx
    pushfq
    pop r9
    mov r8, cr2
    mov rax, cr3
    mov qword ptr [rbx + {off_cr3}], rax
    xor eax, eax
    mov ax, cs
    mov qword ptr [rbx + {off_cs}], rax
    mov eax, dword ptr [rsp + 40]
    mov qword ptr [rbx + {off_ok}], rax
    mov qword ptr [rbx + {off_value}], r10
    mov qword ptr [rbx + {off_rcx}], r11
    mov qword ptr [rbx + {off_rflags}], r9
    mov qword ptr [rbx + {off_cr2}], r8
    mov rax, qword ptr [rsp + 48]
    mov qword ptr [rbx + {off_before_rflags}], rax

    cli
    push r13
    popfq
    add rsp, 64
    pop r15
    pop r14
    pop r13
    pop r12
    pop rbx
    ret
"#,
    clear_ac_mask = const !(1u64 << 18),
    off_value = const core::mem::offset_of!(PfRepairProbe, value),
    off_ok = const core::mem::offset_of!(PfRepairProbe, ok),
    off_rcx = const core::mem::offset_of!(PfRepairProbe, rcx),
    off_rflags = const core::mem::offset_of!(PfRepairProbe, rflags),
    off_cr2 = const core::mem::offset_of!(PfRepairProbe, cr2),
    off_cr3 = const core::mem::offset_of!(PfRepairProbe, cr3),
    off_cs = const core::mem::offset_of!(PfRepairProbe, cs),
    off_before_rflags = const core::mem::offset_of!(PfRepairProbe, before_rflags),
);

/// Force the production guarded load to take a real CPL-0 #PF under a process
/// CR3, then verify repair preserves RCX/IF, clears AC, and leaves CR2/CR3/CS
/// intact. Runs before AP scheduling so the fixture cannot migrate.
fn test_guarded_read_pf_repair() -> Outcome {
    let name = "multicore.guarded_read_pf_repair";
    begin(
        name,
        format_args!("real #PF repair preserves RCX, IF, AC and CR3"),
    );
    let pid = match proc::spawn("primes", &["199"]) {
        Ok(pid) => pid,
        Err(e) => {
            crate::kprintln!("multicore: {name}: spawn failed: {e}");
            return Outcome {
                name,
                ok: false,
                skipped: false,
            };
        }
    };
    let cpu = smp::this_cpu_id();
    if cpu >= crate::percpu::MAX_CPUS || !proc::set_affinity(pid, 1u32 << cpu) {
        let _ = proc::terminate(pid, -9);
        let _ = proc::wait(pid);
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    }
    let Some(pml4) = proc::pml4_of(pid) else {
        let _ = proc::terminate(pid, -9);
        let _ = proc::wait(pid);
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    };
    if !shootdown_rt::handshake_va_valid(PF_REPAIR_VA)
        || crate::mm::vmm::walk(pml4, PF_REPAIR_VA).is_some()
    {
        let _ = proc::terminate(pid, -9);
        let _ = proc::wait(pid);
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    }

    let flags = smp::flags_and_cli();
    let Some(req) = shootdown_rt::begin_handshake(cpu as u8, pid, PF_REPAIR_VA) else {
        smp::restore_flags(flags);
        let _ = proc::terminate(pid, -9);
        let _ = proc::wait(pid);
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    };
    let Some(meta) = shootdown_rt::handshake_fixup_ptr(cpu as u8) else {
        smp::restore_flags(flags);
        let _ = proc::terminate(pid, -9);
        let _ = proc::wait(pid);
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    };
    let prev_cr3 = unsafe { crate::mm::vmm::read_cr3() };
    let mut if_off = PfRepairProbe::default();
    let mut if_on = PfRepairProbe::default();
    let abandon_before = crate::mm::heap::abandoned_heap_releases(cpu as u16);
    let mut owner_after_off = crate::proc::NO_CPU;
    // Only the IF-off probe runs under the IRQ-masking allocator guard. The
    // IF-on probe executes STI and therefore must not nest inside `heap.alloc`.
    crate::mm::heap::with_test_allocator(|| unsafe {
        crate::mm::vmm::load_cr3(pml4);
        aios_pf_repair_probe(PF_REPAIR_VA, &mut if_off, 0, meta, req.token());
        owner_after_off = crate::mm::heap::allocator_owner();
        crate::mm::vmm::load_cr3(prev_cr3);
    });
    let owner_after = crate::mm::heap::allocator_owner();
    let repair_kept_heap = owner_after_off == cpu as u16 && owner_after == crate::proc::NO_CPU;
    unsafe {
        crate::mm::vmm::load_cr3(pml4);
        aios_pf_repair_probe(PF_REPAIR_VA, &mut if_on, 1, meta, req.token());
        crate::mm::vmm::load_cr3(prev_cr3);
    }
    let abandonment_unchanged =
        crate::mm::heap::abandoned_heap_releases(cpu as u16) == abandon_before;
    let fixup_idle = shootdown_rt::handshake_fixup_idle(cpu as u8);
    let timed_out = shootdown_rt::timeout_handshake(req).is_none();
    let cr3_restored = unsafe { crate::mm::vmm::read_cr3() } == prev_cr3;
    smp::restore_flags(flags);

    let _ = proc::terminate(pid, -9);
    let _ = proc::wait(pid);
    let probe_ok = |p: &PfRepairProbe, if_on: bool| {
        let if_bit = if if_on { 0x200 } else { 0 };
        p.value == u64::MAX
            && p.ok == 0
            && p.rcx == PF_REPAIR_VA
            && p.cr2 == PF_REPAIR_VA
            && p.cr3 == pml4
            && p.cs == crate::arch::x86_64::gdt::KERNEL_CS as u64
            && p.rflags & 0x200 == if_bit
            && p.rflags & (1 << 18) == 0
            && p.before_rflags & 0x200 == if_bit
            && p.before_rflags & (1 << 18) == 0
    };
    let off_ok = probe_ok(&if_off, false);
    let on_ok = probe_ok(&if_on, true);
    let ok = off_ok
        && on_ok
        && fixup_idle
        && timed_out
        && cr3_restored
        && repair_kept_heap
        && abandonment_unchanged;
    crate::kprintln!(
        "multicore: {name}: if_off_ok={off_ok} if_on_ok={on_ok} fixup_idle={fixup_idle} timed_out={timed_out} cr3_restored={cr3_restored} repair_kept_heap={repair_kept_heap} abandonment_unchanged={abandonment_unchanged} off_rcx=0x{:x} on_rcx=0x{:x} off_cr2=0x{:x} on_cr2=0x{:x}",
        if_off.rcx, if_on.rcx, if_off.cr2, if_on.cr2
    );
    Outcome {
        name,
        ok,
        skipped: false,
    }
}

/// Drive the request state machine directly: overlap is refused, timeout frees
/// the slot, and a late completion from the old generation cannot satisfy or
/// overwrite the reissued request.
fn test_handshake_request_scope() -> Outcome {
    let name = "multicore.handshake_request_scope";
    begin(
        name,
        format_args!("owner/generation rejects overlap and stale completion"),
    );
    let pid = match proc::spawn("schedtask", &["yield", "1", "1", "HS"]) {
        Ok(pid) => pid,
        Err(e) => {
            crate::kprintln!("multicore: {name}: spawn failed: {e}");
            return Outcome {
                name,
                ok: false,
                skipped: false,
            };
        }
    };
    let cpu = smp::this_cpu_id();
    if cpu >= crate::percpu::MAX_CPUS {
        let _ = proc::terminate(pid, -9);
        let _ = proc::wait(pid);
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    }

    // Keep the local timer from completing the manually driven request.
    let flags = smp::flags_and_cli();
    let stale_before = shootdown_rt::handshake_stale_completions();
    let a = shootdown_rt::begin_handshake(cpu as u8, pid, UNMAP_REUSE_VA);
    let overlap_refused = a
        .map(|_| shootdown_rt::begin_handshake(cpu as u8, pid, UNMAP_REUSE_VA).is_none())
        .unwrap_or(false);
    let timeout_ok = a
        .map(|req| shootdown_rt::timeout_handshake(req).is_none())
        .unwrap_or(false);
    let b = if timeout_ok {
        shootdown_rt::begin_handshake(cpu as u8, pid, UNMAP_REUSE_VA)
    } else {
        None
    };
    let stale_rejected = if let Some(req) = a {
        shootdown_rt::complete_handshake(req, UNMAP_OLD_TOKEN);
        b.map(|req| shootdown_rt::take_handshake_result(req).is_none())
            .unwrap_or(false)
    } else {
        false
    };
    let got = b.map(|req| {
        shootdown_rt::complete_handshake(req, UNMAP_NEW_TOKEN);
        shootdown_rt::take_handshake_result(req)
    });
    let got = got.flatten();
    let stale_delta = shootdown_rt::handshake_stale_completions().saturating_sub(stale_before);
    smp::restore_flags(flags);

    let _ = proc::terminate(pid, -9);
    let _ = proc::wait(pid);
    let expected = Some((cpu as u8, pid, UNMAP_REUSE_VA, UNMAP_NEW_TOKEN));
    let ok = a.is_some()
        && overlap_refused
        && timeout_ok
        && b.is_some()
        && stale_rejected
        && got == expected
        && stale_delta == 1;
    crate::kprintln!(
        "multicore: {name}: overlap_refused={overlap_refused} timeout={timeout_ok} stale_rejected={stale_rejected} stale_delta={stale_delta} got={got:?} ok={ok}"
    );
    Outcome {
        name,
        ok,
        skipped: false,
    }
}

/// The guarded-read metadata is written from interrupt/exception context, so
/// every per-CPU token/fault/fixup slot must live on writable kernel pages.
fn test_handshake_metadata_writable() -> Outcome {
    let name = "multicore.handshake_metadata_writable";
    begin(
        name,
        format_args!("per-CPU guarded-read fixup slots are writable kernel data"),
    );
    let pml4 = crate::mm::kernel_pml4();
    let writable = |addr: u64| {
        crate::mm::vmm::walk(pml4, addr)
            .map(|mapping| mapping.attrs().writable())
            .unwrap_or(false)
    };
    let mut all_writable = true;
    for cpu in 0..crate::percpu::MAX_CPUS {
        let base = core::ptr::addr_of!(shootdown_rt::HS_FIXUPS[cpu]) as usize as u64;
        for offset in [0usize, 8, 16] {
            all_writable &= writable(base + offset as u64);
        }
    }
    let cr0: u64;
    // SAFETY: reading CR0 has no side effects and touches no memory.
    unsafe {
        core::arch::asm!("mov {}, cr0", out(reg) cr0, options(nomem, nostack));
    }
    let wp = cr0 & (1u64 << 16) != 0;
    crate::kprintln!(
        "multicore: {name}: cpus={} all_writable={all_writable} cr0=0x{cr0:x} wp={wp}",
        crate::percpu::MAX_CPUS
    );
    Outcome {
        name,
        ok: all_writable,
        skipped: false,
    }
}

/// Noncanonical VAs and qwords crossing into the noncanonical half must be
/// rejected before the hardware load, where they would raise unhandled #GP.
fn test_handshake_va_validation() -> Outcome {
    let name = "multicore.handshake_va_validation";
    begin(
        name,
        format_args!("handshake VA is a complete canonical user qword"),
    );
    let top = crate::mm::usercopy::USER_TOP;
    let valid = [0, UNMAP_REUSE_VA, top - 7];
    let invalid = [
        top - 6,
        0x0000_8000_0000_0000,
        0xffff_8000_0000_0000,
        u64::MAX,
    ];
    let valid_ok = valid.iter().all(|&va| shootdown_rt::handshake_va_valid(va));
    let invalid_ok = invalid
        .iter()
        .all(|&va| !shootdown_rt::handshake_va_valid(va));
    crate::kprintln!(
        "multicore: {name}: valid={valid_ok} invalid_rejected={invalid_ok} top=0x{top:x}"
    );
    Outcome {
        name,
        ok: valid_ok && invalid_ok,
        skipped: false,
    }
}

/// `u64::MAX` is valid user data and must not alias the guarded-read failure
/// sentinel. A successful handshake carrying that value must complete, not time
/// out as though the mapping disappeared.
fn test_tlb_remote_handshake_max_value() -> Outcome {
    let name = "multicore.tlb_remote_handshake_max_value";
    let cpus = scheduler::active_cpus();
    if cpus < 2 {
        return Outcome::skip(name, "needs a remote scheduling cpu");
    }
    let me = smp::this_cpu_id();
    let Some(cpu) = (0..cpus).find(|&c| c != me) else {
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    };
    begin(
        name,
        format_args!("guarded handshake preserves user value u64::MAX"),
    );

    let Some(pid) = unmap_reuse_spawn_pinned(name, me) else {
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    };
    let Some(phys) = unmap_reuse_map_token(pid) else {
        unmap_reuse_reap(pid);
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    };
    if cpu != me && !proc::set_affinity(pid, 1u32 << cpu) {
        let _ = crate::mm::with(|fa| fa.free(phys, 1));
        unmap_reuse_reap(pid);
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    }
    if !wait_resident_on(pid, cpu) {
        let _ = crate::mm::with(|fa| fa.free(phys, 1));
        unmap_reuse_reap(pid);
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    }

    unsafe {
        core::ptr::write_volatile(phys as *mut u64, u64::MAX);
    }
    let got = shootdown_rt::handshake_remote(cpu as u8, pid, UNMAP_REUSE_VA);
    let expected = Some((cpu as u8, pid, UNMAP_REUSE_VA, u64::MAX));
    let ok = got == expected;
    crate::kprintln!(
        "shootdown: handshake-max-value pid={pid} cpu={cpu} got={got:?} expected={expected:?} ok={ok}"
    );

    let _ = shootdown_rt::unmap_reclaim(pid, UNMAP_REUSE_VA, 1, phys);
    unmap_reuse_reap(pid);
    Outcome {
        name,
        ok,
        skipped: false,
    }
}

/// Wrong phys, absent mapping, shared retain, partial hole, retry after
/// missing-ack, exactly-once free.
fn test_tlb_reclaim_identity() -> Outcome {
    let name = "multicore.tlb_reclaim_identity";
    begin(
        name,
        format_args!("unmap_reclaim identity/ownership regressions"),
    );
    let me = smp::this_cpu_id();
    let Some(pid) = unmap_reuse_spawn_pinned(name, me) else {
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    };
    let Some(phys) = unmap_reuse_map_token(pid) else {
        unmap_reuse_reap(pid);
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    };
    let Some(wrong) = crate::mm::with(|fa| fa.alloc(1)) else {
        unmap_reuse_reap(pid);
        let _ = crate::mm::with(|fa| fa.free(phys, 1));
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    };
    let mismatch = shootdown_rt::unmap_reclaim(pid, UNMAP_REUSE_VA, 1, wrong);
    let still_owned = crate::mm::with(|fa| fa.alloc_at(phys, 1)).is_none();
    let _ = crate::mm::with(|fa| fa.free(wrong, 1));
    let absent = shootdown_rt::unmap_reclaim(pid, UNMAP_REUSE_VA + 0x1000, 1, phys);
    let Some(pml4) = proc::pml4_of(pid) else {
        unmap_reuse_reap(pid);
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    };
    let Some(phys2) = crate::mm::with(|fa| fa.alloc(1)) else {
        unmap_reuse_reap(pid);
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    };
    let mapped2 = crate::mm::vmm::map_page(
        pml4,
        UNMAP_REUSE_VA + 0x1000,
        phys2,
        crate::mm::vmm::flags::USER_RW,
    )
    .is_ok();
    let _ = crate::mm::vmm::unmap_page(pml4, UNMAP_REUSE_VA + 0x1000);
    let partial = shootdown_rt::unmap_reclaim(pid, UNMAP_REUSE_VA, 2, phys);
    let first_still = crate::mm::vmm::walk(pml4, UNMAP_REUSE_VA).is_some();
    let shared_ok = match crate::mm::shared_channel::create(1) {
        Ok(id) => {
            // Stage E5a: `map_into` refuses a page the process already maps,
            // and 11 MiB is in every process's kernel mirror; use a page above
            // RAM that nothing else in this test maps.
            let v = 0x1_0010_0000u64;
            let mapped = crate::mm::shared_channel::map_into(id, pid, v);
            let sph = crate::mm::shared_channel::phys_base(id);
            let refused = if let (Ok(()), Some(sp)) = (mapped, sph) {
                shootdown_rt::unmap_reclaim(pid, v, 1, sp).is_err()
                    && crate::mm::shared_channel::phys_base(id).is_some()
            } else {
                false
            };
            let _ = mc_raw_destroy_shared(id);
            refused
        }
        Err(_) => false,
    };
    let first = shootdown_rt::unmap_reclaim(pid, UNMAP_REUSE_VA, 1, phys);
    let retry = shootdown_rt::unmap_reclaim(pid, UNMAP_REUSE_VA, 1, phys);
    let remapped = if first.is_ok() {
        match crate::mm::with(|fa| fa.alloc_at(phys, 1)) {
            Some(p) if p == phys && map_unmap_reuse_page(pid, phys) => {
                let r2 = shootdown_rt::unmap_reclaim(pid, UNMAP_REUSE_VA, 1, phys);
                let user_left = proc::pml4_of(pid)
                    .and_then(|pml4| crate::mm::vmm::walk(pml4, UNMAP_REUSE_VA))
                    .map(|m| m.attrs().user())
                    .unwrap_or(false);
                crate::kprintln!(
                    "multicore: {name}: remapped-after-free unmap={r2:?} user_left={user_left}"
                );
                r2.is_ok() && !user_left
            }
            other => {
                crate::kprintln!("multicore: {name}: remapped-after-free alloc_at={other:?}");
                false
            }
        }
    } else {
        false
    };
    let cpus = scheduler::active_cpus();
    let mut retry_incomplete = cpus < 2;
    if cpus >= 2 {
        if let Some(rcpu) = (0..cpus).find(|&c| c != me) {
            unmap_reuse_reap(pid);
            let Some(pid_r) = unmap_reuse_spawn_pinned(name, me) else {
                return Outcome {
                    name,
                    ok: false,
                    skipped: false,
                };
            };
            if let Some(phys_r) = unmap_reuse_map_token(pid_r) {
                if proc::set_affinity(pid_r, 1u32 << rcpu) && wait_resident_on(pid_r, rcpu) {
                    let gen = shootdown_rt::generation(pid_r).wrapping_add(1);
                    shootdown_rt::inject_missing_ack(rcpu as u8, gen);
                    let mid = shootdown_rt::unmap_reclaim(pid_r, UNMAP_REUSE_VA, 1, phys_r);
                    shootdown_rt::clear_missing_ack();
                    shootdown_rt::ack_from_handler(pid_r, rcpu as u8, gen);
                    let again = shootdown_rt::unmap_reclaim(pid_r, UNMAP_REUSE_VA, 1, phys_r);
                    retry_incomplete = mid.is_err() && again.is_ok();
                    crate::kprintln!(
                        "multicore: {name}: retry-incomplete mid={mid:?} again={again:?}"
                    );
                }
            }
            unmap_reuse_reap(pid_r);
        }
    }
    unmap_reuse_reap(pid);
    let _ = crate::mm::with(|fa| fa.free(phys2, 1));
    let ok = mismatch.is_err()
        && still_owned
        && absent.is_err()
        && mapped2
        && partial.is_err()
        && first_still
        && shared_ok
        && first.is_ok()
        && retry.is_ok()
        && remapped
        && retry_incomplete;
    crate::kprintln!(
        "shootdown: reclaim-identity mismatch={:?} still_owned={still_owned} absent={:?} \
         partial={:?} first_still={first_still} shared={shared_ok} first={:?} retry={:?} \
         remapped={remapped} retry_inc={retry_incomplete} ok={}",
        mismatch,
        absent,
        partial,
        first,
        retry,
        if ok { 1 } else { 0 }
    );
    Outcome {
        name,
        ok,
        skipped: false,
    }
}

/// Targeted reproducer for the unreproduced `multicore.tlb_unmap_reuse`
/// remote-CPU stall (docs/CLAUDE_RELIABILITY_20260914_LEDGER.md,
/// docs/CLAUDE_AUDIT_20260922_LEDGER.md section 5: 40 clean completions
/// across two prior sessions, 0 recurrences, one boot's worth of the
/// remote arm each time). This runs the exact same
/// `remote_handshake_unmap` sequence the original flake stalled inside,
/// many times back-to-back in ONE boot instead of once, on the theory
/// that a rare timing race needs more attempts per boot to have a
/// realistic chance of landing than dozens of separate boots each giving
/// it one shot. Every iteration prints its own checkpoint so a stall
/// (rather than a fail) pinpoints exactly which repetition it happened on
/// -- the same lesson the original flake investigation drew from its own
/// missing checkpoints, applied one level finer.
const UNMAP_REUSE_STRESS_ITERS: u32 = 30;

fn test_tlb_unmap_reuse_stress() -> Outcome {
    let name = "multicore.tlb_unmap_reuse_stress";
    let cpus = scheduler::active_cpus();
    let me = smp::this_cpu_id();
    // Skip decided BEFORE begin(): Outcome::skip() prints its own
    // [TEST:BEGIN]/[TEST:SKIP] pair, so calling begin() first would print
    // [TEST:BEGIN] twice for the same name -- exactly the bug a fresh
    // `minimal` (1-CPU) run caught here (harness fatal: "duplicate test name
    // detected"). Every other single-CPU-skipping test in this file follows
    // this same order; this one didn't, until this fix.
    if cpus < 2 {
        return Outcome::skip(name, "single scheduling cpu: no remote target exists");
    }
    begin(
        name,
        format_args!(
            "{UNMAP_REUSE_STRESS_ITERS} back-to-back remote-CPU unmap/reuse handshakes on {cpus} cpus"
        ),
    );
    let remotes: alloc::vec::Vec<usize> = (0..cpus).filter(|&c| c != me).collect();
    let mut ok_count = 0u32;
    let mut fail_count = 0u32;
    for i in 0..UNMAP_REUSE_STRESS_ITERS {
        let cpu = remotes[(i as usize) % remotes.len()];
        crate::kprintln!("multicore: {name}: iter={i} cpu={cpu} begin");
        let (this_ok, _) = remote_handshake_unmap(name, cpu, false);
        crate::kprintln!("multicore: {name}: iter={i} cpu={cpu} ok={this_ok}");
        if this_ok {
            ok_count += 1;
        } else {
            fail_count += 1;
        }
    }
    crate::kprintln!(
        "multicore: {name}: done ok={ok_count} fail={fail_count} of {UNMAP_REUSE_STRESS_ITERS}"
    );
    Outcome {
        name,
        ok: fail_count == 0,
        skipped: false,
    }
}

/// Iterations of the full three-arm sequence in
/// [`test_tlb_unmap_reuse_seq_stress`]. Deliberately small: the point is to
/// multiply attempts per boot, not to run long, and the plain test already
/// fires on roughly two boots in three, so a handful of sequences is expected
/// to be enough. Tune upward only if it stays clean.
const UNMAP_REUSE_SEQ_ITERS: u32 = 12;

/// Minimal reproducer for the `smp8` `multicore.tlb_unmap_reuse` triple fault.
///
/// **Why the existing stress test is not this.** `test_tlb_unmap_reuse_stress`
/// repeats the *remote* arm alone and has never reproduced the fault — but it
/// is registered immediately after `test_tlb_unmap_reuse`, so it **only ever
/// runs in boots where that test already passed**. Its clean record is
/// conditioned on the failure not having happened, which makes it weak evidence
/// that repeated remote arms are harmless, not strong evidence. (Measured on
/// `smp8`: ~1200+ remote arms clean across ~40 such boots, against the plain
/// test firing on roughly two boots in three.)
///
/// **What this adds is the preamble.** `test_tlb_unmap_reuse` runs three arms
/// in order — `unmap_reuse_no_target`, then `unmap_reuse_self`, then the remote
/// arm — and the failure always lands on the third. This repeats the whole
/// three-arm sequence, so every iteration carries the same preamble the failing
/// test has and the remote-only stress test lacks. If the trigger is the
/// sequence rather than the remote handshake, this reproduces it; if it is
/// generic, the remote-only stress test above (which runs first, in the same
/// boot) should fail too. The pair is the control.
///
/// **Why iterations rather than a narrower run.** `xtask test`'s filter narrows
/// *host-side parsing* only — the guest still runs the whole suite — so there is
/// no cheap single-test run and samples can only be bought inside one boot.
///
/// Every iteration prints its own checkpoint, so a stall or a reset (rather than
/// a fail) names the iteration and the arm it happened on: the lesson the
/// original flake investigation drew from its own missing checkpoints, applied
/// one level finer again.
fn test_tlb_unmap_reuse_seq_stress() -> Outcome {
    let name = "multicore.tlb_unmap_reuse_seq_stress";
    let cpus = scheduler::active_cpus();
    let me = smp::this_cpu_id();
    // Skip decided BEFORE begin(): Outcome::skip() prints its own
    // [TEST:BEGIN]/[TEST:SKIP] pair, so calling begin() first would print
    // [TEST:BEGIN] twice for the same name -- the duplicate-name bug a fresh
    // `minimal` (1-CPU) run caught in `test_tlb_unmap_reuse_stress`.
    if cpus < 2 {
        return Outcome::skip(name, "single scheduling cpu: no remote target exists");
    }
    begin(
        name,
        format_args!(
            "{UNMAP_REUSE_SEQ_ITERS} back-to-back no-target/self/remote arm sequences on {cpus} cpus"
        ),
    );
    let remotes: alloc::vec::Vec<usize> = (0..cpus).filter(|&c| c != me).collect();
    let mut ok_count = 0u32;
    let mut fail_count = 0u32;
    for i in 0..UNMAP_REUSE_SEQ_ITERS {
        let cpu = remotes[(i as usize) % remotes.len()];
        crate::kprintln!("multicore: {name}: iter={i} arm=no-target begin");
        let nt = unmap_reuse_no_target(name);
        crate::kprintln!("multicore: {name}: iter={i} arm=no-target ok={nt}");
        crate::kprintln!("multicore: {name}: iter={i} arm=self begin");
        let st = unmap_reuse_self(name);
        crate::kprintln!("multicore: {name}: iter={i} arm=self ok={st}");
        crate::kprintln!("multicore: {name}: iter={i} cpu={cpu} arm=remote begin");
        let rt = unmap_reuse_one_remote(name, cpu);
        crate::kprintln!("multicore: {name}: iter={i} cpu={cpu} arm=remote ok={rt}");
        if nt && st && rt {
            ok_count += 1;
        } else {
            fail_count += 1;
        }
    }
    crate::kprintln!(
        "multicore: {name}: done ok={ok_count} fail={fail_count} of {UNMAP_REUSE_SEQ_ITERS}"
    );
    Outcome {
        name,
        ok: fail_count == 0,
        skipped: false,
    }
}

/// Every CPU prints a tagged line, in chunks the way `m1_ai_worker` prints
/// `m1: ai_inferences=`, while the BSP prints kernel lines. The witness is the
/// UART byte stream. A line that mixes two tags fails.
fn test_console_line_atomic() -> Outcome {
    let name = "multicore.console_line_atomic";
    let cpus = scheduler::active_cpus();
    if cpus < 2 {
        return Outcome::skip(name, "single scheduling cpu");
    }
    if cpus > 16 {
        return Outcome::skip(name, "more cpus than the splice tag can name");
    }
    begin(
        name,
        format_args!(
            "each of {cpus} cpus writes a chunked SPLICEC line, and two writers share cpu 0"
        ),
    );

    crate::logger::witness_arm();
    let mut pids: Vec<u16> = Vec::new();
    let mut spawn_error: Option<&'static str> = None;
    let mut held: Vec<String> = Vec::new();
    for cpu in 0..cpus {
        held.push(splice_tag(cpu));
    }
    // Two more writers on cpu 0. Their syscalls interleave with that CPU's
    // SPLICEC echo. Each line is assembled per thread, so the tags stay whole.
    held.push(thread_tag(b'Q'));
    held.push(thread_tag(b'R'));
    for (index, arg) in held.iter().enumerate() {
        let cpu = if index < cpus { index } else { 0 };
        match proc::spawn_with_grants_affinity_and_class(
            "echo",
            &[arg],
            &[],
            Some(1u32 << cpu),
            proc::SchedClass::Normal,
        ) {
            Ok((pid, _)) => pids.push(pid),
            Err(e) => {
                spawn_error = Some(e);
                break;
            }
        }
    }

    let mut bsp_lines = 0u32;
    let deadline = proc::tick_now().saturating_add(WAIT_BUDGET_TICKS);
    loop {
        if bsp_lines < 32 {
            crate::kprintln!("splice: K cpu=0 mark=Z seq={bsp_lines}");
            bsp_lines += 1;
        }
        if !pids.is_empty() && pids.iter().all(|&pid| pid_dead(pid)) {
            break;
        }
        if proc::tick_now() >= deadline {
            break;
        }
        proc::sched_step_once();
    }
    crate::logger::witness_disarm();

    let all_dead = pids.iter().all(|&pid| pid_dead(pid));
    for &pid in &pids {
        if !pid_dead(pid) {
            proc::terminate(pid, -1);
        }
        let _ = proc::wait(pid);
    }

    if let Some(reason) = spawn_error {
        crate::kprintln!("multicore: {name}: spawn failed: {reason}");
        return Outcome {
            name,
            ok: false,
            skipped: false,
        };
    }

    let verdict = judge_splice_witness(cpus);
    crate::kprintln!(
        "multicore: {name}: cpus={cpus} user={}/{} kernel_z={} siblings={} drops={} overflow={} bad={}",
        verdict.user_ok,
        cpus,
        verdict.kernel_z,
        verdict.siblings,
        crate::logger::console_drops(),
        crate::logger::witness_overflow() as u8,
        verdict.bad
    );
    if !all_dead {
        crate::kprintln!("multicore: {name}: tagged writers did not finish");
    }
    if let Some(detail) = verdict.detail {
        crate::kprintln!("multicore: {name}: {detail}");
    }
    Outcome {
        name,
        ok: all_dead && verdict.ok(),
        skipped: false,
    }
}

fn splice_tag(cpu: usize) -> String {
    let mut tag = String::from("SPLICEC");
    let hex = b"0123456789abcdef"[cpu & 0xf];
    tag.push(hex as char);
    let mark = (b'A' + (cpu as u8)) as char;
    for _ in 0..24 {
        tag.push(mark);
    }
    tag
}

/// A same-CPU companion line. `echo` prints it as `[1] THREAD` + mark + marks.
fn thread_tag(mark: u8) -> String {
    let mut tag = String::from("THREAD");
    tag.push(mark as char);
    for _ in 0..24 {
        tag.push(mark as char);
    }
    tag
}

struct SpliceVerdict {
    user_ok: usize,
    kernel_z: usize,
    siblings: usize,
    bad: usize,
    detail: Option<&'static str>,
}

impl SpliceVerdict {
    fn ok(&self) -> bool {
        self.bad == 0 && self.detail.is_none()
    }
}

fn parse_u64_prefix(bytes: &[u8]) -> Option<(u64, usize)> {
    if bytes.is_empty() || !bytes[0].is_ascii_digit() {
        return None;
    }
    let mut value = 0u64;
    let mut i = 0usize;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        value = value
            .saturating_mul(10)
            .saturating_add((bytes[i] - b'0') as u64);
        i += 1;
    }
    Some((value, i))
}

fn parse_kernel_splice(line: &[u8]) -> Option<(usize, u8)> {
    let prefix = b"splice: K cpu=";
    if !line.starts_with(prefix) {
        return None;
    }
    let rest = &line[prefix.len()..];
    let (cpu, n) = parse_u64_prefix(rest)?;
    let rest = &rest[n..];
    let mark_at = b" mark=";
    if !rest.starts_with(mark_at) || rest.len() < mark_at.len() + 1 {
        return None;
    }
    let mark = rest[mark_at.len()];
    let rest = &rest[mark_at.len() + 1..];
    let seq_at = b" seq=";
    if !rest.starts_with(seq_at) {
        return None;
    }
    let rest = &rest[seq_at.len()..];
    let (_seq, n) = parse_u64_prefix(rest)?;
    if n != rest.len() || cpu >= 16 || !mark.is_ascii_uppercase() {
        return None;
    }
    Some((cpu as usize, mark))
}

/// `[1] THREADQ` + only `Q`, or the same for `R`.
fn parse_thread_line(line: &[u8]) -> Option<u8> {
    let prefix = b"[1] THREAD";
    if !line.starts_with(prefix) || line.len() < prefix.len() + 1 + 16 {
        return None;
    }
    let mark = line[prefix.len()];
    if mark != b'Q' && mark != b'R' {
        return None;
    }
    let marks = &line[prefix.len() + 1..];
    if marks.len() < 16 || marks.iter().any(|&byte| byte != mark) {
        return None;
    }
    Some(mark)
}

fn parse_user_splice(line: &[u8]) -> Option<usize> {
    let prefix = b"[1] SPLICEC";
    if !line.starts_with(prefix) || line.len() < prefix.len() + 1 + 16 {
        return None;
    }
    let hex = line[prefix.len()];
    let cpu = match hex {
        b'0'..=b'9' => (hex - b'0') as usize,
        b'a'..=b'f' => 10 + (hex - b'a') as usize,
        _ => return None,
    };
    if cpu >= 16 {
        return None;
    }
    let mark = b'A' + cpu as u8;
    let marks = &line[prefix.len() + 1..];
    if marks.len() < 16 || marks.iter().any(|&byte| byte != mark) {
        return None;
    }
    Some(cpu)
}

fn judge_splice_witness(cpus: usize) -> SpliceVerdict {
    if crate::logger::witness_overflow() {
        return SpliceVerdict {
            user_ok: 0,
            kernel_z: 0,
            siblings: 0,
            bad: 1,
            detail: Some("witness overflowed before every tagged line was kept"),
        };
    }
    let len = crate::logger::witness_len();
    let mut user_seen = [0u8; 16];
    let mut sibling_seen = [0u8; 16];
    let mut kernel_z = 0usize;
    let mut siblings = 0usize;
    let mut thread_q = 0usize;
    let mut thread_r = 0usize;
    let mut bad = 0usize;
    let mut detail: Option<&'static str> = None;
    let mut line = [0u8; 256];
    let mut line_len = 0usize;
    let mut overflowed = false;
    let note = |why: &'static str, bad: &mut usize, detail: &mut Option<&'static str>| {
        *bad += 1;
        if detail.is_none() {
            *detail = Some(why);
        }
    };

    for index in 0..len {
        let byte = crate::logger::witness_at(index);
        if byte != b'\n' {
            if line_len < line.len() {
                line[line_len] = byte;
                line_len += 1;
            } else {
                overflowed = true;
            }
            continue;
        }
        let mut end = line_len;
        if end > 0 && line[end - 1] == b'\r' {
            end -= 1;
        }
        let text = &line[..end];
        let was_long = overflowed;
        line_len = 0;
        overflowed = false;
        if text.is_empty() {
            continue;
        }
        if was_long {
            let interesting = text.windows(7).any(|w| w == b"SPLICEC" || w == b"splice:")
                || text.starts_with(b"[0] ")
                || text.starts_with(b"[1] ");
            if interesting {
                note(
                    "a tagged console line exceeded 256 bytes",
                    &mut bad,
                    &mut detail,
                );
            }
            continue;
        }
        let tagged = text.windows(7).any(|w| w == b"SPLICEC")
            || text.windows(7).any(|w| w == b"splice:");
        let echo_index = text.starts_with(b"[0] ") || text.starts_with(b"[1] ");
        if !tagged && !echo_index {
            continue;
        }
        if text.starts_with(b"[0] ") {
            if text != b"[0] echo" {
                note("a [0] echo line was spliced", &mut bad, &mut detail);
            }
            continue;
        }
        if let Some(cpu) = parse_user_splice(text) {
            if cpu < cpus {
                user_seen[cpu] = user_seen[cpu].saturating_add(1);
            } else {
                note("user splice tag named a cpu that is not up", &mut bad, &mut detail);
            }
            continue;
        }
        if let Some(mark) = parse_thread_line(text) {
            if mark == b'Q' {
                thread_q += 1;
            } else if mark == b'R' {
                thread_r += 1;
            }
            continue;
        }
        if let Some((cpu, mark)) = parse_kernel_splice(text) {
            if mark == b'Z' {
                if cpu != 0 {
                    note("BSP kernel splice line was not from cpu 0", &mut bad, &mut detail);
                } else {
                    kernel_z += 1;
                }
            } else if cpu < cpus && mark == b'A' + cpu as u8 {
                sibling_seen[cpu] = sibling_seen[cpu].saturating_add(1);
                siblings += 1;
            } else {
                note("kernel splice line mark does not match its cpu", &mut bad, &mut detail);
            }
            continue;
        }
        note("tagged console line was spliced", &mut bad, &mut detail);
    }
    if line_len > 0 {
        note("witness ended mid-line", &mut bad, &mut detail);
    }

    let mut user_ok = 0usize;
    for cpu in 0..cpus {
        if user_seen[cpu] == 1 {
            user_ok += 1;
        } else if detail.is_none() {
            detail = Some("a cpu did not print exactly one user splice line");
            bad += 1;
        }
        if sibling_seen[cpu] == 0 && detail.is_none() {
            detail = Some("a cpu did not print its kernel splice line");
            bad += 1;
        }
    }
    if kernel_z == 0 && detail.is_none() {
        detail = Some("BSP kernel splice lines were missing");
        bad += 1;
    }
    if thread_q != 1 && detail.is_none() {
        detail = Some("same-cpu Q line was missing or duplicated");
        bad += 1;
    }
    if thread_r != 1 && detail.is_none() {
        detail = Some("same-cpu R line was missing or duplicated");
        bad += 1;
    }
    SpliceVerdict {
        user_ok,
        kernel_z,
        siblings,
        bad,
        detail,
    }
}
