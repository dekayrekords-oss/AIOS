//! Milestone 1 end-to-end coexistence gate tests (`M1-6`).
//!
//! Verifies:
//! - `m1.rt_control_under_ai_load`: `m1_rt_ctrl` (`SchedClass::Rt`, pinned to
//!   isolated core 1) and `m1_ai_worker` (`SchedClass::BestEffort`, off core 1)
//!   coexist over zero-copy SHM (`robot/plant/state`, `ai/advisor/target`,
//!   `robot/ctrl/cmd`, `robot/ctrl/telemetry`) with 0 deadline misses, >= 1 CBF
//!   veto, >= 1 stale fallback, >= 10 inferences, and 0 torn reads.
//! - `m1.rogue_ai_write_contained`: an adversarial `m1_ai_worker rogue_write`
//!   process attempting to write read-only `robot/ctrl/cmd` faults cleanly at
//!   Ring 3 without disrupting the concurrent RT control loop or AI worker.
//! - `m1.shared_core_rt_preemption`: on `--smp 2` (and `--smp 4` unisolated),
//!   co-pinning `m1_rt_ctrl` (`Rt`) and `m1_ai_worker` (`BestEffort`) on core 1
//!   completes cleanly with `priority_preemptions` incremented. A counter-driven
//!   BestEffort hog keeps a mid-slice resident on the shared core so the
//!   preemption is deterministic rather than dependent on worker sleep timing.

use crate::ipc::{ObjectKind, Rights};
use crate::mm::shared_channel;
use crate::proc::{self, HandleGrant, ThreadState};
use crate::scheduler;

/// 10 000 ticks at 200 us/tick = 2 s: enough for a freshly spawned
/// BestEffort worker to be observed resident on cpu1 even under TCG, while
/// still failing a genuinely stuck spawn in bounded time.
const AI_RESIDENCY_BUDGET_TICKS: u64 = 10_000;

struct Outcome {
    name: &'static str,
    ok: bool,
    skip: bool,
    detail: &'static str,
}

impl Outcome {
    fn pass(name: &'static str) -> Self {
        Self {
            name,
            ok: true,
            skip: false,
            detail: "",
        }
    }

    fn fail(name: &'static str, detail: &'static str) -> Self {
        Self {
            name,
            ok: false,
            skip: false,
            detail,
        }
    }

    fn skip(name: &'static str, why: &'static str) -> Self {
        Self {
            name,
            ok: false,
            skip: true,
            detail: why,
        }
    }
}

struct M1Regions {
    plant_id: u64,
    advisor_id: u64,
    cmd_id: u64,
    telem_data_id: u64,
    telem_tail_id: u64,
    released: bool,
}

impl M1Regions {
    fn create() -> Result<Self, &'static str> {
        let plant_id = shared_channel::create(2)?;
        let advisor_id = match shared_channel::create(2) {
            Ok(id) => id,
            Err(e) => {
                let _ = shared_channel::release_handle_ref(plant_id);
                return Err(e);
            }
        };
        let cmd_id = match shared_channel::create(2) {
            Ok(id) => id,
            Err(e) => {
                let _ = shared_channel::release_handle_ref(plant_id);
                let _ = shared_channel::release_handle_ref(advisor_id);
                return Err(e);
            }
        };
        let telem_data_id = match shared_channel::create(2) {
            Ok(id) => id,
            Err(e) => {
                let _ = shared_channel::release_handle_ref(plant_id);
                let _ = shared_channel::release_handle_ref(advisor_id);
                let _ = shared_channel::release_handle_ref(cmd_id);
                return Err(e);
            }
        };
        let telem_tail_id = match shared_channel::create(1) {
            Ok(id) => id,
            Err(e) => {
                let _ = shared_channel::release_handle_ref(plant_id);
                let _ = shared_channel::release_handle_ref(advisor_id);
                let _ = shared_channel::release_handle_ref(cmd_id);
                let _ = shared_channel::release_handle_ref(telem_data_id);
                return Err(e);
            }
        };
        Ok(Self {
            plant_id,
            advisor_id,
            cmd_id,
            telem_data_id,
            telem_tail_id,
            released: false,
        })
    }

    fn rw_grants(&self) -> [HandleGrant; 5] {
        [
            HandleGrant {
                kind: ObjectKind::Memory,
                object_id: self.plant_id,
                rights: Rights::READ | Rights::WRITE,
            },
            HandleGrant {
                kind: ObjectKind::Memory,
                object_id: self.advisor_id,
                rights: Rights::READ | Rights::WRITE,
            },
            HandleGrant {
                kind: ObjectKind::Memory,
                object_id: self.cmd_id,
                rights: Rights::READ | Rights::WRITE,
            },
            HandleGrant {
                kind: ObjectKind::Memory,
                object_id: self.telem_data_id,
                rights: Rights::READ | Rights::WRITE,
            },
            HandleGrant {
                kind: ObjectKind::Memory,
                object_id: self.telem_tail_id,
                rights: Rights::READ | Rights::WRITE,
            },
        ]
    }

    fn rt_grants(&self) -> [HandleGrant; 5] {
        [
            HandleGrant {
                kind: ObjectKind::Memory,
                object_id: self.plant_id,
                rights: Rights::READ | Rights::WRITE,
            },
            HandleGrant {
                kind: ObjectKind::Memory,
                object_id: self.advisor_id,
                rights: Rights::READ,
            },
            HandleGrant {
                kind: ObjectKind::Memory,
                object_id: self.cmd_id,
                rights: Rights::READ | Rights::WRITE,
            },
            HandleGrant {
                kind: ObjectKind::Memory,
                object_id: self.telem_data_id,
                rights: Rights::READ | Rights::WRITE,
            },
            HandleGrant {
                kind: ObjectKind::Memory,
                object_id: self.telem_tail_id,
                rights: Rights::READ | Rights::WRITE,
            },
        ]
    }

    fn ai_grants(&self) -> [HandleGrant; 2] {
        [
            HandleGrant {
                kind: ObjectKind::Memory,
                object_id: self.plant_id,
                rights: Rights::READ,
            },
            HandleGrant {
                kind: ObjectKind::Memory,
                object_id: self.advisor_id,
                rights: Rights::READ | Rights::WRITE,
            },
        ]
    }

    fn cmd_ro_grant(&self) -> [HandleGrant; 1] {
        [HandleGrant {
            kind: ObjectKind::Memory,
            object_id: self.cmd_id,
            rights: Rights::READ,
        }]
    }

    fn release_kernel_refs(&mut self) {
        if !self.released {
            self.released = true;
            let _ = shared_channel::release_handle_ref(self.plant_id);
            let _ = shared_channel::release_handle_ref(self.advisor_id);
            let _ = shared_channel::release_handle_ref(self.cmd_id);
            let _ = shared_channel::release_handle_ref(self.telem_data_id);
            let _ = shared_channel::release_handle_ref(self.telem_tail_id);
        }
    }
}

impl Drop for M1Regions {
    fn drop(&mut self) {
        self.release_kernel_refs();
    }
}

fn init_regions(regions: &M1Regions, rt_affinity: Option<u32>) -> Result<(), &'static str> {
    let grants = regions.rw_grants();
    let (init_pid, _) = proc::spawn_with_grants_affinity_and_class(
        "m1_rt_ctrl",
        &["init", "$0", "$1", "$2", "$3", "$4"],
        &grants,
        rt_affinity,
        proc::SchedClass::Rt,
    )?;
    if proc::wait(init_pid) == Some(0) {
        Ok(())
    } else {
        Err("m1_rt_ctrl init failed")
    }
}

fn join_mask_and_reap(pid: u16) -> (Option<i64>, u32) {
    let code = proc::join(pid);
    if code.is_none() {
        let _ = proc::terminate(pid, -9);
        let _ = proc::join(pid);
    }
    let mask = proc::thread_of(pid)
        .and_then(proc::thread_stats)
        .map(|s| s.cpu_mask)
        .unwrap_or(0);
    let reap_code = proc::reap(pid);
    (reap_code.or(code), mask)
}

fn m1_binaries_ready(name: &'static str) -> Result<(), Outcome> {
    if crate::embedded::find("m1_rt_ctrl").is_none() {
        return Err(Outcome::skip(
            name,
            "m1_rt_ctrl binary not embedded yet (awaiting M1-4)",
        ));
    }
    if crate::embedded::find("m1_ai_worker").is_none() {
        return Err(Outcome::skip(name, "m1_ai_worker binary not embedded"));
    }
    Ok(())
}

/// Run the full M1-6 end-to-end guest gate tests.
pub fn run_all() -> (u32, u32, u32) {
    let mut passed = 0u32;
    let mut failed = 0u32;
    let mut skipped = 0u32;

    let mut record = |res: Outcome| {
        if res.skip {
            skipped += 1;
            crate::kprintln!("[TEST:SKIP] {} reason=\"{}\"", res.name, res.detail);
        } else if res.ok {
            passed += 1;
            crate::kprintln!("[TEST:PASS] {}", res.name);
        } else {
            failed += 1;
            crate::kprintln!("[TEST:FAIL] {} reason=\"{}\"", res.name, res.detail);
        }
    };

    record(test_rt_control_under_ai_load());
    record(test_rogue_ai_write_contained());
    record(test_shared_core_rt_preemption());

    (passed, failed, skipped)
}

/// Isolated-core coexistence (`cpus >= 3`): `m1_rt_ctrl` (`Rt`, pinned to
/// isolated core 1) and `m1_ai_worker` (`BestEffort`, kept off core 1) run to
/// completion over zero-copy SHM topics.
fn test_rt_control_under_ai_load() -> Outcome {
    let name = "m1.rt_control_under_ai_load";
    crate::kprintln!("[TEST:BEGIN] {name}");
    if let Err(skip) = m1_binaries_ready(name) {
        return skip;
    }
    let cpus = scheduler::active_cpus();
    if cpus < 3 {
        return Outcome::skip(name, "needs >= 3 scheduling cpus for isolated RT core");
    }

    let iso_cpu = 1usize;
    let iso_bit = 1u32 << iso_cpu;
    if !proc::set_rt_isolated_cpus(iso_bit) {
        return Outcome::fail(name, "set_rt_isolated_cpus refused");
    }

    let active0 = shared_channel::active_count();
    let mut regions = match M1Regions::create() {
        Ok(r) => r,
        Err(e) => {
            let _ = proc::set_rt_isolated_cpus(0);
            return Outcome::fail(name, e);
        }
    };
    if let Err(reason) = init_regions(&regions, Some(iso_bit)) {
        drop(regions);
        let _ = proc::set_rt_isolated_cpus(0);
        return Outcome::fail(name, reason);
    }

    let rt_grants = regions.rt_grants();
    let rt_pid = match proc::spawn_with_grants_affinity_and_class(
        "m1_rt_ctrl",
        &["coexist", "$0", "$1", "$2", "$3", "$4"],
        &rt_grants,
        Some(iso_bit),
        proc::SchedClass::Rt,
    ) {
        Ok((pid, _)) => pid,
        Err(e) => {
            drop(regions);
            let _ = proc::set_rt_isolated_cpus(0);
            return Outcome::fail(name, e);
        }
    };

    let ai_grants = regions.ai_grants();
    let ai_pid = match proc::spawn_with_grants_affinity_and_class(
        "m1_ai_worker",
        &["coexist", "$0", "$1"],
        &ai_grants,
        None,
        proc::SchedClass::BestEffort,
    ) {
        Ok((pid, _)) => pid,
        Err(e) => {
            let _ = proc::terminate(rt_pid, -9);
            let _ = proc::wait(rt_pid);
            drop(regions);
            let _ = proc::set_rt_isolated_cpus(0);
            return Outcome::fail(name, e);
        }
    };

    regions.release_kernel_refs();
    let (rt_rc, rt_mask) = join_mask_and_reap(rt_pid);
    let (ai_rc, ai_mask) = join_mask_and_reap(ai_pid);
    let iso_cleared = proc::set_rt_isolated_cpus(0);
    let active1 = shared_channel::active_count();

    crate::kprintln!(
        "m1: {name} rt_rc={rt_rc:?} rt_mask=0x{rt_mask:x} ai_rc={ai_rc:?} \
         ai_mask=0x{ai_mask:x} iso_cleared={iso_cleared} active=({active0}->{active1})"
    );

    if rt_rc == Some(0)
        && ai_rc == Some(0)
        && rt_mask == iso_bit
        && ai_mask != 0
        && (ai_mask & iso_bit) == 0
        && iso_cleared
        && active1 == active0
    {
        Outcome::pass(name)
    } else {
        Outcome::fail(
            name,
            "coexistence failed, RT isolation violated, or SHM leaked",
        )
    }
}

/// Fault containment: an adversarial `m1_ai_worker rogue_write` writing
/// read-only `robot/ctrl/cmd` faults at Ring 3 without disrupting `m1_rt_ctrl`
/// or `m1_ai_worker`.
fn test_rogue_ai_write_contained() -> Outcome {
    let name = "m1.rogue_ai_write_contained";
    crate::kprintln!("[TEST:BEGIN] {name}");
    if let Err(skip) = m1_binaries_ready(name) {
        return skip;
    }
    let cpus = scheduler::active_cpus();
    if cpus < 2 {
        return Outcome::skip(name, "needs >= 2 scheduling cpus");
    }

    let iso_bit = 1u32 << 1;
    let isolated = cpus >= 3;
    if isolated && !proc::set_rt_isolated_cpus(iso_bit) {
        return Outcome::fail(name, "set_rt_isolated_cpus refused");
    }

    let active0 = shared_channel::active_count();
    let mut regions = match M1Regions::create() {
        Ok(r) => r,
        Err(e) => {
            if isolated {
                let _ = proc::set_rt_isolated_cpus(0);
            }
            return Outcome::fail(name, e);
        }
    };
    if let Err(reason) = init_regions(&regions, Some(iso_bit)) {
        drop(regions);
        if isolated {
            let _ = proc::set_rt_isolated_cpus(0);
        }
        return Outcome::fail(name, reason);
    }

    // Preload both peers on CPU0. The negative test waits for a command on
    // this fixture's fresh channel before attempting the forbidden write.
    let ai_grants = regions.ai_grants();
    let ai_pid = match proc::spawn_with_grants_affinity_and_class(
        "m1_ai_worker",
        &["coexist", "$0", "$1"],
        &ai_grants,
        Some(1u32),
        proc::SchedClass::BestEffort,
    ) {
        Ok((pid, _)) => pid,
        Err(e) => {
            drop(regions);
            if isolated {
                let _ = proc::set_rt_isolated_cpus(0);
            }
            return Outcome::fail(name, e);
        }
    };

    let rogue_grants = regions.cmd_ro_grant();
    let rogue_pid = match proc::spawn_with_grants_affinity_and_class(
        "m1_ai_worker",
        &["rogue_live", "$0"],
        &rogue_grants,
        Some(1u32),
        proc::SchedClass::BestEffort,
    ) {
        Ok((pid, _)) => pid,
        Err(e) => {
            let _ = proc::terminate(ai_pid, -9);
            let _ = proc::wait(ai_pid);
            drop(regions);
            if isolated {
                let _ = proc::set_rt_isolated_cpus(0);
            }
            return Outcome::fail(name, e);
        }
    };

    let rt_grants = regions.rt_grants();
    let rt_pid = match proc::spawn_with_grants_affinity_and_class(
        "m1_rt_ctrl",
        &["coexist", "$0", "$1", "$2", "$3", "$4"],
        &rt_grants,
        Some(iso_bit),
        proc::SchedClass::Rt,
    ) {
        Ok((pid, _)) => pid,
        Err(e) => {
            let _ = proc::terminate(rogue_pid, -9);
            let _ = proc::terminate(ai_pid, -9);
            let _ = proc::wait(rogue_pid);
            let _ = proc::wait(ai_pid);
            drop(regions);
            if isolated {
                let _ = proc::set_rt_isolated_cpus(0);
            }
            return Outcome::fail(name, e);
        }
    };

    regions.release_kernel_refs();
    let rogue_rc = proc::wait(rogue_pid);
    let fault_reaped_ns = crate::syscall::clock_ns_now();
    let rt_rc = proc::wait(rt_pid);
    let ai_rc = proc::wait(ai_pid);
    let iso_cleared = !isolated || proc::set_rt_isolated_cpus(0);
    let active1 = shared_channel::active_count();

    crate::kprintln!(
        "m1: {name} rogue_rc={rogue_rc:?} rt_rc={rt_rc:?} ai_rc={ai_rc:?} \
         iso_cleared={iso_cleared} active=({active0}->{active1})"
    );

    // An upper bound on the fault time. Compare with the preceding span;
    // a retained latest command alone does not prove overlap.
    crate::kprintln!("M1_FAULT reaped_ns={fault_reaped_ns}");
    if rogue_rc.is_some_and(|c| c < 0)
        && rt_rc == Some(0)
        && ai_rc == Some(0)
        && iso_cleared
        && active1 == active0
    {
        Outcome::pass(name)
    } else {
        Outcome::fail(
            name,
            "rogue_write was not contained or disrupted concurrent M1 tasks",
        )
    }
}

/// Shared-core priority preemption: co-pin `m1_rt_ctrl` (`Rt`) and
/// `m1_ai_worker` (`BestEffort`) on core 1 without isolation and verify both
/// finish cleanly with `priority_preemptions` incremented on core 1. A
/// counter-driven BestEffort hog is the deterministic preemption target.
fn test_shared_core_rt_preemption() -> Outcome {
    let name = "m1.shared_core_rt_preemption";
    crate::kprintln!("[TEST:BEGIN] {name}");
    if let Err(skip) = m1_binaries_ready(name) {
        return skip;
    }
    let cpus = scheduler::active_cpus();
    if cpus < 2 {
        return Outcome::skip(name, "needs >= 2 scheduling cpus");
    }
    let _ = proc::set_rt_isolated_cpus(0);

    let shared_cpu = 1usize;
    let shared_bit = 1u32 << shared_cpu;
    let active0 = shared_channel::active_count();
    let mut regions = match M1Regions::create() {
        Ok(r) => r,
        Err(e) => return Outcome::fail(name, e),
    };
    if let Err(reason) = init_regions(&regions, Some(shared_bit)) {
        return Outcome::fail(name, reason);
    }

    let ai_grants = regions.ai_grants();
    let ai_pid = match proc::spawn_with_grants_affinity_and_class(
        "m1_ai_worker",
        &["coexist", "$0", "$1"],
        &ai_grants,
        Some(shared_bit),
        proc::SchedClass::BestEffort,
    ) {
        Ok((pid, _)) => pid,
        Err(e) => return Outcome::fail(name, e),
    };

    // `cpu_mask` is an affinity record set at spawn: it proves only that the
    // worker is allowed on cpu1, not that it is running there. Waiting on the
    // mask alone let the Rt controller start while its BestEffort peer was
    // still off-CPU, so no timer tick ever had a lower-priority resident
    // thread to preempt (`priority_preemptions` delta 0). Wait for observed
    // residency instead, with a bounded budget so a genuinely unschedulable
    // worker fails loudly rather than silently producing a false negative.
    let residency_deadline = proc::tick_now().saturating_add(AI_RESIDENCY_BUDGET_TICKS);
    let mut ai_resident = false;
    while proc::tick_now() < residency_deadline {
        if let Some(stats) = proc::thread_of(ai_pid).and_then(proc::thread_stats) {
            if stats.state == ThreadState::Running && stats.run_cpu == shared_cpu as u16 {
                ai_resident = true;
                break;
            }
        }
        core::hint::spin_loop();
    }
    if !ai_resident {
        crate::kprintln!("m1: {name}: BestEffort worker never observed Running on cpu1");
        let _ = proc::terminate(ai_pid, -9);
        let _ = proc::wait(ai_pid);
        return Outcome::fail(name, "BestEffort worker never became resident on cpu1");
    }

    // A single residency sample is still not enough: the M1 BestEffort worker
    // sleeps while waiting for the next plant tick, which rt_ctrl has not
    // published yet, so it can leave cpu1 between the sample and rt_ctrl's
    // first runnable moment. Keep a BestEffort hog resident on the shared CPU
    // for the whole RT window as a deterministic mid-slice preemption target;
    // the M1 pair remains co-pinned and all of its checks are still asserted.
    //
    // The hog's preemption target must be far above any preemption count this
    // test can reach: `hogp target=1` exited on the first ordinary round-robin
    // preemption, which can happen before rt_ctrl is runnable, leaving no
    // lower-priority resident when the RT peer arrived. Here it stays runnable
    // throughout and is retired with an explicit clean kill after the join.
    let hog_pid = match proc::spawn_pinned_with_class(
        "schedtask",
        &["hogp", "4000000", "4000000", "m1-shared-hog"],
        shared_cpu,
        proc::SchedClass::BestEffort,
    ) {
        Ok(pid) => pid,
        Err(e) => {
            let _ = proc::terminate(ai_pid, -9);
            let _ = proc::wait(ai_pid);
            return Outcome::fail(name, e);
        }
    };
    let hog_deadline = proc::tick_now().saturating_add(AI_RESIDENCY_BUDGET_TICKS);
    let mut hog_resident = false;
    while proc::tick_now() < hog_deadline {
        if let Some(stats) = proc::thread_of(hog_pid).and_then(proc::thread_stats) {
            if stats.state == ThreadState::Running && stats.run_cpu == shared_cpu as u16 {
                hog_resident = true;
                break;
            }
        }
        core::hint::spin_loop();
    }
    if !hog_resident {
        crate::kprintln!("m1: {name}: BestEffort hog never observed Running on cpu1");
        let _ = proc::terminate(hog_pid, -9);
        let _ = proc::wait(hog_pid);
        let _ = proc::terminate(ai_pid, -9);
        let _ = proc::wait(ai_pid);
        return Outcome::fail(name, "BestEffort hog never became resident on cpu1");
    }

    let prio_before = scheduler::cpu_exec_stats(shared_cpu).priority_preemptions;
    let rt_grants = regions.rt_grants();
    let rt_pid = match proc::spawn_with_grants_affinity_and_class(
        "m1_rt_ctrl",
        &["coexist", "$0", "$1", "$2", "$3", "$4"],
        &rt_grants,
        Some(shared_bit),
        proc::SchedClass::Rt,
    ) {
        Ok((pid, _)) => pid,
        Err(e) => {
            let _ = proc::terminate(hog_pid, -9);
            let _ = proc::wait(hog_pid);
            let _ = proc::terminate(ai_pid, -9);
            let _ = proc::wait(ai_pid);
            return Outcome::fail(name, e);
        }
    };

    regions.release_kernel_refs();
    let (rt_rc, rt_mask) = join_mask_and_reap(rt_pid);
    let (ai_rc, ai_mask) = join_mask_and_reap(ai_pid);
    // Retire the companion only after the RT peer has finished: this keeps a
    // BestEffort resident available for every timer tick in the measurement
    // window without weakening any of the original M1 assertions.
    let _ = proc::terminate(hog_pid, 0);
    let (hog_rc, _) = join_mask_and_reap(hog_pid);
    let prio_after = scheduler::cpu_exec_stats(shared_cpu).priority_preemptions;
    let prio_delta = prio_after.saturating_sub(prio_before);
    let active1 = shared_channel::active_count();

    crate::kprintln!(
        "m1: {name} rt_rc={rt_rc:?} ai_rc={ai_rc:?} hog_rc={hog_rc:?} rt_mask=0x{rt_mask:x} \
         ai_mask=0x{ai_mask:x} priority_preemptions cpu1 {prio_before}->{prio_after} \
         (delta {prio_delta}) active=({active0}->{active1})"
    );

    if rt_rc == Some(0)
        && ai_rc == Some(0)
        && hog_rc == Some(0)
        && (rt_mask & shared_bit) != 0
        && (ai_mask & shared_bit) != 0
        && prio_delta > 0
        && active1 == active0
    {
        Outcome::pass(name)
    } else {
        Outcome::fail(
            name,
            "shared-core Rt preemption of BestEffort failed or leaked SHM",
        )
    }
}
