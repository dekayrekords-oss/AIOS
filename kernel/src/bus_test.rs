//! Guest verification battery for the AIOS robotics bus (`shm` + `waitq`).
//!
//! Covers `ROBOTICS_BUS_SPEC.md` §11 evidence items:
//! - Handle, rights attenuation, forged/stale/closed handle refusal, RO `SYS_WAKE` refusal
//! - Fault containment on RO mapping writes
//! - Kind 1 (latest-value 4-buffer) 1,000,000 samples across distinct CPUs
//! - Kind 2 (SPSC ring with separate tail SHM) across distinct CPUs
//! - Exit and kill-while-waiting frame/handle restoration (`shared_free_refusals == 0`)
//! - 10,000 wake-vs-deadline-vs-kill single-completion races + live Ring-3 races

use crate::ipc::{ObjectKind, Rights};
use crate::mm::shared_channel;
use crate::proc::{self, HandleGrant, ThreadState};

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
    /// `begun`: the name `run_all` already opened with `[TEST:BEGIN]` before
    /// this test's body ran. Only a matching name skips the BEGIN here.
    fn report(&self, begun: Option<&'static str>) {
        if begun != Some(self.name) {
            crate::kprintln!("[TEST:BEGIN] {}", self.name);
        }
        if self.skip {
            crate::kprintln!("[TEST:SKIP] {} reason=\"{}\"", self.name, self.detail);
        } else if self.ok {
            crate::kprintln!("[TEST:PASS] {}", self.name);
        } else {
            crate::kprintln!("[TEST:FAIL] {} reason=\"{}\"", self.name, self.detail);
        }
    }
}

pub fn run_all() -> (u32, u32, u32) {
    let (mut passed, mut failed, mut skipped) = (0u32, 0u32, 0u32);
    // Set just before a test whose body must run inside its own window.
    let begun: core::cell::Cell<Option<&'static str>> = core::cell::Cell::new(None);
    let mut run = |o: Outcome| {
        o.report(begun.take());
        if o.skip {
            skipped += 1;
        } else if o.ok {
            passed += 1;
        } else {
            failed += 1;
        }
    };

    run(test_shm_handle_and_grant_policy());
    run(test_ro_write_fault_contained());
    run(test_kind1_1m_cross_cpu());
    run(test_kind2_spsc_cross_cpu());
    run(test_registry_register_lookup());
    run(test_exit_and_kill_reclaim());
    run(test_wait_wake_deadline_kill_10k());
    run(test_wait_vs_unmap_10k());
    run(test_shm_close_reports_incomplete_unmap());
    run(test_shared_concurrent_unmap_single_release());
    run(test_aspace_pin_blocks_reap());
    run(test_aspace_ops_gate_blocks_raw_map());
    run(test_shm_reap_after_incomplete_unmap());
    run(test_grant_rejects_stale_pid());
    run(test_ipc_lookup_is_kind_safe());
    run(test_registry_rejects_oversized_claim());
    run(test_registry_wrong_writer_keeps_handle());
    run(test_registry_admission_unregister());
    run(test_shm_map_refuses_stack_guard());
    run(test_shm_handle_rejects_high_alias());
    run(test_shm_info_reports_kernel_size());
    run(test_shm_info_requires_read());
    // These two children each print one half of an M1 record alone
    // (`m1: ai_inferences=N`, or `m1: rt_ctrl ticks=...`). The test is opened
    // before the body, so that half falls inside its own window instead of
    // being read as a standalone bare-metal capture cut by the next marker.
    crate::kprintln!("[TEST:BEGIN] m1.ai_worker_coexist");
    begun.set(Some("m1.ai_worker_coexist"));
    run(test_m1_ai_worker_coexist());
    run(test_m1_ai_worker_rogue_write());
    crate::kprintln!("[TEST:BEGIN] m1.rt_ctrl_standalone");
    begun.set(Some("m1.rt_ctrl_standalone"));
    run(test_m1_rt_ctrl_standalone());
    run(test_m1_rt_ctrl_coexist_with_ai_worker());
    run(test_m2_llm_request_response());
    run(test_m2_rogue_llm_write());
    run(test_m2_world_projector_context());
    run(test_m2_quota_probe());
    run(test_m2_m1_coexist_with_m2_worker());
    run(test_clock_ns_monotonic_and_sub_ms());
    run(test_latency_bench());

    let (busy_waited, busy_refused) = crate::mm::shootdown_rt::global_busy_stats();
    crate::kprintln!("shootdown: global busy-wait waited={busy_waited} refused={busy_refused}");

    (passed, failed, skipped)
}

// Match the scheduler's live AP eligibility. Install masks at spawn so
// the first control release cannot race a later set_affinity call.
fn split_control_cpus() -> bool {
    cpus() >= 2 && crate::percpu::online_count() >= 2
        && crate::percpu::cpu_slot(1).is_scheduling()
}

/// Spawn `m1_ai_worker` in `SchedClass::BestEffort` (non-RT cores).
fn spawn_m1_ai_worker(args: &[&str], grants: &[HandleGrant]) -> Result<u16, &'static str> {
    let mask = (args.first() == Some(&"coexist") && !grants.is_empty() && split_control_cpus())
        .then_some(1u32);
    proc::spawn_with_grants_affinity_and_class(
        "m1_ai_worker", args, grants, mask, proc::SchedClass::BestEffort,
    )
    .map(|(pid, _)| pid)
}

/// Leave region setup at normal priority. Use RT for the measured controller.
fn spawn_m1_rt_ctrl(args: &[&str], grants: &[HandleGrant]) -> Result<u16, &'static str> {
    if args.first() == Some(&"init") {
        return proc::spawn_with_grants("m1_rt_ctrl", args, grants).map(|(pid, _)| pid);
    }
    let mask = (args.first() == Some(&"coexist") && split_control_cpus()).then_some(1u32 << 1);
    proc::spawn_with_grants_affinity_and_class(
        "m1_rt_ctrl", args, grants, mask, proc::SchedClass::Rt,
    )
    .map(|(pid, _)| pid)
}

/// Spawn the M2 worker in `SchedClass::BestEffort` (non-RT cores).
fn spawn_m2_llm_worker(args: &[&str], grants: &[HandleGrant]) -> Result<u16, &'static str> {
    proc::spawn_with_grants_and_class("m2_llm_worker", args, grants, proc::SchedClass::BestEffort)
        .map(|(pid, _)| pid)
}

/// Spawn the world projector in the default (Normal) class.
fn spawn_world_projector(args: &[&str], grants: &[HandleGrant]) -> Result<u16, &'static str> {
    proc::spawn_with_grants("world_projector", args, grants).map(|(pid, _)| pid)
}

fn grant(id: shared_channel::RegionId, rights: Rights) -> HandleGrant {
    HandleGrant {
        kind: ObjectKind::Memory,
        object_id: id,
        rights,
    }
}

/// Seven regions that make up the four M2 topics (two Kind 1 / Kind 2 payloads
/// plus three ring tails).
struct M2Regions {
    now: shared_channel::RegionId,
    delta_data: shared_channel::RegionId,
    delta_tail: shared_channel::RegionId,
    req_data: shared_channel::RegionId,
    req_tail: shared_channel::RegionId,
    resp_data: shared_channel::RegionId,
    resp_tail: shared_channel::RegionId,
}

impl M2Regions {
    fn create() -> Result<Self, &'static str> {
        let now = shared_channel::create(2)?;
        let delta_data = match shared_channel::create(2) {
            Ok(id) => id,
            Err(e) => {
                let _ = shared_channel::release_handle_ref(now);
                return Err(e);
            }
        };
        let delta_tail = match shared_channel::create(1) {
            Ok(id) => id,
            Err(e) => {
                let _ = shared_channel::release_handle_ref(now);
                let _ = shared_channel::release_handle_ref(delta_data);
                return Err(e);
            }
        };
        let req_data = match shared_channel::create(2) {
            Ok(id) => id,
            Err(e) => {
                let _ = shared_channel::release_handle_ref(now);
                let _ = shared_channel::release_handle_ref(delta_data);
                let _ = shared_channel::release_handle_ref(delta_tail);
                return Err(e);
            }
        };
        let req_tail = match shared_channel::create(1) {
            Ok(id) => id,
            Err(e) => {
                let _ = shared_channel::release_handle_ref(now);
                let _ = shared_channel::release_handle_ref(delta_data);
                let _ = shared_channel::release_handle_ref(delta_tail);
                let _ = shared_channel::release_handle_ref(req_data);
                return Err(e);
            }
        };
        let resp_data = match shared_channel::create(2) {
            Ok(id) => id,
            Err(e) => {
                let _ = shared_channel::release_handle_ref(now);
                let _ = shared_channel::release_handle_ref(delta_data);
                let _ = shared_channel::release_handle_ref(delta_tail);
                let _ = shared_channel::release_handle_ref(req_data);
                let _ = shared_channel::release_handle_ref(req_tail);
                return Err(e);
            }
        };
        let resp_tail = match shared_channel::create(1) {
            Ok(id) => id,
            Err(e) => {
                let _ = shared_channel::release_handle_ref(now);
                let _ = shared_channel::release_handle_ref(delta_data);
                let _ = shared_channel::release_handle_ref(delta_tail);
                let _ = shared_channel::release_handle_ref(req_data);
                let _ = shared_channel::release_handle_ref(req_tail);
                let _ = shared_channel::release_handle_ref(resp_data);
                return Err(e);
            }
        };
        Ok(Self {
            now,
            delta_data,
            delta_tail,
            req_data,
            req_tail,
            resp_data,
            resp_tail,
        })
    }

    fn release(&self) {
        let _ = shared_channel::release_handle_ref(self.now);
        let _ = shared_channel::release_handle_ref(self.delta_data);
        let _ = shared_channel::release_handle_ref(self.delta_tail);
        let _ = shared_channel::release_handle_ref(self.req_data);
        let _ = shared_channel::release_handle_ref(self.req_tail);
        let _ = shared_channel::release_handle_ref(self.resp_data);
        let _ = shared_channel::release_handle_ref(self.resp_tail);
    }
}

/// Initialise both context regions and publish one canned LLM request.
fn m2_seed(regions: &M2Regions) -> Result<(), &'static str> {
    let init_grants = [
        grant(regions.now, Rights::READ | Rights::WRITE),
        grant(regions.delta_data, Rights::READ | Rights::WRITE),
        grant(regions.delta_tail, Rights::READ | Rights::WRITE),
    ];
    let pid = spawn_world_projector(&["init", "$0", "$1", "$2"], &init_grants)?;
    if proc::wait(pid) != Some(0) {
        return Err("world_projector init failed");
    }
    let request_grants = [
        grant(regions.req_data, Rights::READ | Rights::WRITE),
        grant(regions.req_tail, Rights::READ | Rights::WRITE),
    ];
    let pid = spawn_m2_llm_worker(&["request", "$0", "$1"], &request_grants)?;
    if proc::wait(pid) != Some(0) {
        return Err("m2_llm_worker request failed");
    }
    Ok(())
}

/// Verify the published response from a separate read-only process.
fn m2_verify_response(regions: &M2Regions) -> Result<(), &'static str> {
    let grants = [
        grant(regions.resp_data, Rights::READ),
        grant(regions.resp_tail, Rights::READ | Rights::WRITE),
    ];
    let pid = spawn_m2_llm_worker(
        &[
            "verify",
            "$0",
            "$1",
            "1295142194",
            "4",
            "65", // REQ_ID 0x4D324D32, four 'A' tokens
        ],
        &grants,
    )?;
    match proc::wait(pid) {
        Some(0) => Ok(()),
        Some(c) => {
            crate::kprintln!("m2 response verify rc={c}");
            Err("m2 response verification failed")
        }
        None => Err("m2 response verify failed to reap"),
    }
}

/// Verify both context topics from a separate read-only process.
fn m2_verify_context(regions: &M2Regions) -> Result<(), &'static str> {
    let grants = [
        grant(regions.now, Rights::READ),
        grant(regions.delta_data, Rights::READ),
        grant(regions.delta_tail, Rights::READ | Rights::WRITE),
    ];
    let pid = spawn_world_projector(&["check", "$0", "$1", "$2"], &grants)?;
    match proc::wait(pid) {
        Some(0) => Ok(()),
        Some(c) => {
            crate::kprintln!("m2 context verify rc={c}");
            Err("m2 context verification failed")
        }
        None => Err("m2 context verify failed to reap"),
    }
}

fn test_m2_llm_request_response() -> Outcome {
    let name = "m2.llm_request_response";
    let active0 = shared_channel::active_count();
    let regions = match M2Regions::create() {
        Ok(r) => r,
        Err(e) => return Outcome::fail(name, e),
    };
    if let Err(e) = m2_seed(&regions) {
        regions.release();
        return Outcome::fail(name, e);
    }

    let run_grants = [
        grant(regions.now, Rights::READ),
        grant(regions.delta_data, Rights::READ),
        grant(regions.delta_tail, Rights::READ | Rights::WRITE),
        grant(regions.req_data, Rights::READ),
        grant(regions.req_tail, Rights::READ | Rights::WRITE),
        grant(regions.resp_data, Rights::READ | Rights::WRITE),
        grant(regions.resp_tail, Rights::READ | Rights::WRITE),
    ];
    let pid = match spawn_m2_llm_worker(
        &["run", "$0", "$1", "$2", "$3", "$4", "$5", "$6", "1"],
        &run_grants,
    ) {
        Ok(pid) => pid,
        Err(e) => {
            regions.release();
            return Outcome::fail(name, e);
        }
    };
    let rc = proc::wait(pid);
    let verified = if rc == Some(0) {
        m2_verify_response(&regions)
    } else {
        Err("m2_llm_worker run failed")
    };
    regions.release();
    let active1 = shared_channel::active_count();
    match (rc, verified, active1 == active0) {
        (Some(0), Ok(()), true) => Outcome::pass(name),
        (Some(c), Err(e), _) => {
            crate::kprintln!("bus_test: {name} rc={c} verify={e}");
            Outcome::fail(name, "m2 llm request/response failed")
        }
        _ => Outcome::fail(name, "m2 llm request/response leaked SHM"),
    }
}

fn test_m2_rogue_llm_write() -> Outcome {
    let name = "m2.bus_rogue_llm_write_contained";
    // A context topic the worker is granted READ-only: a write must fault.
    let id = match shared_channel::create(1) {
        Ok(id) => id,
        Err(e) => return Outcome::fail(name, e),
    };
    let Some(phys) = shared_channel::phys_base(id) else {
        let _ = shared_channel::release_handle_ref(id);
        return Outcome::fail(name, "missing phys_base");
    };
    const SENTINEL: u32 = 0x5A5A_1234;
    unsafe {
        core::ptr::write_volatile(phys as *mut u32, SENTINEL);
    }
    let grants = [grant(id, Rights::READ)];
    let pid = match spawn_m2_llm_worker(&["rogue_write", "$0"], &grants) {
        Ok(pid) => pid,
        Err(e) => {
            let _ = shared_channel::release_handle_ref(id);
            return Outcome::fail(name, e);
        }
    };
    let rc = proc::wait(pid);
    let intact = unsafe { core::ptr::read_volatile(phys as *const u32) == SENTINEL };
    let _ = shared_channel::release_handle_ref(id);
    match rc {
        Some(c) if c < 0 && intact => Outcome::pass(name),
        Some(c) => {
            crate::kprintln!("m2_llm_worker rogue_write rc={c} intact={intact}");
            Outcome::fail(name, "rogue write was not faulted cleanly")
        }
        None => Outcome::fail(name, "rogue_write child failed to reap"),
    }
}

fn test_m2_world_projector_context() -> Outcome {
    let name = "m2.world_projector_context";
    let active0 = shared_channel::active_count();
    let regions = match M2Regions::create() {
        Ok(r) => r,
        Err(e) => return Outcome::fail(name, e),
    };
    let plant = match shared_channel::create(2) {
        Ok(id) => id,
        Err(e) => {
            regions.release();
            return Outcome::fail(name, e);
        }
    };
    let advisor = match shared_channel::create(2) {
        Ok(id) => id,
        Err(e) => {
            let _ = shared_channel::release_handle_ref(plant);
            regions.release();
            return Outcome::fail(name, e);
        }
    };
    let cmd = match shared_channel::create(2) {
        Ok(id) => id,
        Err(e) => {
            let _ = shared_channel::release_handle_ref(advisor);
            let _ = shared_channel::release_handle_ref(plant);
            regions.release();
            return Outcome::fail(name, e);
        }
    };
    let telem_data = match shared_channel::create(2) {
        Ok(id) => id,
        Err(e) => {
            let _ = shared_channel::release_handle_ref(cmd);
            let _ = shared_channel::release_handle_ref(advisor);
            let _ = shared_channel::release_handle_ref(plant);
            regions.release();
            return Outcome::fail(name, e);
        }
    };
    let telem_tail = match shared_channel::create(1) {
        Ok(id) => id,
        Err(e) => {
            let _ = shared_channel::release_handle_ref(telem_data);
            let _ = shared_channel::release_handle_ref(cmd);
            let _ = shared_channel::release_handle_ref(advisor);
            let _ = shared_channel::release_handle_ref(plant);
            regions.release();
            return Outcome::fail(name, e);
        }
    };
    let cleanup = |r: &M2Regions| {
        let _ = shared_channel::release_handle_ref(telem_tail);
        let _ = shared_channel::release_handle_ref(telem_data);
        let _ = shared_channel::release_handle_ref(cmd);
        let _ = shared_channel::release_handle_ref(advisor);
        let _ = shared_channel::release_handle_ref(plant);
        r.release();
    };

    let init_grants = [
        grant(plant, Rights::READ | Rights::WRITE),
        grant(advisor, Rights::READ | Rights::WRITE),
        grant(cmd, Rights::READ | Rights::WRITE),
        grant(telem_data, Rights::READ | Rights::WRITE),
        grant(telem_tail, Rights::READ | Rights::WRITE),
    ];
    let pid = match spawn_m1_rt_ctrl(&["init", "$0", "$1", "$2", "$3", "$4"], &init_grants) {
        Ok(pid) => pid,
        Err(e) => {
            cleanup(&regions);
            return Outcome::fail(name, e);
        }
    };
    if proc::wait(pid) != Some(0) {
        cleanup(&regions);
        return Outcome::fail(name, "m1_rt_ctrl init failed");
    }

    let projector_grants = [
        grant(plant, Rights::READ),
        grant(cmd, Rights::READ),
        grant(telem_data, Rights::READ),
        grant(telem_tail, Rights::READ | Rights::WRITE),
        grant(regions.now, Rights::READ | Rights::WRITE),
        grant(regions.delta_data, Rights::READ | Rights::WRITE),
        grant(regions.delta_tail, Rights::READ | Rights::WRITE),
    ];
    let pid = match spawn_world_projector(
        &["run", "$0", "$1", "$2", "$3", "$4", "$5", "$6", "4"],
        &projector_grants,
    ) {
        Ok(pid) => pid,
        Err(e) => {
            cleanup(&regions);
            return Outcome::fail(name, e);
        }
    };
    let rc = proc::wait(pid);
    let verified = if rc == Some(0) {
        m2_verify_context(&regions)
    } else {
        Err("world_projector run failed")
    };
    cleanup(&regions);
    let active1 = shared_channel::active_count();
    match (rc, verified, active1 == active0) {
        (Some(0), Ok(()), true) => Outcome::pass(name),
        (Some(c), Err(e), _) => {
            crate::kprintln!("bus_test: {name} rc={c} verify={e}");
            Outcome::fail(name, "world_projector context publication failed")
        }
        _ => Outcome::fail(name, "world_projector context leaked SHM"),
    }
}

fn test_m2_quota_probe() -> Outcome {
    let name = "m2.quota_probe";
    let active0 = shared_channel::active_count();
    let pid = match spawn_m2_llm_worker(&["quota_probe", "64"], &[]) {
        Ok(pid) => pid,
        Err(e) => return Outcome::fail(name, e),
    };
    let rc = proc::wait(pid);
    let active1 = shared_channel::active_count();
    match (rc, active1 == active0) {
        (Some(0), true) => Outcome::pass(name),
        (Some(c), _) => {
            crate::kprintln!("bus_test: {name} rc={c} active=({active0}->{active1})");
            Outcome::fail(name, "m2 quota probe failed or leaked SHM")
        }
        _ => Outcome::fail(name, "m2 quota probe failed to reap"),
    }
}

fn test_m2_m1_coexist_with_m2_worker() -> Outcome {
    let name = "m2.m1_coexist_with_m2_worker";
    let active0 = shared_channel::active_count();
    let regions = match M2Regions::create() {
        Ok(r) => r,
        Err(e) => return Outcome::fail(name, e),
    };

    // M1 regions: plant, advisor, cmd, telemetry payload, telemetry tail.
    let plant = match shared_channel::create(2) {
        Ok(id) => id,
        Err(e) => {
            regions.release();
            return Outcome::fail(name, e);
        }
    };
    let advisor = match shared_channel::create(2) {
        Ok(id) => id,
        Err(e) => {
            let _ = shared_channel::release_handle_ref(plant);
            regions.release();
            return Outcome::fail(name, e);
        }
    };
    let cmd = match shared_channel::create(2) {
        Ok(id) => id,
        Err(e) => {
            let _ = shared_channel::release_handle_ref(plant);
            let _ = shared_channel::release_handle_ref(advisor);
            regions.release();
            return Outcome::fail(name, e);
        }
    };
    let telem_data = match shared_channel::create(2) {
        Ok(id) => id,
        Err(e) => {
            let _ = shared_channel::release_handle_ref(plant);
            let _ = shared_channel::release_handle_ref(advisor);
            let _ = shared_channel::release_handle_ref(cmd);
            regions.release();
            return Outcome::fail(name, e);
        }
    };
    let telem_tail = match shared_channel::create(1) {
        Ok(id) => id,
        Err(e) => {
            let _ = shared_channel::release_handle_ref(plant);
            let _ = shared_channel::release_handle_ref(advisor);
            let _ = shared_channel::release_handle_ref(cmd);
            let _ = shared_channel::release_handle_ref(telem_data);
            regions.release();
            return Outcome::fail(name, e);
        }
    };

    let init_grants = [
        grant(plant, Rights::READ | Rights::WRITE),
        grant(advisor, Rights::READ | Rights::WRITE),
        grant(cmd, Rights::READ | Rights::WRITE),
        grant(telem_data, Rights::READ | Rights::WRITE),
        grant(telem_tail, Rights::READ | Rights::WRITE),
    ];
    let pid = match spawn_m1_rt_ctrl(&["init", "$0", "$1", "$2", "$3", "$4"], &init_grants) {
        Ok(pid) => pid,
        Err(e) => {
            let _ = shared_channel::release_handle_ref(telem_tail);
            let _ = shared_channel::release_handle_ref(telem_data);
            let _ = shared_channel::release_handle_ref(cmd);
            let _ = shared_channel::release_handle_ref(advisor);
            let _ = shared_channel::release_handle_ref(plant);
            regions.release();
            return Outcome::fail(name, e);
        }
    };
    if proc::wait(pid) != Some(0) {
        let _ = shared_channel::release_handle_ref(telem_tail);
        let _ = shared_channel::release_handle_ref(telem_data);
        let _ = shared_channel::release_handle_ref(cmd);
        let _ = shared_channel::release_handle_ref(advisor);
        let _ = shared_channel::release_handle_ref(plant);
        regions.release();
        return Outcome::fail(name, "m1_rt_ctrl init failed");
    }
    if let Err(e) = m2_seed(&regions) {
        let _ = shared_channel::release_handle_ref(telem_tail);
        let _ = shared_channel::release_handle_ref(telem_data);
        let _ = shared_channel::release_handle_ref(cmd);
        let _ = shared_channel::release_handle_ref(advisor);
        let _ = shared_channel::release_handle_ref(plant);
        regions.release();
        return Outcome::fail(name, e);
    }

    let rt_grants = [
        grant(plant, Rights::READ | Rights::WRITE),
        grant(advisor, Rights::READ),
        grant(cmd, Rights::READ | Rights::WRITE),
        grant(telem_data, Rights::READ | Rights::WRITE),
        grant(telem_tail, Rights::READ | Rights::WRITE),
    ];
    let ai_grants = [
        grant(plant, Rights::READ),
        grant(advisor, Rights::READ | Rights::WRITE),
    ];
    let projector_grants = [
        grant(plant, Rights::READ),
        grant(cmd, Rights::READ),
        grant(telem_data, Rights::READ),
        grant(telem_tail, Rights::READ | Rights::WRITE),
        grant(regions.now, Rights::READ | Rights::WRITE),
        grant(regions.delta_data, Rights::READ | Rights::WRITE),
        grant(regions.delta_tail, Rights::READ | Rights::WRITE),
    ];
    let worker_grants = [
        grant(regions.now, Rights::READ),
        grant(regions.delta_data, Rights::READ),
        grant(regions.delta_tail, Rights::READ | Rights::WRITE),
        grant(regions.req_data, Rights::READ),
        grant(regions.req_tail, Rights::READ | Rights::WRITE),
        grant(regions.resp_data, Rights::READ | Rights::WRITE),
        grant(regions.resp_tail, Rights::READ | Rights::WRITE),
    ];

    crate::kprintln!("M1_WINDOW begin test={name} split={}", split_control_cpus());
    // Loading a peer can take hundreds of releases under emulation.
    // Make the complete workload runnable before arming the absolute grid.
    let background = split_control_cpus().then_some(1u32);
    let ai_pid = match spawn_m1_ai_worker(&["coexist", "$0", "$1"], &ai_grants) {
        Ok(pid) => pid,
        Err(e) => {
            let _ = shared_channel::release_handle_ref(telem_tail);
            let _ = shared_channel::release_handle_ref(telem_data);
            let _ = shared_channel::release_handle_ref(cmd);
            let _ = shared_channel::release_handle_ref(advisor);
            let _ = shared_channel::release_handle_ref(plant);
            regions.release();
            return Outcome::fail(name, e);
        }
    };
    let proj_pid = match proc::spawn_with_grants_affinity_and_class(
        "world_projector",
        &["live_run", "$0", "$1", "$2", "$3", "$4", "$5", "$6", "8"],
        &projector_grants,
        background,
        proc::SchedClass::Normal,
    ) {
        Ok((pid, _)) => pid,
        Err(e) => {
            let _ = proc::terminate(ai_pid, -9);
            let _ = proc::wait(ai_pid);
            let _ = shared_channel::release_handle_ref(telem_tail);
            let _ = shared_channel::release_handle_ref(telem_data);
            let _ = shared_channel::release_handle_ref(cmd);
            let _ = shared_channel::release_handle_ref(advisor);
            let _ = shared_channel::release_handle_ref(plant);
            regions.release();
            return Outcome::fail(name, e);
        }
    };
    let worker_pid = match proc::spawn_with_grants_affinity_and_class(
        "m2_llm_worker",
        &["live_run", "$0", "$1", "$2", "$3", "$4", "$5", "$6", "1"],
        &worker_grants,
        background,
        proc::SchedClass::BestEffort,
    ) {
        Ok((pid, _)) => pid,
        Err(e) => {
            let _ = proc::terminate(proj_pid, -9);
            let _ = proc::wait(proj_pid);
            let _ = proc::terminate(ai_pid, -9);
            let _ = proc::wait(ai_pid);
            let _ = shared_channel::release_handle_ref(telem_tail);
            let _ = shared_channel::release_handle_ref(telem_data);
            let _ = shared_channel::release_handle_ref(cmd);
            let _ = shared_channel::release_handle_ref(advisor);
            let _ = shared_channel::release_handle_ref(plant);
            regions.release();
            return Outcome::fail(name, e);
        }
    };
    let rt_pid = match spawn_m1_rt_ctrl(&["coexist", "$0", "$1", "$2", "$3", "$4"], &rt_grants) {
        Ok(pid) => pid,
        Err(e) => {
            let _ = proc::terminate(worker_pid, -9);
            let _ = proc::wait(worker_pid);
            let _ = proc::terminate(proj_pid, -9);
            let _ = proc::wait(proj_pid);
            let _ = proc::terminate(ai_pid, -9);
            let _ = proc::wait(ai_pid);
            let _ = shared_channel::release_handle_ref(telem_tail);
            let _ = shared_channel::release_handle_ref(telem_data);
            let _ = shared_channel::release_handle_ref(cmd);
            let _ = shared_channel::release_handle_ref(advisor);
            let _ = shared_channel::release_handle_ref(plant);
            regions.release();
            return Outcome::fail(name, e);
        }
    };
    let rt_rc = proc::wait(rt_pid);
    let ai_rc = proc::wait(ai_pid);
    let proj_rc = proc::wait(proj_pid);
    let worker_rc = proc::wait(worker_pid);
    crate::kprintln!("M1_WINDOW end test={name} rt={rt_rc:?} ai={ai_rc:?} projector={proj_rc:?} worker={worker_rc:?}");

    // Cross-process check: a separate worker verifier reads the response
    // ring. Context deltas are consumed by the worker (SPSC ring), so the
    // dedicated `m2.world_projector_context` test verifies them without a
    // competing consumer.
    let response_ok = if worker_rc == Some(0) {
        m2_verify_response(&regions)
    } else {
        Err("m2 worker failed under M1 load")
    };

    let _ = shared_channel::release_handle_ref(telem_tail);
    let _ = shared_channel::release_handle_ref(telem_data);
    let _ = shared_channel::release_handle_ref(cmd);
    let _ = shared_channel::release_handle_ref(advisor);
    let _ = shared_channel::release_handle_ref(plant);
    regions.release();
    let active1 = shared_channel::active_count();
    if rt_rc == Some(0)
        && ai_rc == Some(0)
        && proj_rc == Some(0)
        && worker_rc == Some(0)
        && response_ok.is_ok()
        && active1 == active0
    {
        Outcome::pass(name)
    } else {
        crate::kprintln!(
            "bus_test: {name} rt={rt_rc:?} ai={ai_rc:?} proj={proj_rc:?} worker={worker_rc:?} active=({active0}->{active1})"
        );
        Outcome::fail(name, "M1 + M2 coexistence failed or leaked SHM")
    }
}

fn test_m1_rt_ctrl_standalone() -> Outcome {
    let name = "m1.rt_ctrl_standalone";
    let pid = match spawn_m1_rt_ctrl(&["standalone"], &[]) {
        Ok(pid) => pid,
        Err(e) => return Outcome::fail(name, e),
    };
    match proc::wait(pid) {
        Some(0) => Outcome::pass(name),
        Some(c) => {
            crate::kprintln!("m1_rt_ctrl standalone rc={c}");
            Outcome::fail(name, "m1_rt_ctrl standalone exit was not 0")
        }
        None => Outcome::fail(name, "m1_rt_ctrl standalone failed to reap"),
    }
}

fn test_m1_rt_ctrl_coexist_with_ai_worker() -> Outcome {
    let name = "m1.rt_ctrl_coexist_with_ai_worker";
    let active0 = shared_channel::active_count();
    let plant_id = match shared_channel::create(2) {
        Ok(id) => id,
        Err(e) => return Outcome::fail(name, e),
    };
    let advisor_id = match shared_channel::create(2) {
        Ok(id) => id,
        Err(e) => {
            let _ = shared_channel::release_handle_ref(plant_id);
            return Outcome::fail(name, e);
        }
    };
    let cmd_id = match shared_channel::create(2) {
        Ok(id) => id,
        Err(e) => {
            let _ = shared_channel::release_handle_ref(plant_id);
            let _ = shared_channel::release_handle_ref(advisor_id);
            return Outcome::fail(name, e);
        }
    };
    let telem_data_id = match shared_channel::create(2) {
        Ok(id) => id,
        Err(e) => {
            let _ = shared_channel::release_handle_ref(plant_id);
            let _ = shared_channel::release_handle_ref(advisor_id);
            let _ = shared_channel::release_handle_ref(cmd_id);
            return Outcome::fail(name, e);
        }
    };
    let telem_tail_id = match shared_channel::create(1) {
        Ok(id) => id,
        Err(e) => {
            let _ = shared_channel::release_handle_ref(plant_id);
            let _ = shared_channel::release_handle_ref(advisor_id);
            let _ = shared_channel::release_handle_ref(cmd_id);
            let _ = shared_channel::release_handle_ref(telem_data_id);
            return Outcome::fail(name, e);
        }
    };

    let release_all = || {
        let _ = shared_channel::release_handle_ref(plant_id);
        let _ = shared_channel::release_handle_ref(advisor_id);
        let _ = shared_channel::release_handle_ref(cmd_id);
        let _ = shared_channel::release_handle_ref(telem_data_id);
        let _ = shared_channel::release_handle_ref(telem_tail_id);
    };

    let init_grants = [
        HandleGrant {
            kind: ObjectKind::Memory,
            object_id: plant_id,
            rights: Rights::READ | Rights::WRITE,
        },
        HandleGrant {
            kind: ObjectKind::Memory,
            object_id: advisor_id,
            rights: Rights::READ | Rights::WRITE,
        },
        HandleGrant {
            kind: ObjectKind::Memory,
            object_id: cmd_id,
            rights: Rights::READ | Rights::WRITE,
        },
        HandleGrant {
            kind: ObjectKind::Memory,
            object_id: telem_data_id,
            rights: Rights::READ | Rights::WRITE,
        },
        HandleGrant {
            kind: ObjectKind::Memory,
            object_id: telem_tail_id,
            rights: Rights::READ | Rights::WRITE,
        },
    ];
    let init_pid = match spawn_m1_rt_ctrl(&["init", "$0", "$1", "$2", "$3", "$4"], &init_grants) {
        Ok(pid) => pid,
        Err(e) => {
            release_all();
            return Outcome::fail(name, e);
        }
    };
    if proc::wait(init_pid) != Some(0) {
        release_all();
        return Outcome::fail(name, "m1_rt_ctrl init failed");
    }

    let rt_grants = [
        HandleGrant {
            kind: ObjectKind::Memory,
            object_id: plant_id,
            rights: Rights::READ | Rights::WRITE,
        },
        HandleGrant {
            kind: ObjectKind::Memory,
            object_id: advisor_id,
            rights: Rights::READ,
        },
        HandleGrant {
            kind: ObjectKind::Memory,
            object_id: cmd_id,
            rights: Rights::READ | Rights::WRITE,
        },
        HandleGrant {
            kind: ObjectKind::Memory,
            object_id: telem_data_id,
            rights: Rights::READ | Rights::WRITE,
        },
        HandleGrant {
            kind: ObjectKind::Memory,
            object_id: telem_tail_id,
            rights: Rights::READ | Rights::WRITE,
        },
    ];
    let ai_grants = [
        HandleGrant {
            kind: ObjectKind::Memory,
            object_id: plant_id,
            rights: Rights::READ,
        },
        HandleGrant {
            kind: ObjectKind::Memory,
            object_id: advisor_id,
            rights: Rights::READ | Rights::WRITE,
        },
    ];

    // Loading a peer can take hundreds of releases under emulation.
    // Make the complete workload runnable before arming the absolute grid.
    let ai_pid = match spawn_m1_ai_worker(&["coexist", "$0", "$1"], &ai_grants) {
        Ok(pid) => pid,
        Err(e) => {
            release_all();
            return Outcome::fail(name, e);
        }
    };
    let rt_pid = match spawn_m1_rt_ctrl(&["coexist", "$0", "$1", "$2", "$3", "$4"], &rt_grants) {
        Ok(pid) => pid,
        Err(e) => {
            let _ = proc::terminate(ai_pid, -9);
            let _ = proc::wait(ai_pid);
            release_all();
            return Outcome::fail(name, e);
        }
    };

    release_all();
    let rt_rc = proc::wait(rt_pid);
    let ai_rc = proc::wait(ai_pid);
    let active_after = shared_channel::active_count();
    if rt_rc == Some(0) && ai_rc == Some(0) && active_after == active0 {
        Outcome::pass(name)
    } else {
        crate::kprintln!(
            "bus_test: {name} rt_rc={rt_rc:?} ai_rc={ai_rc:?} active=({active0}->{active_after})"
        );
        Outcome::fail(
            name,
            "m1_rt_ctrl + m1_ai_worker coexistence failed or leaked SHM",
        )
    }
}

fn test_m1_ai_worker_coexist() -> Outcome {
    let name = "m1.ai_worker_coexist";
    let pid = match spawn_m1_ai_worker(&["coexist"], &[]) {
        Ok(pid) => pid,
        Err(e) => return Outcome::fail(name, e),
    };
    match proc::wait(pid) {
        Some(0) => Outcome::pass(name),
        Some(c) => {
            crate::kprintln!("m1_ai_worker coexist rc={c}");
            Outcome::fail(name, "m1_ai_worker coexist exit was not 0")
        }
        None => Outcome::fail(name, "m1_ai_worker coexist failed to reap"),
    }
}

fn test_m1_ai_worker_rogue_write() -> Outcome {
    let name = "m1.ai_worker_rogue_write";
    let id = match shared_channel::create(1) {
        Ok(id) => id,
        Err(e) => return Outcome::fail(name, e),
    };
    let Some(phys) = shared_channel::phys_base(id) else {
        let _ = shared_channel::release_handle_ref(id);
        return Outcome::fail(name, "missing phys_base");
    };
    const SENTINEL: u32 = 0x1234_5678;
    unsafe {
        core::ptr::write_volatile(phys as *mut u32, SENTINEL);
    }
    let grants = [HandleGrant {
        kind: ObjectKind::Memory,
        object_id: id,
        rights: Rights::READ,
    }];
    let pid = match spawn_m1_ai_worker(&["rogue_write", "$0"], &grants) {
        Ok(pid) => pid,
        Err(e) => {
            let _ = shared_channel::release_handle_ref(id);
            return Outcome::fail(name, e);
        }
    };
    let rc = proc::wait(pid);
    let intact = unsafe { core::ptr::read_volatile(phys as *const u32) == SENTINEL };
    let _ = shared_channel::release_handle_ref(id);
    match rc {
        Some(c) if c < 0 && intact => Outcome::pass(name),
        Some(c) => {
            crate::kprintln!("m1_ai_worker rogue_write rc={c} intact={intact}");
            Outcome::fail(
                name,
                "rogue_write was not faulted cleanly or corrupted the page",
            )
        }
        None => Outcome::fail(name, "rogue_write child failed to reap"),
    }
}

fn cpus() -> usize {
    crate::scheduler::active_cpus()
}

// The bus battery owns or explicitly pins every raw CR3 it passes here. These
// helpers keep that test-only lifetime contract in one place while the public
// shared-channel primitives remain unsafe for arbitrary callers.
fn raw_map(region_id: shared_channel::RegionId, cr3: u64, vaddr: u64) -> Result<(), &'static str> {
    unsafe { shared_channel::map_into_cr3(region_id, cr3, vaddr) }
}

fn raw_map_with_prot(
    region_id: shared_channel::RegionId,
    cr3: u64,
    vaddr: Option<u64>,
    prot: crate::mm::shm_model::ShmProt,
) -> Result<u64, &'static str> {
    unsafe { shared_channel::map_into_cr3_with_prot(region_id, cr3, vaddr, prot) }
}

fn raw_unmap(
    region_id: shared_channel::RegionId,
    cr3: u64,
    vaddr: u64,
) -> Result<(), &'static str> {
    unsafe { shared_channel::unmap_cr3(region_id, cr3, vaddr) }
}

fn raw_destroy(region_id: shared_channel::RegionId) -> Result<(), &'static str> {
    unsafe { shared_channel::destroy(region_id) }
}

fn cpu_mask_of(pid: u16) -> u32 {
    proc::thread_of(pid)
        .and_then(proc::thread_stats)
        .map(|s| s.cpu_mask)
        .unwrap_or(0)
}

fn thread_is_dead_of(pid: u16) -> bool {
    proc::thread_of(pid)
        .and_then(proc::thread_stats)
        .map(|s| s.state.is_dead())
        .unwrap_or(true)
}

fn thread_is_blocked_of(pid: u16) -> bool {
    proc::thread_of(pid)
        .and_then(proc::thread_stats)
        .map(|s| s.state == ThreadState::Blocked)
        .unwrap_or(false)
}

fn spin_until(pred: &dyn Fn() -> bool, budget: usize) -> bool {
    for _ in 0..budget {
        if pred() {
            return true;
        }
        let _ = proc::sched_step();
    }
    pred()
}

fn test_shm_handle_and_grant_policy() -> Outcome {
    let name = "bus.shm_handle_and_grant_policy";
    match proc::run("bus_pub", &["grant_self_test"]) {
        Ok(0) => {}
        Ok(_) => return Outcome::fail(name, "bus_pub grant_self_test exited non-zero"),
        Err(e) => return Outcome::fail(name, e),
    }

    let id = match shared_channel::create(1) {
        Ok(id) => id,
        Err(e) => return Outcome::fail(name, e),
    };
    let grant_ro = [HandleGrant {
        kind: ObjectKind::Memory,
        object_id: id,
        rights: Rights::READ,
    }];
    let sub_ro = match proc::spawn_with_grants("bus_sub", &["bad_grant", "$0"], &grant_ro) {
        Ok((pid, _)) => pid,
        Err(e) => {
            let _ = shared_channel::release_handle_ref(id);
            return Outcome::fail(name, e);
        }
    };
    if proc::wait(sub_ro) != Some(0) {
        let _ = shared_channel::release_handle_ref(id);
        return Outcome::fail(name, "bad_grant sub exited non-zero");
    }

    // Kernel-verified cross-process grant cannot raise rights.
    let grant_rog = [HandleGrant {
        kind: ObjectKind::Memory,
        object_id: id,
        rights: Rights::READ | Rights::GRANT,
    }];
    let (p1, h1s) = match proc::spawn_with_grants("bus_sub", &["wait_park", "$0"], &grant_rog) {
        Ok(v) => v,
        Err(e) => {
            let _ = shared_channel::release_handle_ref(id);
            return Outcome::fail(name, e);
        }
    };
    let (p2, _) = match proc::spawn_with_grants("bus_sub", &["wait_park", "$0"], &grant_ro) {
        Ok(v) => v,
        Err(e) => {
            let _ = proc::terminate(p1, -9);
            let _ = proc::wait(p1);
            let _ = shared_channel::release_handle_ref(id);
            return Outcome::fail(name, e);
        }
    };
    // Cannot escalate RO+GRANT handle into RW on target.
    if proc::grant_port_handle(p1, h1s[0], p2, Rights::READ | Rights::WRITE).is_ok() {
        let _ = proc::terminate(p1, -9);
        let _ = proc::terminate(p2, -9);
        let _ = proc::wait(p1);
        let _ = proc::wait(p2);
        let _ = shared_channel::release_handle_ref(id);
        return Outcome::fail(name, "grant raised rights above source");
    }
    // Can attenuate to READ.
    let granted_ok = proc::grant_port_handle(p1, h1s[0], p2, Rights::READ).is_ok();
    let _ = proc::terminate(p1, -9);
    let _ = proc::terminate(p2, -9);
    let _ = proc::wait(p1);
    let _ = proc::wait(p2);
    let _ = shared_channel::release_handle_ref(id);

    if granted_ok {
        Outcome::pass(name)
    } else {
        Outcome::fail(name, "valid attenuated READ grant refused")
    }
}

fn test_ro_write_fault_contained() -> Outcome {
    let name = "bus.ro_write_fault_contained";
    let id = match shared_channel::create(1) {
        Ok(id) => id,
        Err(e) => return Outcome::fail(name, e),
    };
    let Some(phys) = shared_channel::phys_base(id) else {
        let _ = shared_channel::release_handle_ref(id);
        return Outcome::fail(name, "missing phys_base");
    };
    const SENTINEL: u32 = 0x1234_5678;
    unsafe {
        core::ptr::write_volatile(phys as *mut u32, SENTINEL);
    }
    let grants = [HandleGrant {
        kind: ObjectKind::Memory,
        object_id: id,
        rights: Rights::READ,
    }];
    let pid = match proc::spawn_with_grants("bus_sub", &["ro_fault", "$0"], &grants) {
        Ok((pid, _)) => pid,
        Err(e) => {
            let _ = shared_channel::release_handle_ref(id);
            return Outcome::fail(name, e);
        }
    };
    let rc = proc::wait(pid);
    let intact = unsafe { core::ptr::read_volatile(phys as *const u32) == SENTINEL };
    let _ = shared_channel::release_handle_ref(id);

    match rc {
        Some(c) if c < 0 && intact => Outcome::pass(name),
        Some(c) => {
            crate::kprintln!("bus_test: ro_write_fault rc={c} intact={intact}");
            Outcome::fail(name, "ro write was not faulted cleanly or corrupted page")
        }
        None => Outcome::fail(name, "ro_fault child failed to reap"),
    }
}

fn test_kind1_1m_cross_cpu() -> Outcome {
    let name = "bus.kind1_1m_cross_cpu";
    if cpus() < 2 {
        return Outcome::skip(name, "single scheduling cpu; needs >= 2");
    }
    let id = match shared_channel::create(2) {
        Ok(id) => id,
        Err(e) => return Outcome::fail(name, e),
    };
    let pub_grants = [HandleGrant {
        kind: ObjectKind::Memory,
        object_id: id,
        rights: Rights::READ | Rights::WRITE,
    }];
    let sub_grants = [HandleGrant {
        kind: ObjectKind::Memory,
        object_id: id,
        rights: Rights::READ,
    }];
    let pub_pid = match proc::spawn_with_grants("bus_pub", &["k1", "$0", "1000000"], &pub_grants) {
        Ok((pid, _)) => pid,
        Err(e) => {
            let _ = shared_channel::release_handle_ref(id);
            return Outcome::fail(name, e);
        }
    };
    let _ = proc::set_affinity(pub_pid, 1 << 0);

    let sub_pid = match proc::spawn_with_grants("bus_sub", &["k1", "$0", "1000000"], &sub_grants) {
        Ok((pid, _)) => pid,
        Err(e) => {
            let _ = proc::terminate(pub_pid, -9);
            let _ = proc::wait(pub_pid);
            let _ = shared_channel::release_handle_ref(id);
            return Outcome::fail(name, e);
        }
    };
    let _ = proc::set_affinity(sub_pid, 1 << 1);

    let done = spin_until(
        &|| thread_is_dead_of(pub_pid) && thread_is_dead_of(sub_pid),
        120_000,
    );
    let pub_mask = cpu_mask_of(pub_pid);
    let sub_mask = cpu_mask_of(sub_pid);
    if !done {
        let _ = proc::terminate(pub_pid, -9);
        let _ = proc::terminate(sub_pid, -9);
    }
    let pub_rc = proc::wait(pub_pid);
    let sub_rc = proc::wait(sub_pid);
    let _ = shared_channel::release_handle_ref(id);

    if done
        && pub_rc == Some(0)
        && sub_rc == Some(0)
        && (pub_mask & 1) != 0
        && (sub_mask & 2) != 0
        && pub_mask != sub_mask
    {
        Outcome::pass(name)
    } else {
        crate::kprintln!(
            "bus_test: kind1_1m done={done} pub_rc={pub_rc:?} sub_rc={sub_rc:?} masks=({pub_mask:#x},{sub_mask:#x})"
        );
        Outcome::fail(
            name,
            "1M kind1 cross-cpu run failed or did not run on distinct CPUs",
        )
    }
}

fn test_kind2_spsc_cross_cpu() -> Outcome {
    let name = "bus.kind2_spsc_cross_cpu";
    if cpus() < 2 {
        return Outcome::skip(name, "single scheduling cpu; needs >= 2");
    }
    let data_id = match shared_channel::create(2) {
        Ok(id) => id,
        Err(e) => return Outcome::fail(name, e),
    };
    let tail_id = match shared_channel::create(1) {
        Ok(id) => id,
        Err(e) => {
            let _ = shared_channel::release_handle_ref(data_id);
            return Outcome::fail(name, e);
        }
    };
    let pub_grants = [
        HandleGrant {
            kind: ObjectKind::Memory,
            object_id: data_id,
            rights: Rights::READ | Rights::WRITE,
        },
        HandleGrant {
            kind: ObjectKind::Memory,
            object_id: tail_id,
            rights: Rights::READ,
        },
    ];
    let sub_grants = [
        HandleGrant {
            kind: ObjectKind::Memory,
            object_id: data_id,
            rights: Rights::READ,
        },
        HandleGrant {
            kind: ObjectKind::Memory,
            object_id: tail_id,
            rights: Rights::READ | Rights::WRITE,
        },
    ];
    let pub_pid = match proc::spawn_with_grants("bus_pub", &["k2", "$0", "$1", "4096"], &pub_grants)
    {
        Ok((pid, _)) => pid,
        Err(e) => {
            let _ = shared_channel::release_handle_ref(tail_id);
            let _ = shared_channel::release_handle_ref(data_id);
            return Outcome::fail(name, e);
        }
    };
    let _ = proc::set_affinity(pub_pid, 1 << 0);

    let sub_pid = match proc::spawn_with_grants("bus_sub", &["k2", "$0", "$1", "4096"], &sub_grants)
    {
        Ok((pid, _)) => pid,
        Err(e) => {
            let _ = proc::terminate(pub_pid, -9);
            let _ = proc::wait(pub_pid);
            let _ = shared_channel::release_handle_ref(tail_id);
            let _ = shared_channel::release_handle_ref(data_id);
            return Outcome::fail(name, e);
        }
    };
    let _ = proc::set_affinity(sub_pid, 1 << 1);

    let done = spin_until(
        &|| thread_is_dead_of(pub_pid) && thread_is_dead_of(sub_pid),
        120_000,
    );
    let pub_mask = cpu_mask_of(pub_pid);
    let sub_mask = cpu_mask_of(sub_pid);
    if !done {
        let _ = proc::terminate(pub_pid, -9);
        let _ = proc::terminate(sub_pid, -9);
    }
    let pub_rc = proc::wait(pub_pid);
    let sub_rc = proc::wait(sub_pid);
    let _ = shared_channel::release_handle_ref(tail_id);
    let _ = shared_channel::release_handle_ref(data_id);

    if done
        && pub_rc == Some(0)
        && sub_rc == Some(0)
        && (pub_mask & 1) != 0
        && (sub_mask & 2) != 0
        && pub_mask != sub_mask
    {
        Outcome::pass(name)
    } else {
        crate::kprintln!(
            "bus_test: kind2_spsc done={done} pub_rc={pub_rc:?} sub_rc={sub_rc:?} masks=({pub_mask:#x},{sub_mask:#x})"
        );
        Outcome::fail(name, "kind2 spsc cross-cpu run failed")
    }
}

fn test_registry_register_lookup() -> Outcome {
    use alloc::format;

    let name = "bus.registry_register_lookup";
    const TOPIC: &str = "robot/arm0/joint_state";
    const VERSION: &str = "1";
    const SLOT: &str = "64";
    const SIZE: &str = "8192";
    const REREGISTRATIONS: u32 = 70;

    let active0 = shared_channel::active_count();
    let refusals0 = shared_channel::shared_free_refusals();
    let res0 = proc::resource_counts();

    // One request port: registry RECV, clients SEND. Each subscriber creates
    // and grants its own reply port, so the registry needs no global reply
    // endpoint. Pass only the request id and `-` (`argc == 3`, no `argv[3]`) to
    // verify `bus_registry` does not read past `argv[2]`.
    let request_port = crate::ipc::port_create();
    if request_port == 0 {
        return Outcome::fail(name, "could not create registry request port");
    }
    let request_s = format!("{request_port}");

    let registry_grants = [HandleGrant {
        kind: ObjectKind::Port,
        object_id: request_port,
        rights: proc::RIGHT_RECV,
    }];
    let registry_args = [request_s.as_str(), "-"];
    let registry = match proc::spawn_with_grants("bus_registry", &registry_args, &registry_grants) {
        Ok((pid, _)) => pid,
        Err(e) => return Outcome::fail(name, e),
    };
    let registry_s = format!("{registry}");

    // Publisher: SEND on requests; it grants its region to the registry by pid.
    // Re-register the same topic 70 times (> MAX_HANDLES = 64) to prove that
    // `bus_registry` closes every replaced handle and frees every replaced
    // region's frames instead of exhausting its 64-slot handle table.
    let publisher_grants = [HandleGrant {
        kind: ObjectKind::Port,
        object_id: request_port,
        rights: proc::RIGHT_SEND,
    }];
    for iter in 0..REREGISTRATIONS {
        let epoch_s = format!("{}", iter + 1);
        let tag_s = format!("{}", 5100 + iter);
        let publisher_args = [
            "registry",
            request_s.as_str(),
            registry_s.as_str(),
            TOPIC,
            VERSION,
            SLOT,
            epoch_s.as_str(),
            tag_s.as_str(),
        ];
        let publisher = match proc::spawn_with_grants("bus_pub", &publisher_args, &publisher_grants)
        {
            Ok((pid, _)) => pid,
            Err(e) => {
                let _ = proc::terminate(registry, -9);
                let _ = proc::wait(registry);
                return Outcome::fail(name, e);
            }
        };
        let pub_rc = proc::wait(publisher);
        if pub_rc != Some(0) {
            let _ = proc::terminate(registry, -9);
            let _ = proc::wait(registry);
            crate::kprintln!("bus_test: registry reregister iter={iter} pub_rc={pub_rc:?}");
            return Outcome::fail(name, "publisher reregistration failed");
        }
        // Wait for `bus_registry` to drain the Register request and close the
        // replaced handle so at most one registered region remains active and
        // the registry holds only 2 handles (request port + topic region).
        let settled = spin_until(
            &|| {
                shared_channel::active_count() == active0 + 1
                    && proc::resource_counts().handles == res0.handles + 2
            },
            20_000,
        );
        if !settled {
            let active_now = shared_channel::active_count();
            let handles_now = proc::resource_counts().handles;
            let _ = proc::terminate(registry, -9);
            let _ = proc::wait(registry);
            crate::kprintln!(
                "bus_test: registry leak iter={iter} active={active_now} (expected {}) handles={handles_now} (expected {})",
                active0 + 1,
                res0.handles + 2
            );
            return Outcome::fail(name, "registry leaked replaced handle or shm region");
        }
    }

    // Subscriber: SEND on requests and RECV/SEND on a fresh, launcher-created
    // reply port (its SEND right only saturates the test queue). It grants the
    // registry SEND itself, then the registry must retain and retry the lookup
    // reply instead of dropping it.
    let reply_port = crate::ipc::port_create();
    if reply_port == 0 {
        let _ = proc::terminate(registry, -9);
        let _ = proc::wait(registry);
        return Outcome::fail(name, "could not create subscriber reply port");
    }
    let reply_s = format!("{reply_port}");
    let subscriber_grants = [
        HandleGrant {
            kind: ObjectKind::Port,
            object_id: request_port,
            rights: proc::RIGHT_SEND,
        },
        HandleGrant {
            kind: ObjectKind::Port,
            object_id: reply_port,
            rights: proc::RIGHT_RECV | proc::RIGHT_SEND | Rights::GRANT,
        },
    ];
    let subscriber_args = [
        "registry_lookup",
        request_s.as_str(),
        reply_s.as_str(),
        registry_s.as_str(),
        TOPIC,
        VERSION,
        SIZE,
        "fill",
    ];
    let subscriber = match proc::spawn_with_grants("bus_sub", &subscriber_args, &subscriber_grants)
    {
        Ok((pid, _)) => pid,
        Err(e) => {
            let _ = proc::terminate(registry, -9);
            let _ = proc::wait(registry);
            return Outcome::fail(name, e);
        }
    };
    let sub_rc = proc::wait(subscriber);
    let reply_closed = spin_until(
        &|| proc::resource_counts().handles == res0.handles + 2,
        20_000,
    );

    // A second subscriber fills its private reply port and exits without
    // draining it. The registry must retry, observe that the subscriber is dead,
    // and drop the pending reply/reply-port handle instead of stranding a grant.
    let abandon_reply_port = crate::ipc::port_create();
    if abandon_reply_port == 0 {
        let _ = proc::terminate(registry, -9);
        let _ = proc::wait(registry);
        return Outcome::fail(name, "could not create abandoned subscriber reply port");
    }
    let abandon_reply_s = format!("{abandon_reply_port}");
    let abandon_grants = [
        HandleGrant {
            kind: ObjectKind::Port,
            object_id: request_port,
            rights: proc::RIGHT_SEND,
        },
        HandleGrant {
            kind: ObjectKind::Port,
            object_id: abandon_reply_port,
            rights: proc::RIGHT_RECV | proc::RIGHT_SEND | Rights::GRANT,
        },
    ];
    let abandon_args = [
        "registry_lookup",
        request_s.as_str(),
        abandon_reply_s.as_str(),
        registry_s.as_str(),
        TOPIC,
        VERSION,
        SIZE,
        "abandon",
    ];
    let abandon = match proc::spawn_with_grants("bus_sub", &abandon_args, &abandon_grants) {
        Ok((pid, _)) => pid,
        Err(e) => {
            let _ = proc::terminate(registry, -9);
            let _ = proc::wait(registry);
            return Outcome::fail(name, e);
        }
    };
    let abandon_rc = proc::wait(abandon);
    let orphan_closed = spin_until(
        &|| {
            if proc::resource_counts().handles != res0.handles + 2 {
                return false;
            }
            for _ in 0..32 {
                let _ = proc::sched_step();
                if proc::resource_counts().handles != res0.handles + 2 {
                    return false;
                }
            }
            thread_is_blocked_of(registry)
        },
        20_000,
    );

    let _ = proc::terminate(registry, -9);
    let _ = proc::wait(registry);

    let active1 = shared_channel::active_count();
    let refusals1 = shared_channel::shared_free_refusals();
    let res1 = proc::resource_counts();

    if sub_rc == Some(0)
        && reply_closed
        && abandon_rc == Some(0)
        && orphan_closed
        && active1 == active0
        && refusals1 == refusals0
        && res1.frames <= res0.frames
    {
        Outcome::pass(name)
    } else {
        crate::kprintln!(
            "bus_test: registry sub_rc={sub_rc:?} reply_closed={reply_closed} abandon_rc={abandon_rc:?} orphan_closed={orphan_closed} active {active0}->{active1} refusals {refusals0}->{refusals1} frames {}->{}",
            res0.frames,
            res1.frames
        );
        Outcome::fail(
            name,
            "registry 70-reregistration lookup or frame baseline check failed",
        )
    }
}

fn test_exit_and_kill_reclaim() -> Outcome {
    let name = "bus.exit_and_kill_reclaim";
    let res0 = proc::resource_counts();
    let active0 = shared_channel::active_count();
    let refusals0 = shared_channel::shared_free_refusals();

    // Case A & B: pub exit and sub exit while mapped without calling unmap/close.
    {
        let id = match shared_channel::create(2) {
            Ok(id) => id,
            Err(e) => return Outcome::fail(name, e),
        };
        let pub_g = [HandleGrant {
            kind: ObjectKind::Memory,
            object_id: id,
            rights: Rights::READ | Rights::WRITE,
        }];
        let sub_g = [HandleGrant {
            kind: ObjectKind::Memory,
            object_id: id,
            rights: Rights::READ,
        }];
        let p = proc::spawn_with_grants("bus_pub", &["exit_hold", "$0"], &pub_g)
            .map(|(p, _)| p)
            .ok();
        let s = proc::spawn_with_grants("bus_sub", &["wait_timeout", "$0", "99", "3"], &sub_g)
            .map(|(p, _)| p)
            .ok();
        if let Some(pp) = p {
            let _ = proc::wait(pp);
        }
        if let Some(sp) = s {
            let _ = proc::wait(sp);
        }
        let _ = shared_channel::release_handle_ref(id);
    }

    // Case C: kill subscriber while genuinely parked in SYS_WAIT.
    {
        let id = match shared_channel::create(1) {
            Ok(id) => id,
            Err(e) => return Outcome::fail(name, e),
        };
        let sub_g = [HandleGrant {
            kind: ObjectKind::Memory,
            object_id: id,
            rights: Rights::READ,
        }];
        let sub = match proc::spawn_with_grants("bus_sub", &["wait_park", "$0"], &sub_g) {
            Ok((pid, _)) => pid,
            Err(e) => {
                let _ = shared_channel::release_handle_ref(id);
                return Outcome::fail(name, e);
            }
        };
        let parked = spin_until(&|| thread_is_blocked_of(sub), 20_000);
        if !parked {
            let _ = proc::terminate(sub, -9);
            let _ = proc::wait(sub);
            let _ = shared_channel::release_handle_ref(id);
            return Outcome::fail(name, "wait_park subscriber never blocked");
        }
        let _ = proc::terminate(sub, -9);
        let _ = proc::wait(sub);
        let _ = shared_channel::release_handle_ref(id);
    }

    let res1 = proc::resource_counts();
    let active1 = shared_channel::active_count();
    let refusals1 = shared_channel::shared_free_refusals();
    let audit = proc::sched_audit();

    let ok = active1 == active0
        && refusals1 == refusals0
        && res1.handles == res0.handles
        && res1.frames <= res0.frames
        && audit.scan_no_wake_source == 0;
    if ok {
        Outcome::pass(name)
    } else {
        crate::kprintln!(
            "bus_test: reclaim mismatch active {active0}->{active1} refusals {refusals0}->{refusals1} frames {}->{} handles {}->{} stranded={}",
            res0.frames,
            res1.frames,
            res0.handles,
            res1.handles,
            audit.scan_no_wake_source
        );
        Outcome::fail(name, "reclaim leaked frames, regions, handles, or waiters")
    }
}

fn test_wait_wake_deadline_kill_10k() -> Outcome {
    let name = "bus.wait_wake_deadline_kill_10k";
    use crate::waitq_model::{
        BucketQueue, CompletionEvent, WaitEntry, WaitKey, WaitSlotState, WAIT_CANCELLED,
        WAIT_TIMED_OUT, WAIT_WOKEN,
    };

    let events = [
        CompletionEvent::Wake,
        CompletionEvent::Timeout,
        CompletionEvent::Cancel,
        CompletionEvent::Kill,
    ];
    let mut bucket = BucketQueue::new();
    let key = WaitKey::new(0x100_044);

    for iter in 0..10_000usize {
        let ev_a = events[iter & 3];
        let ev_b = events[(iter >> 2) & 3];
        let gen = (iter as u64) + 1;
        let tid = ((iter % 15) + 1) as u16;
        if !bucket.push(WaitEntry {
            key,
            tid,
            gen,
            cr3: 0x2000,
        }) {
            return Outcome::fail(name, "waitq_model bucket overflowed");
        }
        let mut slot = WaitSlotState::parked(gen);
        let first_ok = match ev_a {
            CompletionEvent::Wake => {
                let n = bucket.pop_matching(key, 1, |e| slot.try_complete(e.gen, ev_a));
                n == 1
            }
            CompletionEvent::Cancel => {
                let n = bucket
                    .drain_cr3_phys_range(0x2000, 0x100_000, 1, |e| slot.try_complete(e.gen, ev_a));
                n == 1
            }
            CompletionEvent::Timeout | CompletionEvent::Kill => {
                let ok = slot.try_complete(gen, ev_a);
                let _ = bucket.remove_tid_gen(tid, gen);
                ok
            }
        };
        if !first_ok || slot.completions != 1 {
            return Outcome::fail(name, "first completion failed");
        }
        if slot.try_complete(gen, ev_b) || slot.completions != 1 {
            return Outcome::fail(name, "double completion on race");
        }
        match ev_a {
            CompletionEvent::Wake if slot.outcome != Some(WAIT_WOKEN) => {
                return Outcome::fail(name, "bad wake outcome");
            }
            CompletionEvent::Timeout if slot.outcome != Some(WAIT_TIMED_OUT) => {
                return Outcome::fail(name, "bad timeout outcome");
            }
            CompletionEvent::Cancel if slot.outcome != Some(WAIT_CANCELLED) => {
                return Outcome::fail(name, "bad cancel outcome");
            }
            CompletionEvent::Kill if !slot.killed => {
                return Outcome::fail(name, "bad kill outcome");
            }
            _ => {}
        }
        if !bucket.is_empty() {
            return Outcome::fail(name, "waitq_model leaked waiter");
        }
    }

    // Live Ring-3 races covering timeout (2), kill (-9), and unmap/close cancellation (3).
    let res0 = proc::resource_counts();
    let refusals0 = shared_channel::shared_free_refusals();
    for round in 0..18usize {
        let id = match shared_channel::create(1) {
            Ok(id) => id,
            Err(e) => return Outcome::fail(name, e),
        };
        let sub_g = [HandleGrant {
            kind: ObjectKind::Memory,
            object_id: id,
            rights: Rights::READ,
        }];
        let mode = match round % 3 {
            0 => ("wait_timeout", Some(2i64)), // timeout expiry
            1 => ("wait_park", None),          // kill while parked
            _ => ("wait_park", Some(3i64)),    // handle close unmaps & cancels wait
        };
        let args: [&str; 4] = if mode.0 == "wait_timeout" {
            ["wait_timeout", "$0", "0", "2"]
        } else {
            ["wait_park", "$0", "", ""]
        };
        let slice = if mode.0 == "wait_timeout" {
            &args[..4]
        } else {
            &args[..2]
        };
        let (sub, grants) = match proc::spawn_with_grants("bus_sub", slice, &sub_g) {
            Ok(v) => v,
            Err(e) => {
                let _ = shared_channel::release_handle_ref(id);
                return Outcome::fail(name, e);
            }
        };
        if round % 3 == 1 {
            let _ = spin_until(&|| thread_is_blocked_of(sub), 20_000);
            let _ = proc::terminate(sub, -9);
        } else if round % 3 == 2 {
            let _ = spin_until(&|| thread_is_blocked_of(sub), 20_000);
            let _ = proc::close_handle_for(sub, grants[0]);
        }
        let rc = proc::wait(sub);
        let _ = shared_channel::release_handle_ref(id);
        match mode.1 {
            Some(expect) if rc != Some(expect) => {
                crate::kprintln!("bus_test: live race round={round} expected={expect} got={rc:?}");
                return Outcome::fail(name, "live waitq race returned wrong completion");
            }
            None if !matches!(rc, Some(c) if c < 0) => {
                crate::kprintln!("bus_test: live kill round={round} got={rc:?}");
                return Outcome::fail(name, "live waitq kill returned non-negative");
            }
            _ => {}
        }
    }
    let res1 = proc::resource_counts();
    let audit = proc::sched_audit();
    if shared_channel::shared_free_refusals() != refusals0
        || res1.handles != res0.handles
        || audit.scan_no_wake_source != 0
    {
        return Outcome::fail(name, "live race leaked handles/waiters/frames");
    }
    Outcome::pass(name)
}

fn test_wait_vs_unmap_10k() -> Outcome {
    let name = "bus.wait_vs_unmap_10k";
    let ncpus = cpus();
    if ncpus < 2 {
        return Outcome::skip(name, "single scheduling cpu; needs >= 2");
    }
    let me = crate::arch::x86_64::smp::this_cpu_id();
    let Some(remote_cpu) = (0..ncpus).find(|&c| c != me) else {
        return Outcome::skip(name, "no remote cpu available");
    };

    let res0 = proc::resource_counts();
    let active0 = shared_channel::active_count();
    let refusals0 = shared_channel::shared_free_refusals();

    let race_id = match shared_channel::create(1) {
        Ok(id) => id,
        Err(e) => return Outcome::fail(name, e),
    };
    let sync_id = match shared_channel::create(1) {
        Ok(id) => id,
        Err(e) => {
            let _ = shared_channel::release_handle_ref(race_id);
            return Outcome::fail(name, e);
        }
    };
    let Some(sync_phys) = shared_channel::phys_base(sync_id) else {
        let _ = shared_channel::release_handle_ref(sync_id);
        let _ = shared_channel::release_handle_ref(race_id);
        return Outcome::fail(name, "missing sync phys_base");
    };

    const ITERS: u32 = 10_000;
    let sub_grants = [
        HandleGrant {
            kind: ObjectKind::Memory,
            object_id: race_id,
            rights: Rights::READ,
        },
        HandleGrant {
            kind: ObjectKind::Memory,
            object_id: sync_id,
            rights: Rights::READ | Rights::WRITE,
        },
    ];
    let (sub_pid, sub_handles) = match proc::spawn_with_grants(
        "bus_sub",
        &["wait_unmap_race", "$0", "$1", "10000"],
        &sub_grants,
    ) {
        Ok(v) => v,
        Err(e) => {
            let _ = shared_channel::release_handle_ref(sync_id);
            let _ = shared_channel::release_handle_ref(race_id);
            return Outcome::fail(name, e);
        }
    };
    if !proc::set_affinity(sub_pid, 1u32 << remote_cpu) {
        let _ = proc::terminate(sub_pid, -9);
        let _ = proc::wait(sub_pid);
        let _ = shared_channel::release_handle_ref(sync_id);
        let _ = shared_channel::release_handle_ref(race_id);
        return Outcome::fail(name, "set_affinity on remote cpu refused");
    }

    use core::sync::atomic::{AtomicU32, Ordering};
    let ready = unsafe { &*((sync_phys + 0x00) as *const AtomicU32) };
    let unmap_done = unsafe { &*((sync_phys + 0x40) as *const AtomicU32) };
    let iter_done = unsafe { &*((sync_phys + 0x80) as *const AtomicU32) };
    let completions = unsafe { &*((sync_phys + 0xC0) as *const AtomicU32) };
    let cancelled = unsafe { &*((sync_phys + 0xC4) as *const AtomicU32) };
    let pre_err = unsafe { &*((sync_phys + 0xC8) as *const AtomicU32) };
    let abort = unsafe { &*((sync_phys + 0xCC) as *const AtomicU32) };

    let wait_flag = |flag: &AtomicU32, want: u32| -> bool {
        for attempt in 0..8_000_000usize {
            if flag.load(Ordering::Acquire) >= want {
                return true;
            }
            if thread_is_dead_of(sub_pid) {
                return flag.load(Ordering::Acquire) >= want;
            }
            if (attempt & 0xFFF) == 0xFFF {
                let _ = proc::sched_step();
            } else {
                core::hint::spin_loop();
            }
        }
        flag.load(Ordering::Acquire) >= want
    };

    for iter in 1..=ITERS {
        if !wait_flag(ready, iter) {
            abort.store(1, Ordering::Release);
            let _ = proc::terminate(sub_pid, -9);
            let _ = proc::wait(sub_pid);
            let _ = shared_channel::release_handle_ref(sync_id);
            let _ = shared_channel::release_handle_ref(race_id);
            crate::kprintln!("bus_test: wait_vs_unmap_10k ready timeout at iter={iter}");
            return Outcome::fail(name, "waiter timed out before ready");
        }
        // Sweep delay across pre-resolve_key, resolve_key->bucket_lock, and post-park.
        for _ in 0..((iter as usize) & 31) {
            core::hint::spin_loop();
        }
        if let Err(why) = proc::unmap_shm_handle_for(sub_pid, sub_handles[0]) {
            abort.store(1, Ordering::Release);
            let _ = proc::terminate(sub_pid, -9);
            let _ = proc::wait(sub_pid);
            let _ = shared_channel::release_handle_ref(sync_id);
            let _ = shared_channel::release_handle_ref(race_id);
            crate::kprintln!("bus_test: wait_vs_unmap_10k unmap err at iter={iter}: {why}");
            return Outcome::fail(name, why);
        }
        unmap_done.store(iter, Ordering::Release);
        if !wait_flag(iter_done, iter) {
            abort.store(1, Ordering::Release);
            let _ = proc::terminate(sub_pid, -9);
            let _ = proc::wait(sub_pid);
            let _ = shared_channel::release_handle_ref(sync_id);
            let _ = shared_channel::release_handle_ref(race_id);
            crate::kprintln!(
                "bus_test: wait_vs_unmap_10k waiter stranded at iter={iter} state={:?}",
                proc::thread_of(sub_pid)
                    .and_then(proc::thread_stats)
                    .map(|s| (s.state, s.cpu_mask, s.wakeups))
            );
            return Outcome::fail(
                name,
                "waiter stranded during SYS_WAIT vs SYS_SHM_UNMAP race",
            );
        }
    }

    let exited = spin_until(&|| thread_is_dead_of(sub_pid), 100_000);
    let sub_mask = cpu_mask_of(sub_pid);
    if !exited {
        let _ = proc::terminate(sub_pid, -9);
    }
    let sub_rc = proc::wait(sub_pid);
    let total_done = completions.load(Ordering::Acquire);
    let n_cancel = cancelled.load(Ordering::Acquire);
    let n_pre = pre_err.load(Ordering::Acquire);

    let _ = shared_channel::release_handle_ref(sync_id);
    let _ = shared_channel::release_handle_ref(race_id);

    let res1 = proc::resource_counts();
    let audit = proc::sched_audit();
    let stats = proc::sched_stats();
    let ok = exited
        && sub_rc == Some(0)
        && total_done == ITERS
        && (sub_mask & (1u32 << remote_cpu)) != 0
        && (sub_mask & (1u32 << me)) == 0
        && stats.blocked == 0
        && audit.scan_no_wake_source == 0
        && shared_channel::active_count() == active0
        && shared_channel::shared_free_refusals() == refusals0
        && res1.handles == res0.handles
        && res1.frames <= res0.frames;

    crate::kprintln!(
        "bus_test: wait_vs_unmap_10k done={total_done}/{ITERS} cancelled={n_cancel} pre_err={n_pre} rc={sub_rc:?} mask={sub_mask:#x} blocked={}",
        stats.blocked
    );
    if ok {
        Outcome::pass(name)
    } else {
        Outcome::fail(name, "wait_vs_unmap_10k failed or leaked state")
    }
}

/// The absent stack-guard PTE is reserved, not an available SHM hint.
fn test_shm_map_refuses_stack_guard() -> Outcome {
    let name = "bus.audit_shm_map_refuses_stack_guard";
    match proc::run("bus_pub", &["map_guard"]) {
        Ok(0) => Outcome::pass(name),
        Ok(_) => Outcome::fail(name, "SYS_SHM_MAP replaced the reserved stack guard"),
        Err(e) => Outcome::fail(name, e),
    }
}

/// Packed handles have a defined width; unused high bits are not aliases.
fn test_shm_handle_rejects_high_alias() -> Outcome {
    let name = "bus.audit_shm_handle_rejects_high_alias";
    match proc::run("bus_pub", &["handle_alias"]) {
        Ok(0) => Outcome::pass(name),
        Ok(_) => Outcome::fail(name, "SYS_SHM_MAP accepted a noncanonical handle alias"),
        Err(e) => Outcome::fail(name, e),
    }
}

/// SYS_SHM_INFO reports the kernel's region size, not a publisher claim.
fn test_shm_info_reports_kernel_size() -> Outcome {
    let name = "bus.audit_shm_info_reports_kernel_size";
    match proc::run("bus_pub", &["shm_info_test"]) {
        Ok(0) => Outcome::pass(name),
        Ok(_) => Outcome::fail(
            name,
            "SYS_SHM_INFO returned an incorrect size or accepted a stale handle",
        ),
        Err(e) => Outcome::fail(name, e),
    }
}

/// SYS_SHM_INFO has the same READ requirement as a read-only mapping.
fn test_shm_info_requires_read() -> Outcome {
    let name = "bus.audit_shm_info_requires_read";
    let id = match shared_channel::create(1) {
        Ok(id) => id,
        Err(e) => return Outcome::fail(name, e),
    };
    let grants = [HandleGrant {
        kind: ObjectKind::Memory,
        object_id: id,
        rights: Rights::WRITE,
    }];
    let pid = match proc::spawn_with_grants("bus_sub", &["shm_info_denied", "$0"], &grants) {
        Ok((pid, _)) => pid,
        Err(e) => {
            let _ = shared_channel::release_handle_ref(id);
            return Outcome::fail(name, e);
        }
    };
    let rc = proc::wait(pid);
    let _ = shared_channel::release_handle_ref(id);
    match rc {
        Some(0) => Outcome::pass(name),
        Some(_) => Outcome::fail(name, "WRITE-only handle queried SHM_INFO"),
        None => Outcome::fail(name, "SHM_INFO rights child failed to reap"),
    }
}

/// SYS_CLOCK_NS (`userlib::clock_ns` / `sdk/bus::sys::clock_ns`) must be
/// strictly non-decreasing across CPUs and resolve sub-millisecond intervals.
fn test_clock_ns_monotonic_and_sub_ms() -> Outcome {
    use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

    let name = "bus.clock_ns_monotonic_and_sub_ms";
    let mut prev = crate::syscall::clock_ns_now();
    if prev == 0 {
        return Outcome::fail(name, "clock_ns_now returned 0 after TSC calibration");
    }
    let mut kernel_min_delta_ns = u64::MAX;
    for _ in 0..64 {
        for _ in 0..32 {
            core::hint::spin_loop();
        }
        let now = crate::syscall::clock_ns_now();
        if now < prev {
            return Outcome::fail(name, "kernel clock_ns_now stepped backwards");
        }
        let d = now - prev;
        if d > 0 && d < kernel_min_delta_ns {
            kernel_min_delta_ns = d;
        }
        prev = now;
    }
    if kernel_min_delta_ns == 0 || kernel_min_delta_ns >= 1_000_000 {
        return Outcome::fail(
            name,
            "kernel clock_ns_now did not resolve sub-millisecond intervals",
        );
    }

    let active0 = shared_channel::active_count();
    let id = match shared_channel::create(1) {
        Ok(id) => id,
        Err(e) => return Outcome::fail(name, e),
    };
    let Some(sync_phys) = shared_channel::phys_base(id) else {
        let _ = shared_channel::release_handle_ref(id);
        return Outcome::fail(name, "clock_ns sync region has no physical base");
    };
    let grants = [HandleGrant {
        kind: ObjectKind::Memory,
        object_id: id,
        rights: Rights::READ | Rights::WRITE,
    }];
    let pid = match proc::spawn_with_grants("bus_pub", &["clock_ns_probe", "$0", "128"], &grants) {
        Ok((pid, _)) => pid,
        Err(e) => {
            let _ = shared_channel::release_handle_ref(id);
            return Outcome::fail(name, e);
        }
    };
    let ncpus = cpus().max(1);
    let me = crate::arch::x86_64::smp::this_cpu_id();
    if ncpus >= 2 {
        let remote = (0..ncpus).find(|&c| c != me).unwrap_or(me);
        let _ = proc::set_affinity(pid, 1u32 << remote);
    }

    let turn = unsafe { &*((sync_phys + 0x00) as *const AtomicU32) };
    let abort = unsafe { &*((sync_phys + 0x04) as *const AtomicU32) };
    let last_ns = unsafe { &*((sync_phys + 0x08) as *const AtomicU64) };
    let user_min_delta = unsafe { &*((sync_phys + 0x10) as *const AtomicU64) };

    const ROUNDS: u32 = 128;
    let mut monotonic_ok = true;
    for r in 1..=ROUNDS {
        if ncpus >= 2 && (r & 31) == 1 {
            let target_cpu = ((r as usize / 32) + 1) % ncpus;
            let _ = proc::set_affinity(pid, 1u32 << target_cpu);
        }
        let k_now = crate::syscall::clock_ns_now();
        if k_now < prev {
            monotonic_ok = false;
            abort.store(1, Ordering::Release);
            break;
        }
        last_ns.store(k_now, Ordering::Release);
        turn.store(r * 2 - 1, Ordering::Release);

        let want = r * 2;
        let mut arrived = false;
        for attempt in 0..4_000_000usize {
            if turn.load(Ordering::Acquire) == want {
                arrived = true;
                break;
            }
            if thread_is_dead_of(pid) {
                arrived = turn.load(Ordering::Acquire) == want;
                break;
            }
            if (attempt & 0x3FF) == 0x3FF {
                let _ = proc::sched_step();
            } else {
                core::hint::spin_loop();
            }
        }
        if !arrived {
            monotonic_ok = false;
            abort.store(1, Ordering::Release);
            break;
        }
        let u_now = last_ns.load(Ordering::Acquire);
        if u_now < k_now {
            monotonic_ok = false;
            abort.store(1, Ordering::Release);
            break;
        }
        prev = u_now;
    }

    if !monotonic_ok {
        let _ = proc::terminate(pid, -9);
    }
    let rc = proc::wait(pid);
    let user_min_delta_ns = user_min_delta.load(Ordering::Acquire);
    let _ = shared_channel::release_handle_ref(id);
    let active1 = shared_channel::active_count();

    crate::kprintln!(
        "bus_test: {name} kernel_min_delta_ns={kernel_min_delta_ns} user_min_delta_ns={user_min_delta_ns} rounds={ROUNDS} monotonic={monotonic_ok} rc={rc:?} active {active0}->{active1}"
    );
    if monotonic_ok
        && rc == Some(0)
        && user_min_delta_ns > 0
        && user_min_delta_ns < 1_000_000
        && active1 == active0
    {
        Outcome::pass(name)
    } else {
        Outcome::fail(
            name,
            "SYS_CLOCK_NS was not monotonic across CPUs or lacked sub-ms resolution",
        )
    }
}

/// HANDLE_CLOSE must not retire the capability when its SHM unmap is retained.
fn test_shm_close_reports_incomplete_unmap() -> Outcome {
    let name = "bus.audit_shm_close_reports_incomplete_unmap";
    let cpus = cpus();
    if cpus < 2 {
        return Outcome::skip(name, "single scheduling cpu: no remote shootdown target");
    }
    let me = crate::arch::x86_64::smp::this_cpu_id();
    let Some(skip_cpu) = (0..cpus).find(|&c| c != me) else {
        return Outcome::fail(name, "could not choose a remote shootdown target");
    };
    let skip_cpu = skip_cpu as u8;

    let id = match shared_channel::create(1) {
        Ok(id) => id,
        Err(e) => return Outcome::fail(name, e),
    };
    let grants = [HandleGrant {
        kind: ObjectKind::Memory,
        object_id: id,
        rights: Rights::READ | Rights::WRITE,
    }];
    let (pid, handles) = match proc::spawn_with_grants("schedtask", &["hog", "1000000000"], &grants)
    {
        Ok(v) => v,
        Err(e) => {
            let _ = shared_channel::release_handle_ref(id);
            return Outcome::fail(name, e);
        }
    };
    let Some(&handle) = handles.first() else {
        let _ = proc::terminate(pid, -9);
        let _ = proc::wait(pid);
        let _ = shared_channel::release_handle_ref(id);
        return Outcome::fail(name, "startup grant did not return a handle");
    };
    if shared_channel::release_handle_ref(id).is_err() {
        let _ = proc::terminate(pid, -9);
        let _ = proc::wait(pid);
        return Outcome::fail(name, "creator handle release failed");
    }
    let Some(cr3) = proc::pml4_of(pid) else {
        let _ = proc::terminate(pid, -9);
        let _ = proc::wait(pid);
        return Outcome::fail(name, "child has no address space");
    };
    if let Err(e) = raw_map_with_prot(
        id,
        cr3,
        Some(0x1_0000_0000),
        crate::mm::shm_model::ShmProt::ReadWrite,
    ) {
        let _ = proc::terminate(pid, -9);
        let _ = proc::wait(pid);
        let _ = shared_channel::release_handle_ref(id);
        return Outcome::fail(name, e);
    }

    let gen = crate::mm::shootdown_rt::global_generation().wrapping_add(1);
    crate::mm::shootdown_rt::inject_missing_ack(skip_cpu, gen);
    let close = proc::close_handle_for(pid, handle);
    crate::mm::shootdown_rt::clear_missing_ack();
    let close_refused = close.is_err();
    crate::mm::shootdown_rt::ack_from_handler(crate::mm::shootdown_rt::GLOBAL_SPACE, skip_cpu, gen);
    let retry = proc::unmap_shm_handle_for(pid, handle);

    let _ = proc::terminate(pid, -9);
    let _ = proc::wait(pid);
    if shared_channel::phys_base(id).is_some() {
        let _ = raw_destroy(id);
    }
    let cleanup_gone = shared_channel::phys_base(id).is_none();
    crate::kprintln!(
        "bus_test: {name} close={close:?} retry={retry:?} cleanup_gone={cleanup_gone}"
    );
    if close_refused && retry.is_ok() && cleanup_gone {
        Outcome::pass(name)
    } else {
        Outcome::fail(
            name,
            "close reported success and lost the retained unmap retry path",
        )
    }
}

/// SYS_IPC_GRANT must reject a generation-packed identity whose PID was reused.
fn test_grant_rejects_stale_pid() -> Outcome {
    use alloc::format;

    let name = "bus.audit_grant_rejects_stale_pid";
    let id = match shared_channel::create(1) {
        Ok(id) => id,
        Err(e) => return Outcome::fail(name, e),
    };

    let mut stale = None;
    let mut target = None;
    for _ in 0..8 {
        let old = match proc::spawn("hello", &[]) {
            Ok(pid) => pid,
            Err(e) => {
                let _ = shared_channel::release_handle_ref(id);
                return Outcome::fail(name, e);
            }
        };
        let packed = proc::pid_pack(old);
        let _ = proc::wait(old);
        let new = match proc::spawn("schedtask", &["hog", "1000000000"]) {
            Ok(pid) => pid,
            Err(e) => {
                let _ = shared_channel::release_handle_ref(id);
                return Outcome::fail(name, e);
            }
        };
        if new == old {
            stale = Some(packed);
            target = Some(new);
            break;
        }
        let _ = proc::terminate(new, -9);
        let _ = proc::wait(new);
    }
    let (Some(stale), Some(target)) = (stale, target) else {
        let _ = shared_channel::release_handle_ref(id);
        return Outcome::fail(name, "could not force PID reuse");
    };

    let grants = [HandleGrant {
        kind: ObjectKind::Memory,
        object_id: id,
        rights: Rights::READ | Rights::WRITE | Rights::GRANT,
    }];
    let stale_s = format!("{stale}");
    let source_args = ["grant_pid", "$0", stale_s.as_str(), "1"];
    let source = match proc::spawn_with_grants("bus_pub", &source_args, &grants) {
        Ok((pid, _)) => pid,
        Err(e) => {
            let _ = proc::terminate(target, -9);
            let _ = proc::wait(target);
            let _ = shared_channel::release_handle_ref(id);
            return Outcome::fail(name, e);
        }
    };
    let _ = shared_channel::release_handle_ref(id);
    let source_rc = proc::wait(source);
    let _ = proc::terminate(target, -9);
    let _ = proc::wait(target);
    let cleanup_gone = shared_channel::phys_base(id).is_none();
    crate::kprintln!("bus_test: {name} source_rc={source_rc:?} cleanup_gone={cleanup_gone}");
    if source_rc == Some(1) && cleanup_gone {
        Outcome::pass(name)
    } else {
        Outcome::fail(name, "SYS_IPC_GRANT accepted a stale packed PID identity")
    }
}

/// Port lookup must not return a same-numbered shared-memory handle.
fn test_ipc_lookup_is_kind_safe() -> Outcome {
    let name = "bus.audit_ipc_lookup_is_kind_safe";
    let mut table = crate::ipc::HandleTable::new();
    let memory = table.allocate_with_object(ObjectKind::Memory, 77, Rights::READ);
    let port = table.allocate_with_object(ObjectKind::Port, 77, Rights::READ | Rights::WRITE);
    match (memory, port) {
        (Some(memory), Some(port)) => {
            if table.find_naming_kind(77, ObjectKind::Memory) == Some(memory)
                && table.find_naming_kind(77, ObjectKind::Port) == Some(port)
                && table.find_naming_kind(78, ObjectKind::Port).is_none()
            {
                Outcome::pass(name)
            } else {
                Outcome::fail(name, "port lookup aliased a different object kind")
            }
        }
        _ => Outcome::fail(name, "could not allocate colliding object handles"),
    }
}

/// The registry must refuse a claimed length larger than the granted mapping.
fn test_registry_rejects_oversized_claim() -> Outcome {
    use alloc::format;

    let name = "bus.audit_registry_rejects_oversized_claim";
    const TOPIC: &str = "robot/audit/oversized";
    let active0 = shared_channel::active_count();
    let request_port = crate::ipc::port_create();
    if request_port == 0 {
        return Outcome::fail(name, "could not create registry request port");
    }
    let request_s = format!("{request_port}");
    let registry_grants = [HandleGrant {
        kind: ObjectKind::Port,
        object_id: request_port,
        rights: proc::RIGHT_RECV,
    }];
    let registry_args = [request_s.as_str(), "-"];
    let registry = match proc::spawn_with_grants("bus_registry", &registry_args, &registry_grants) {
        Ok((pid, _)) => pid,
        Err(e) => return Outcome::fail(name, e),
    };
    let registry_s = format!("{registry}");
    let publisher_grants = [HandleGrant {
        kind: ObjectKind::Port,
        object_id: request_port,
        rights: proc::RIGHT_SEND,
    }];
    let publisher_args = [
        "registry_bad_size",
        request_s.as_str(),
        registry_s.as_str(),
        TOPIC,
        "1",
    ];
    let publisher = match proc::spawn_with_grants("bus_pub", &publisher_args, &publisher_grants) {
        Ok((pid, _)) => pid,
        Err(e) => {
            let _ = proc::terminate(registry, -9);
            let _ = proc::wait(registry);
            return Outcome::fail(name, e);
        }
    };
    let publisher_rc = proc::wait(publisher);

    // The refused grant is deliberately retained until registry teardown
    // because no mapped header proved writer ownership. Active-region count
    // therefore cannot distinguish refusal from acceptance. Ask the registry:
    // a refused registration must produce NotFound (bus_sub exit 28), not a
    // successful lookup with the forged 8192-byte size (exit 29).
    let reply_port = crate::ipc::port_create();
    if reply_port == 0 {
        let _ = proc::terminate(registry, -9);
        let _ = proc::wait(registry);
        return Outcome::fail(name, "could not create lookup reply port");
    }
    let reply_s = format!("{reply_port}");
    let subscriber_grants = [
        HandleGrant {
            kind: ObjectKind::Port,
            object_id: request_port,
            rights: proc::RIGHT_SEND,
        },
        HandleGrant {
            kind: ObjectKind::Port,
            object_id: reply_port,
            rights: proc::RIGHT_RECV | proc::RIGHT_SEND | Rights::GRANT,
        },
    ];
    let subscriber_args = [
        "registry_lookup",
        request_s.as_str(),
        reply_s.as_str(),
        registry_s.as_str(),
        TOPIC,
        "1",
        "0",
    ];
    let subscriber = match proc::spawn_with_grants("bus_sub", &subscriber_args, &subscriber_grants)
    {
        Ok((pid, _)) => pid,
        Err(e) => {
            let _ = proc::terminate(registry, -9);
            let _ = proc::wait(registry);
            return Outcome::fail(name, e);
        }
    };
    let lookup_rc = proc::wait(subscriber);
    let _ = proc::terminate(registry, -9);
    let _ = proc::wait(registry);
    let active1 = shared_channel::active_count();
    crate::kprintln!(
        "bus_test: {name} publisher_rc={publisher_rc:?} lookup_rc={lookup_rc:?} active {active0}->{active1}"
    );
    if publisher_rc == Some(0) && lookup_rc == Some(28) && active1 == active0 {
        Outcome::pass(name)
    } else {
        Outcome::fail(
            name,
            "registry accepted an 8192-byte claim for a one-page mapping",
        )
    }
}

/// A header with the wrong writer identity proves no authority to close.
fn test_registry_wrong_writer_keeps_handle() -> Outcome {
    use alloc::format;

    let name = "bus.audit_registry_wrong_writer_keeps_handle";
    const TOPIC: &str = "robot/audit/wrong_writer";
    let active0 = shared_channel::active_count();
    let res0 = proc::resource_counts();
    let request_port = crate::ipc::port_create();
    if request_port == 0 {
        return Outcome::fail(name, "could not create registry request port");
    }
    let request_s = format!("{request_port}");
    let registry_grants = [HandleGrant {
        kind: ObjectKind::Port,
        object_id: request_port,
        rights: proc::RIGHT_RECV,
    }];
    let registry_args = [request_s.as_str(), "-"];
    let registry = match proc::spawn_with_grants("bus_registry", &registry_args, &registry_grants) {
        Ok((pid, _)) => pid,
        Err(e) => return Outcome::fail(name, e),
    };
    let registry_s = format!("{registry}");
    let publisher_grants = [HandleGrant {
        kind: ObjectKind::Port,
        object_id: request_port,
        rights: proc::RIGHT_SEND,
    }];
    let publisher_args = [
        "registry_wrong_writer",
        request_s.as_str(),
        registry_s.as_str(),
        TOPIC,
    ];
    let publisher = match proc::spawn_with_grants("bus_pub", &publisher_args, &publisher_grants) {
        Ok((pid, _)) => pid,
        Err(e) => {
            let _ = proc::terminate(registry, -9);
            let _ = proc::wait(registry);
            return Outcome::fail(name, e);
        }
    };
    let publisher_rc = proc::wait(publisher);
    // The refused grant is still present: request port + unauthenticated
    // region handle. Waiting for the registry to park ensures it processed the
    // request rather than merely observing the pre-refusal handle count.
    let retained = spin_until(
        &|| thread_is_blocked_of(registry) && proc::resource_counts().handles == res0.handles + 2,
        20_000,
    );
    let _ = proc::terminate(registry, -9);
    let _ = proc::wait(registry);
    let active1 = shared_channel::active_count();
    let res1 = proc::resource_counts();
    crate::kprintln!(
        "bus_test: {name} publisher_rc={publisher_rc:?} retained={retained} handles {}->{}",
        res0.handles,
        res1.handles
    );
    if publisher_rc == Some(0) && retained && active1 == active0 && res1.handles == res0.handles {
        Outcome::pass(name)
    } else {
        Outcome::fail(
            name,
            "wrong-writer refusal closed a handle or leaked cleanup state",
        )
    }
}

/// One sender cannot fill the registry, and owned unregister frees admission.
fn test_registry_admission_unregister() -> Outcome {
    use alloc::format;

    let name = "bus.audit_registry_admission_unregister";
    let active0 = shared_channel::active_count();
    let request_port = crate::ipc::port_create();
    if request_port == 0 {
        return Outcome::fail(name, "could not create registry request port");
    }
    let request_s = format!("{request_port}");
    let registry_grants = [HandleGrant {
        kind: ObjectKind::Port,
        object_id: request_port,
        rights: proc::RIGHT_RECV,
    }];
    let registry_args = [request_s.as_str(), "-"];
    let registry = match proc::spawn_with_grants("bus_registry", &registry_args, &registry_grants) {
        Ok((pid, _)) => pid,
        Err(e) => return Outcome::fail(name, e),
    };
    let registry_s = format!("{registry}");
    let publisher_grants = [HandleGrant {
        kind: ObjectKind::Port,
        object_id: request_port,
        rights: proc::RIGHT_SEND,
    }];
    let publisher_args = [
        "registry_admission",
        request_s.as_str(),
        registry_s.as_str(),
        "1",
    ];
    let publisher = match proc::spawn_with_grants("bus_pub", &publisher_args, &publisher_grants) {
        Ok((pid, _)) => pid,
        Err(e) => {
            let _ = proc::terminate(registry, -9);
            let _ = proc::wait(registry);
            return Outcome::fail(name, e);
        }
    };
    let publisher_rc = proc::wait(publisher);
    let settled = spin_until(
        &|| {
            if shared_channel::active_count() != active0 + 4 {
                return false;
            }
            for _ in 0..32 {
                let _ = proc::sched_step();
                if shared_channel::active_count() != active0 + 4 {
                    return false;
                }
            }
            true
        },
        20_000,
    );
    let _ = proc::terminate(registry, -9);
    let _ = proc::wait(registry);
    let active1 = shared_channel::active_count();
    crate::kprintln!(
        "bus_test: {name} publisher_rc={publisher_rc:?} settled={settled} active {active0}->{active1}"
    );
    if publisher_rc == Some(0) && settled && active1 == active0 {
        Outcome::pass(name)
    } else {
        Outcome::fail(name, "sender admission or owned unregister failed")
    }
}

/// Two concurrent unmaps of one mapping must release its frame reference once.
fn test_shared_concurrent_unmap_single_release() -> Outcome {
    let name = "bus.shared_concurrent_unmap_single_release";
    let cpus = cpus();
    if cpus < 2 {
        return Outcome::skip(name, "single scheduling cpu: no remote unmap worker");
    }
    let me = crate::arch::x86_64::smp::this_cpu_id();
    let remote = (0..cpus).find(|&cpu| cpu != me).unwrap() as u8;
    let active0 = shared_channel::active_count();
    let refusals0 = shared_channel::shared_free_refusals();
    let id = match shared_channel::create(1) {
        Ok(id) => id,
        Err(e) => return Outcome::fail(name, e),
    };
    let Some(phys) = shared_channel::phys_base(id) else {
        let _ = shared_channel::release_handle_ref(id);
        return Outcome::fail(name, "new region has no physical base");
    };

    shared_channel::arm_unmap_commit_race(id);
    let grants = [HandleGrant {
        kind: ObjectKind::Memory,
        object_id: id,
        rights: Rights::READ | Rights::WRITE,
    }];
    let (pid, handles) =
        match proc::spawn_with_grants("schedtask", &["shm_unmap_once", "$0"], &grants) {
            Ok(v) => v,
            Err(e) => {
                shared_channel::clear_unmap_commit_race();
                let _ = shared_channel::release_handle_ref(id);
                return Outcome::fail(name, e);
            }
        };
    if !proc::set_affinity(pid, 1u32 << remote) {
        shared_channel::clear_unmap_commit_race();
        let _ = proc::terminate(pid, -9);
        let _ = proc::wait(pid);
        let _ = shared_channel::release_handle_ref(id);
        return Outcome::fail(name, "could not pin worker to remote CPU");
    }
    let Some(&handle) = handles.first() else {
        shared_channel::clear_unmap_commit_race();
        let _ = proc::terminate(pid, -9);
        let _ = proc::wait(pid);
        let _ = shared_channel::release_handle_ref(id);
        return Outcome::fail(name, "startup grant did not return a handle");
    };
    let Some(cr3) = proc::pml4_of(pid) else {
        shared_channel::clear_unmap_commit_race();
        let _ = proc::terminate(pid, -9);
        let _ = proc::wait(pid);
        let _ = shared_channel::release_handle_ref(id);
        return Outcome::fail(name, "worker has no address space");
    };

    let arrived = spin_until(&|| shared_channel::unmap_commit_race_arrived(), 20_000);
    if !arrived {
        shared_channel::clear_unmap_commit_race();
        let _ = proc::terminate(pid, -9);
        let _ = proc::wait(pid);
        let _ = shared_channel::release_handle_ref(id);
        return Outcome::fail(name, "worker did not reach the unmap commit rendezvous");
    }

    // This caller wins the record commit while the worker is paused.
    let winner = proc::unmap_shm_handle_for(pid, handle);
    shared_channel::resume_unmap_commit_race();
    let worker_rc = proc::wait(pid);
    shared_channel::clear_unmap_commit_race();

    let survived = shared_channel::phys_base(id) == Some(phys);
    let still_shared = survived && shared_channel::phys_is_shared(phys, 1);
    let mappings = shared_channel::mapping_count(cr3);
    let released_owner = shared_channel::release_handle_ref(id).is_ok();
    let active1 = shared_channel::active_count();
    let refusals1 = shared_channel::shared_free_refusals();
    crate::kprintln!(
        "bus_test: {name} winner={winner:?} worker_rc={worker_rc:?} survived={survived} still_shared={still_shared} mappings={mappings} active {active0}->{active1}"
    );
    if winner.is_ok()
        && worker_rc == Some(0)
        && survived
        && still_shared
        && mappings == 0
        && released_owner
        && active1 == active0
        && refusals1 == refusals0
    {
        Outcome::pass(name)
    } else {
        Outcome::fail(
            name,
            "concurrent unmap released the mapping reference more than once",
        )
    }
}

/// A live address-space pin must prevent CR3 teardown, then allow a retry.
fn test_aspace_pin_blocks_reap() -> Outcome {
    let name = "bus.aspace_pin_blocks_reap";
    let pid = match proc::spawn("schedtask", &["yield", "1", "1", "ASPACE"]) {
        Ok(pid) => pid,
        Err(e) => return Outcome::fail(name, e),
    };
    let joined = proc::join(pid);
    let Some(cr3) = proc::pml4_of(pid) else {
        let _ = proc::terminate(pid, -9);
        let _ = proc::wait(pid);
        return Outcome::fail(name, "process has no address space");
    };
    let Some(pin) = proc::pin_aspace(pid) else {
        let _ = proc::reap(pid);
        return Outcome::fail(name, "could not pin live address space");
    };
    let refused = proc::reap(pid).is_none();
    let retained = proc::pml4_of(pid) == Some(cr3) && proc::aspace_pin_count(pid) == 1;
    drop(pin);
    let reaped = proc::reap(pid).is_some();
    let gone = proc::pml4_of(pid).is_none();
    crate::kprintln!(
        "bus_test: {name} joined={joined:?} refused={refused} retained={retained} reaped={reaped} gone={gone}"
    );
    if joined.is_some() && refused && retained && reaped && gone {
        Outcome::pass(name)
    } else {
        Outcome::fail(name, "address-space pin did not guard CR3 destruction")
    }
}

/// Raw CR3 mapping must refuse while teardown owns that root's write lease,
/// then succeed after release; an unrelated root must remain mappable.
fn test_aspace_ops_gate_blocks_raw_map() -> Outcome {
    let name = "bus.aspace_ops_gate_blocks_raw_map";
    let id = match shared_channel::create(1) {
        Ok(id) => id,
        Err(e) => return Outcome::fail(name, e),
    };
    let space = match crate::mm::address_space::AddressSpace::new_user() {
        Ok(space) => space,
        Err(_) => {
            let _ = raw_destroy(id);
            return Outcome::fail(name, "could not allocate standalone address space");
        }
    };
    let other_space = match crate::mm::address_space::AddressSpace::new_user() {
        Ok(space) => space,
        Err(_) => {
            space.destroy();
            let _ = raw_destroy(id);
            return Outcome::fail(name, "could not allocate unrelated address space");
        }
    };
    let cr3 = space.pml4_phys();
    let other_cr3 = other_space.pml4_phys();
    let vaddr = 0x1_0000_7000u64;
    let writer = shared_channel::acquire_aspace_write(cr3);
    let refused = raw_map(id, cr3, vaddr).is_err();
    let unrelated = raw_map(id, other_cr3, vaddr).is_ok();
    drop(writer);
    let mapped = raw_map(id, cr3, vaddr).is_ok();
    let unmapped = if mapped {
        raw_unmap(id, cr3, vaddr).is_ok()
    } else {
        false
    };
    let unrelated_unmapped = if unrelated {
        raw_unmap(id, other_cr3, vaddr).is_ok()
    } else {
        false
    };
    let mut destroyed = raw_destroy(id).is_ok();
    space.destroy();
    other_space.destroy();
    if !destroyed {
        destroyed = raw_destroy(id).is_ok();
    }
    crate::kprintln!(
        "bus_test: {name} refused={refused} unrelated={unrelated} mapped={mapped} unmapped={unmapped} unrelated_unmapped={unrelated_unmapped} destroyed={destroyed}"
    );
    if refused && unrelated && mapped && unmapped && unrelated_unmapped && destroyed {
        Outcome::pass(name)
    } else {
        Outcome::fail(
            name,
            "raw map teardown exclusion was not scoped to its CR3 root",
        )
    }
}

/// A failed global SHM unmap must keep the frames pinned across process reap.
///
/// `unmap_cr3` retains its mapping reference when a remote CPU misses the TLB
/// shootdown. Reap must retry that completion-gated path before destroying the
/// page tables or dropping the process's last SHM handle reference. Otherwise a
/// stale translation can alias newly allocated memory after the missing ACK.
fn test_shm_reap_after_incomplete_unmap() -> Outcome {
    let name = "bus.audit_shm_reap_after_incomplete_unmap";
    let cpus = cpus();
    if cpus < 2 {
        return Outcome::skip(name, "single scheduling cpu: no remote shootdown target");
    }
    let me = crate::arch::x86_64::smp::this_cpu_id();
    let Some(skip_cpu) = (0..cpus).find(|&c| c != me) else {
        return Outcome::fail(name, "could not choose a remote shootdown target");
    };
    let skip_cpu = skip_cpu as u8;

    let id = match shared_channel::create(1) {
        Ok(id) => id,
        Err(e) => return Outcome::fail(name, e),
    };
    let grants = [HandleGrant {
        kind: ObjectKind::Memory,
        object_id: id,
        rights: Rights::READ | Rights::WRITE,
    }];
    let (pid, handles) = match proc::spawn_with_grants("schedtask", &["hog", "1000000000"], &grants)
    {
        Ok(v) => v,
        Err(e) => {
            let _ = shared_channel::release_handle_ref(id);
            return Outcome::fail(name, e);
        }
    };
    let Some(&handle) = handles.first() else {
        let _ = proc::terminate(pid, -9);
        let _ = proc::wait(pid);
        let _ = shared_channel::release_handle_ref(id);
        return Outcome::fail(name, "startup grant did not return a handle");
    };

    // Leave the child as the region's only handle holder.
    if shared_channel::release_handle_ref(id).is_err() {
        let _ = proc::terminate(pid, -9);
        let _ = proc::wait(pid);
        return Outcome::fail(name, "creator handle release failed");
    }
    let Some(cr3) = proc::pml4_of(pid) else {
        let _ = proc::terminate(pid, -9);
        let _ = proc::wait(pid);
        return Outcome::fail(name, "child has no address space");
    };
    let vaddr = 0x1_0000_0000u64;
    if let Err(e) = raw_map_with_prot(
        id,
        cr3,
        Some(vaddr),
        crate::mm::shm_model::ShmProt::ReadWrite,
    ) {
        let _ = proc::terminate(pid, -9);
        let _ = proc::wait(pid);
        let _ = shared_channel::release_handle_ref(id);
        return Outcome::fail(name, e);
    }

    let gen = crate::mm::shootdown_rt::global_generation().wrapping_add(1);
    crate::mm::shootdown_rt::inject_missing_ack(skip_cpu, gen);
    let unmap = proc::unmap_shm_handle_for(pid, handle);
    crate::mm::shootdown_rt::clear_missing_ack();
    let unmap_refused = unmap.is_err();

    let _ = proc::terminate(pid, -9);
    let joined = proc::join(pid);
    let cr3_before_reap = proc::pml4_of(pid);
    // `wait` masks a refused reap by returning the process exit code. Call
    // `reap` directly so this observes the lifetime decision itself.
    let reaped_before_ack = proc::reap(pid);
    let survived_before_ack = shared_channel::phys_base(id).is_some();
    let mappings_before_ack = shared_channel::mapping_count(cr3);
    let cr3_retained = proc::pml4_of(pid).is_some();

    crate::mm::shootdown_rt::ack_from_handler(crate::mm::shootdown_rt::GLOBAL_SPACE, skip_cpu, gen);
    let reaped_after_ack = proc::reap(pid);
    if shared_channel::phys_base(id).is_some() {
        let _ = raw_destroy(id);
    }
    let cleanup_gone = shared_channel::phys_base(id).is_none();

    crate::kprintln!(
        "bus_test: {name} unmap={unmap:?} joined={joined:?} reap_before_ack={reaped_before_ack:?} survived_before_ack={survived_before_ack} mappings_before_ack={mappings_before_ack} cr3_retained={cr3_retained} reap_after_ack={reaped_after_ack:?} cleanup_gone={cleanup_gone}"
    );
    if unmap_refused
        && joined.is_some()
        && cr3_before_reap.is_some()
        && reaped_before_ack.is_none()
        && survived_before_ack
        && mappings_before_ack == 1
        && cr3_retained
        && reaped_after_ack.is_some()
        && cleanup_gone
    {
        Outcome::pass(name)
    } else {
        Outcome::fail(
            name,
            "reap freed SHM frames before the incomplete shootdown was acknowledged",
        )
    }
}

// ---------------------------------------------------------------------------
// `bus.latency_bench` — `ROBOTICS_BUS_SPEC.md` §10, exit evidence §11.7.
//
// Measurements, not assertions: the test always passes and prints what it
// measured.  Per-loop costs come from `rdtsc` in the guest, converted with the
// guest's own `clock_ms`-calibrated TSC rate; the cross-CPU wake latency is
// stamped and read with `SYS_CLOCK_NS` nanoseconds, so it needs no TSC offset.
// The harness names the machine.
// ---------------------------------------------------------------------------

const BENCH_DATA_PAGES: u64 = 2;
const RING_DATA_PAGES: u64 = 18;
const BENCH_READ_N: u64 = 200_000;
const BENCH_WAKE_N: u64 = 100_064;
const RING_SMALL_N: u64 = 50_000;
const RING_BIG_N: u64 = 20_000;

/// Spin (letting the scheduler run) until a word in a shared region's backing
/// page satisfies `pred`. Used to sequence a subscriber after its publisher has
/// initialised the region.
fn wait_region_word(id: u64, off: usize, pred: impl Fn(u64) -> bool, budget: usize) -> bool {
    spin_until(
        &|| match shared_channel::phys_base(id) {
            Some(phys) => unsafe {
                pred(core::ptr::read_volatile(
                    (phys as usize + off) as *const u64,
                ))
            },
            None => false,
        },
        budget,
    )
}

fn bench_mem_grant(id: u64, rights: Rights) -> HandleGrant {
    HandleGrant {
        kind: ObjectKind::Memory,
        object_id: id,
        rights,
    }
}

/// Reap a bench child; kill it if the drive budget ran out. Without this a
/// stranded bench process keeps running into the next phase (and takes its
/// CPU with it).
fn wait_or_kill(pid: u16) -> Option<i64> {
    match proc::wait(pid) {
        Some(rc) => Some(rc),
        None => {
            let _ = proc::terminate(pid, -9);
            let rc = proc::wait(pid);
            crate::kprintln!("[BENCH] killed pid={pid} after drive budget rc={rc:?}");
            rc
        }
    }
}

fn test_latency_bench() -> Outcome {
    let name = "bus.latency_bench";
    let ncpu = cpus();
    crate::kprintln!("[BENCH] start cpus={ncpu} note=\"QEMU, indicative only\"");

    // 1. Publish with no subscriber at all: SDK path, the same stores without
    //    its SYS_WAKE, and one plain syscall as a yardstick.
    if let Ok(id) = shared_channel::create(BENCH_DATA_PAGES) {
        let grants = [bench_mem_grant(id, Rights::READ | Rights::WRITE)];
        match proc::spawn_with_grants("bus_pub", &["bench_pub", "$0"], &grants) {
            Ok((pid, _)) => {
                let _ = proc::set_affinity(pid, 1 << 0);
                let rc = wait_or_kill(pid);
                if rc != Some(0) {
                    crate::kprintln!("[BENCH] publish.no_sleeper rc={rc:?} (incomplete)");
                }
            }
            Err(e) => crate::kprintln!("[BENCH] publish.no_sleeper spawn failed: {e}"),
        }
        let _ = shared_channel::release_handle_ref(id);
    }

    // 2. Read latest: seed one sample, then time the SDK read in a subscriber.
    if let Ok(id) = shared_channel::create(BENCH_DATA_PAGES) {
        let seed_grants = [bench_mem_grant(id, Rights::READ | Rights::WRITE)];
        if let Ok((pid, _)) =
            proc::spawn_with_grants("bus_pub", &["bench_seed", "$0"], &seed_grants)
        {
            let _ = proc::set_affinity(pid, 1 << 0);
            let _ = wait_or_kill(pid);
        }
        let read_grants = [bench_mem_grant(id, Rights::READ)];
        let n_arg = alloc::format!("{BENCH_READ_N}");
        match proc::spawn_with_grants("bus_sub", &["bench_read", "$0", &n_arg], &read_grants) {
            Ok((pid, _)) => {
                let _ = proc::set_affinity(pid, 1 << 0);
                let rc = wait_or_kill(pid);
                if rc != Some(0) {
                    crate::kprintln!("[BENCH] read.latest rc={rc:?} (incomplete)");
                }
            }
            Err(e) => crate::kprintln!("[BENCH] read.latest spawn failed: {e}"),
        }
        let _ = shared_channel::release_handle_ref(id);
    }

    // 3. Publish to a woken subscriber on a different CPU.
    if ncpu >= 2 {
        let data = shared_channel::create(BENCH_DATA_PAGES);
        let ctl = shared_channel::create(1);
        if let (Ok(data_id), Ok(ctl_id)) = (data, ctl) {
            let n_arg = alloc::format!("{BENCH_WAKE_N}");
            let pub_grants = [
                bench_mem_grant(data_id, Rights::READ | Rights::WRITE),
                bench_mem_grant(ctl_id, Rights::READ | Rights::WRITE),
            ];
            let pub_res = proc::spawn_with_grants(
                "bus_pub",
                &["bench_wake_pub", "$0", "$1", &n_arg],
                &pub_grants,
            );
            match pub_res {
                Ok((pub_pid, _)) => {
                    let _ = proc::set_affinity(pub_pid, 1 << 0);
                    // The publisher writes its measured TSC rate into the
                    // control page only after the region header is live; the
                    // subscriber must not attach before that.
                    let ready = wait_region_word(ctl_id, 0, |hz| hz != 0, 200_000);
                    let sub_grants = [
                        bench_mem_grant(data_id, Rights::READ),
                        bench_mem_grant(ctl_id, Rights::READ | Rights::WRITE),
                    ];
                    match proc::spawn_with_grants(
                        "bus_sub",
                        &["bench_wake_sub", "$0", "$1", &n_arg],
                        &sub_grants,
                    ) {
                        Ok((sub_pid, _)) => {
                            let _ = proc::set_affinity(sub_pid, 1 << 1);
                            let sub_rc = wait_or_kill(sub_pid);
                            let pub_rc = wait_or_kill(pub_pid);
                            if ready && sub_rc == Some(0) && pub_rc == Some(0) {
                                crate::kprintln!("[BENCH] latency.wake layout=pub:0 sub:1");
                            } else {
                                crate::kprintln!(
                                    "[BENCH] latency.wake rc=(pub={pub_rc:?},sub={sub_rc:?}) ready={ready} (incomplete)"
                                );
                            }
                        }
                        Err(e) => {
                            crate::kprintln!("[BENCH] latency.wake sub spawn failed: {e}");
                            let _ = proc::terminate(pub_pid, -9);
                            let _ = wait_or_kill(pub_pid);
                        }
                    }
                }
                Err(e) => crate::kprintln!("[BENCH] latency.wake pub spawn failed: {e}"),
            }
            let _ = shared_channel::release_handle_ref(data_id);
            let _ = shared_channel::release_handle_ref(ctl_id);
        }
    } else {
        crate::kprintln!("[BENCH] latency.wake skipped: needs >= 2 cpus");
    }

    // 4. Frame hand-off proxy: ring publish of a descriptor and of a payload.
    if ncpu >= 2 {
        let data = shared_channel::create(RING_DATA_PAGES);
        let tail = shared_channel::create(1);
        if let (Ok(data_id), Ok(tail_id)) = (data, tail) {
            let small_arg = alloc::format!("{RING_SMALL_N}");
            let big_arg = alloc::format!("{RING_BIG_N}");
            let total_arg = alloc::format!("{}", RING_SMALL_N + RING_BIG_N);
            let pub_grants = [
                bench_mem_grant(data_id, Rights::READ | Rights::WRITE),
                bench_mem_grant(tail_id, Rights::READ | Rights::WRITE),
            ];
            match proc::spawn_with_grants(
                "bus_pub",
                &["bench_ring_pub", "$0", "$1", &small_arg, &big_arg],
                &pub_grants,
            ) {
                Ok((pub_pid, _)) => {
                    let _ = proc::set_affinity(pub_pid, 1 << 0);
                    // 'A' of the AIOSBUS magic: the header is live once written.
                    let ready = wait_region_word(data_id, 0, |w| w & 0xFF == b'A' as u64, 200_000);
                    let sub_grants = [
                        bench_mem_grant(data_id, Rights::READ),
                        bench_mem_grant(tail_id, Rights::READ | Rights::WRITE),
                    ];
                    match proc::spawn_with_grants(
                        "bus_sub",
                        &["bench_ring_sub", "$0", "$1", &total_arg],
                        &sub_grants,
                    ) {
                        Ok((sub_pid, _)) => {
                            let _ = proc::set_affinity(sub_pid, 1 << 1);
                            let sub_rc = wait_or_kill(sub_pid);
                            let pub_rc = wait_or_kill(pub_pid);
                            if !(ready && sub_rc == Some(0) && pub_rc == Some(0)) {
                                crate::kprintln!(
                                    "[BENCH] frame.ring rc=(pub={pub_rc:?},sub={sub_rc:?}) ready={ready} (incomplete)"
                                );
                            }
                        }
                        Err(e) => {
                            crate::kprintln!("[BENCH] frame.ring sub spawn failed: {e}");
                            let _ = proc::terminate(pub_pid, -9);
                            let _ = wait_or_kill(pub_pid);
                        }
                    }
                }
                Err(e) => crate::kprintln!("[BENCH] frame.ring pub spawn failed: {e}"),
            }
            let _ = shared_channel::release_handle_ref(data_id);
            let _ = shared_channel::release_handle_ref(tail_id);
        }
    } else {
        crate::kprintln!("[BENCH] frame.ring skipped: needs >= 2 cpus");
    }

    crate::kprintln!("[BENCH] done");
    Outcome::pass(name)
}
