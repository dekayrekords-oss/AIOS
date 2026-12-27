//! Milestone 2 end-to-end coexistence gate tests (`M2-7`).
//!
//! Four guest checks close the milestone on real hardware state, not on a
//! host-side model:
//! - `m2.shm_quota_and_handle_caps_enforced`: the M2-1 per-process ceilings are
//!   wired into a spawned `BestEffort` worker and the pure quota gates refuse
//!   one-past-the-cap allocations while accepting in-budget ones.
//! - `m2.sse_fpu_context_isolated`: M2-2's `SSE2` feature bit is advertised and
//!   two `Ring-3` FPU probe threads keep their own XMM/YMM/MXCSR state while an
//!   `fpu_noise` worker hammers the same core.
//! - `m2.gguf_inference_under_rt_load`: `bus_registry` (Normal), `m1_rt_ctrl`
//!   (Rt, isolated core 1 when `cpus >= 3`), `world_projector` (Normal) and
//!   `m2_llm_worker` (BestEffort) coexist while the worker streams
//!   `/data/M2_MICRO.GGUF` off the read-only virtio disk. The structured
//!   `m2: tokens=...` marker is emitted here so `xtask m2-check` can gate on it.
//! - `m2.rogue_llm_write_contained`: a worker granted `READ`-only on an SHM
//!   region tries to write it; the fault kills only that child and the
//!   sentinel survives.
//!
//! No GGUF weights are embedded in this ELF or in `kernel/embedded`: the model
//! payload is generated into the read-only FAT fixture at disk-build time.

use crate::arch::x86_64::fpu;
use crate::fpu_model::CPU_FEAT_SSE2;
use crate::ipc::{self, ObjectKind, Rights};
use crate::mm::shared_channel;
use crate::mm::shm_model::{self, ResourceQuotas, ResourceUsage};
use crate::proc::{self, HandleGrant};
use crate::scheduler;

/// Path of the generated fixture the worker streams from the read-only disk.
static KV_RESULT: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(0);

const MODEL_FILE: &str = "/data/M2_MICRO.GGUF";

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

/// Report the original concurrent test without running the full battery.
pub(super) fn check_native_batch() -> bool {
    let result = test_llm_par_concurrent();
    if result.ok && !result.skip {
        crate::kprintln!("[TEST:PASS] {}", result.name);
        true
    } else {
        crate::kprintln!(
            "[TEST:FAIL] {} skip={} reason={}",
            result.name, result.skip, result.detail
        );
        false
    }
}

/// Run the M2 gate and return `(passed, failed, skipped)` for the shell tally.
///
/// Each test opens its own `[TEST:BEGIN]` window; the structured M2 marker is
/// only valid inside the `m2.gguf_inference_under_rt_load` window, which the
/// `xtask` parser enforces.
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

    record(test_quota_and_handle_caps());
    record(test_file_quota_reservation_enforced());
    record(test_shm_grant_charge_follows_frames());
    record(test_sse_fpu_context_isolated());
    KV_RESULT.store(0, core::sync::atomic::Ordering::Relaxed);
    record(test_gguf_inference_under_rt_load());
    crate::kprintln!("[TEST:BEGIN] m3.kv_three_zone");
    record(match KV_RESULT.load(core::sync::atomic::Ordering::Relaxed) {
        1 => Outcome::pass("m3.kv_three_zone"),
        2 => Outcome::fail("m3.kv_three_zone", "zone_accounting"),
        _ => Outcome::skip("m3.kv_three_zone", "inference window unavailable"),
    });
    record(test_rogue_llm_write_contained());
    record(test_tiered_load_cold_vs_warm());
    record(test_llm_par_concurrent());

    (passed, failed, skipped)
}

/// STORAGE-2 guest proof: with the exFAT fixture mounted at `/data` through
/// the RAM tier (`TieredFs`), the first stream of the model file comes from
/// exFAT and the second from RAM. The worker's `load_probe` mode returns
/// its load time in ms as the exit code, so the comparison needs no console
/// parsing: cold (first spawn) must be strictly greater than warm (second
/// spawn, same kernel mount, file already in the RAM tier).
fn test_tiered_load_cold_vs_warm() -> Outcome {
    let name = "m2.tiered_load_cold_vs_warm";
    crate::kprintln!("[TEST:BEGIN] {name}");

    if let Err(skip) = binaries_ready(name, &["m2_llm_worker"]) {
        return skip;
    }
    if !crate::fileio::mount_installed() {
        return Outcome::skip(name, "no fixture mount");
    }
    if !crate::fileio::data_mount_tiered() {
        return Outcome::skip(name, "/data is not the tiered exFAT mount");
    }
    let be = ResourceQuotas::best_effort_default();
    // Force a cold RAM tier regardless of what earlier tests loaded.
    if let Err(e) = crate::fileio::flush_data_cache() {
        crate::kprintln!("m2: {name} flush_data_cache failed: {e:?}");
        return Outcome::fail(name, "could not flush the RAM tier");
    }
    let spawn_probe = || -> Option<(i64, u64)> {
        let r0 = crate::storage::fsprobe::exfat_read_sectors();
        let rc = match proc::spawn_with_grants_quotas_and_class(
            "m2_llm_worker",
            &["load_probe", MODEL_FILE],
            &[],
            None,
            proc::SchedClass::BestEffort,
            be,
        ) {
            Ok((pid, _)) => reap(pid),
            Err(_) => None,
        };
        rc.map(|ms| (ms, crate::storage::fsprobe::exfat_read_sectors() - r0))
    };
    let Some((cold_ms, cold_reads)) = spawn_probe() else {
        crate::kprintln!("m2: {name} cold spawn failed");
        return Outcome::fail(name, "cold load_probe spawn/reap failed");
    };
    let Some((warm_ms, warm_reads)) = spawn_probe() else {
        crate::kprintln!("m2: {name} warm spawn failed");
        return Outcome::fail(name, "warm load_probe spawn/reap failed");
    };
    crate::kprintln!(
        "m2: {name} model={MODEL_FILE} cold_ms={cold_ms} warm_ms={warm_ms} cold_reads={cold_reads} warm_reads={warm_reads}"
    );
    // Hard proof, not a timing assertion: the cold load must hit the exFAT
    // device (backing reads > 0) and the warm load — same kernel mount, file
    // already in the RAM tier — must issue ZERO backing reads.
    if cold_reads == 0 {
        return Outcome::fail(name, "cold load did not read the backing exFAT device");
    }
    if warm_reads != 0 {
        return Outcome::fail(name, "warm load was not served from the RAM tier");
    }
    if cold_ms <= 0 || warm_ms <= 0 {
        return Outcome::fail(name, "load_probe returned a non-positive load time");
    }
    Outcome::pass(name)
}

fn grant(id: shared_channel::RegionId, rights: Rights) -> HandleGrant {
    HandleGrant {
        kind: ObjectKind::Memory,
        object_id: id,
        rights,
    }
}

fn kill_and_reap(pid: u16) {
    if pid == 0 {
        return;
    }
    let _ = proc::terminate(pid, -9);
    let _ = proc::join(pid);
    let _ = proc::reap(pid);
}

fn reap(pid: u16) -> Option<i64> {
    let code = proc::wait(pid);
    if code.is_none() {
        kill_and_reap(pid);
    }
    code
}

fn binaries_ready(name: &'static str, bins: &[&str]) -> Result<(), Outcome> {
    for bin in bins {
        if crate::embedded::find(bin).is_none() {
            return Err(Outcome::skip(
                name,
                "M2 user binary not embedded in this build",
            ));
        }
    }
    Ok(())
}

/// `M2-1`: prove both sides of every per-process ceiling, then confirm the
/// ceilings actually reach a spawned `BestEffort` worker through `quotas_of`.
fn test_quota_and_handle_caps() -> Outcome {
    let name = "m2.shm_quota_and_handle_caps_enforced";
    crate::kprintln!("[TEST:BEGIN] {name}");

    let be = ResourceQuotas::best_effort_default();
    let below = ResourceUsage {
        handles: be.max_handles - 1,
        shm_pages: be.max_shm_pages - 1,
        shm_regions: be.max_shm_regions - 1,
        open_files: be.max_open_files - 1,
        pinned_pages: be.max_pinned_pages - 1,
        dmem_bytes: 0,
    };
    let at_cap = ResourceUsage {
        handles: be.max_handles,
        shm_pages: be.max_shm_pages,
        shm_regions: be.max_shm_regions,
        open_files: be.max_open_files,
        pinned_pages: be.max_pinned_pages,
        dmem_bytes: 0,
    };
    let plenty = u64::MAX / 4;

    let accepted = shm_model::check_handle_quota(be, below).is_ok()
        && shm_model::check_open_file_quota(be, below).is_ok()
        && shm_model::check_shm_create_quota(be, below, 1, plenty, 0).is_ok();
    let refused = shm_model::check_handle_quota(be, at_cap).is_err()
        && shm_model::check_open_file_quota(be, at_cap).is_err()
        && shm_model::check_shm_create_quota(be, at_cap, 1, plenty, 0).is_err()
        && shm_model::check_shm_create_quota(
            be,
            ResourceUsage::default(),
            be.max_shm_pages + 1,
            plenty,
            0,
        )
        .is_err();
    if !accepted || !refused {
        crate::kprintln!("m2: {name} accepted={accepted} refused={refused}");
        return Outcome::fail(name, "per-process quota gates did not enforce their caps");
    }

    if let Err(skip) = binaries_ready(name, &["m2_llm_worker"]) {
        return skip;
    }
    // A deliberately tiny budget: the probe creates one region then must be
    // refused on the second, without taking down the kernel or the scheduler.
    let tight = ResourceQuotas {
        max_handles: 8,
        max_shm_pages: 8,
        max_shm_regions: 1,
        max_open_files: 2,
        max_pinned_pages: 0,
        max_dmem_bytes: 0,
    };
    let pid = match proc::spawn_with_grants_quotas_and_class(
        "m2_llm_worker",
        &["quota_probe", "4"],
        &[],
        None,
        proc::SchedClass::BestEffort,
        tight,
    ) {
        Ok((pid, _)) => pid,
        Err(e) => {
            crate::kprintln!("m2: {name} spawn failed: {e}");
            return Outcome::fail(name, "quota_probe spawn failed");
        }
    };
    let observed = proc::quotas_of(pid);
    let rc = reap(pid);
    let quotas_ok = observed == Some(tight);
    if !quotas_ok || rc != Some(0) {
        crate::kprintln!("m2: {name} observed={observed:?} rc={rc:?}");
        return Outcome::fail(name, "spawned worker did not carry its BestEffort quotas");
    }
    crate::kprintln!(
        "m2: {name} best_effort={}/{}/{} pages={} files={} probe_rc={rc:?}",
        be.max_handles,
        be.max_shm_regions,
        be.max_shm_pages,
        be.max_open_files,
        tight.max_open_files
    );
    Outcome::pass(name)
}

/// `M2-1` MUST 1: the per-process open-file ceiling is a reservation taken
/// before `fileio`, not a stub that always says yes.
///
/// The exploit was a `BestEffort` loop that took every one of `fileio`'s 32
/// global slots although its own quota is 8. The worker opens the fixture
/// README until refused and returns the count, so this fails on the unfixed
/// base (verified at `bdb19a29`, which carries the same always-true
/// `file_quota_allows` stub as `45fe96cb`) and passes once `SYS_FILE_OPEN`
/// reserves.
fn test_file_quota_reservation_enforced() -> Outcome {
    let name = "m2.file_quota_reservation_enforced";
    crate::kprintln!("[TEST:BEGIN] {name}");

    if let Err(skip) = binaries_ready(name, &["m2_llm_worker"]) {
        return skip;
    }
    // The exploit needs a real file and the global table is shared, so this is
    // a disk-profile test in the same sense as the M2 file checks.
    if !crate::fileio::mount_installed() {
        return Outcome::skip(name, "no fixture mount");
    }
    let be = ResourceQuotas::best_effort_default();
    // Ask for more than both the process cap and the global table: the only
    // reason to stop before 20 is the per-process reservation.
    let pid = match proc::spawn_with_grants_quotas_and_class(
        "m2_llm_worker",
        &["file_probe", "/data/README.TXT", "20"],
        &[],
        None,
        proc::SchedClass::BestEffort,
        be,
    ) {
        Ok((pid, _)) => pid,
        Err(e) => {
            crate::kprintln!("m2: {name} spawn failed: {e}");
            return Outcome::fail(name, "file_probe spawn failed");
        }
    };
    let rc = reap(pid);
    let want = be.max_open_files as i64;
    if rc != Some(want) {
        crate::kprintln!(
            "m2: {name} opened={rc:?} want={want} (process cap {})",
            be.max_open_files
        );
        return Outcome::fail(name, "open-file quota did not stop the BestEffort probe");
    }
    crate::kprintln!("m2: {name} opened={rc:?} cap={want}");
    Outcome::pass(name)
}

/// `M2-1` MUST 2: a creator's SHM page charge follows the frames, not its last
/// handle close *and not its reap*.
///
/// Two halves, because the close bug and the reap bug are different:
/// - close: the creator makes 2 MiB regions, grants each to a sleeping holder,
///   and closes its own handle. With the charge tied to close the loop runs past
///   the 16 MiB cap; tied to the region's last reference it stops at
///   `max_shm_pages / 512 == 8`.
/// - reap: a creator that exits while its grantee still pins the frames must
///   keep occupying its process slot (and its charge) until those frames retire.
///   Without that, create → grant → exit → reap by a new creator hands the same
///   already-pinned memory to a fresh 16 MiB budget every time. The test runs a
///   fixed 8 such cycles (16 pages each, far under any PMM limit) and checks the
///   free-slot count: with the fix all 8 slots stay occupied while the holder
///   lives, without it every reap returns its slot immediately. Killing the
///   holder must then free the holder and all 8 retained slots.
fn test_shm_grant_charge_follows_frames() -> Outcome {
    let name = "m2.shm_grant_charge_follows_frames";
    crate::kprintln!("[TEST:BEGIN] {name}");

    if let Err(skip) = binaries_ready(name, &["m2_llm_worker"]) {
        return skip;
    }
    let be = ResourceQuotas::best_effort_default();
    let pages: u64 = 512; // 2 MiB per cycle
    let want = (be.max_shm_pages / pages) as i64;
    let free_before = proc::proc_counts().1;
    let holder = match proc::spawn_with_grants_quotas_and_class(
        "m2_llm_worker",
        &["hold", "60000"],
        &[],
        None,
        proc::SchedClass::BestEffort,
        be,
    ) {
        Ok((pid, _)) => pid,
        Err(e) => {
            crate::kprintln!("m2: {name} holder spawn failed: {e}");
            return Outcome::fail(name, "grant holder spawn failed");
        }
    };
    let pid_arg = alloc::format!("{holder}");
    let pages_arg = alloc::format!("{pages}");
    // 12 cycles is under the holder's 32-handle table and over the 8 that the
    // page cap permits, so a count of 12 is the unfixed behaviour.
    let creator = proc::spawn_with_grants_quotas_and_class(
        "m2_llm_worker",
        &[
            "shm_grant_probe",
            pages_arg.as_str(),
            pid_arg.as_str(),
            "12",
        ],
        &[],
        None,
        proc::SchedClass::BestEffort,
        be,
    );
    let rc = match creator {
        Ok((pid, _)) => reap(pid),
        Err(e) => {
            kill_and_reap(holder);
            crate::kprintln!("m2: {name} creator spawn failed: {e}");
            return Outcome::fail(name, "SHM grant probe spawn failed");
        }
    };
    // Do not return on a failed close half: the reap half below is the other
    // exploit and must get its own chance to show up in the same boot.
    let close_ok = rc == Some(want);
    // The creator is reaped, but its 8 granted regions still pin 4096 pages.
    // Its slot and page charge must still be occupied: holder (+1) and the
    // retained creator (+1) are both gone from the free list. Dropping the
    // charge at reap makes this `free_before - 1`.
    let free_retained = proc::proc_counts().1;
    let retained_ok = free_retained == free_before.saturating_sub(2);
    // Killing the holder retires the frames, which credits the dead creator's
    // charge and releases its slot even though no process ever reaps it again.
    kill_and_reap(holder);
    let free_released = proc::proc_counts().1;
    let close_released_ok = free_released == free_before;

    // Reap half: each new creator pins one 64 KiB region in a fresh holder and
    // exits. Only a slot that outlives the creator's charge can stop this.
    let reap_holder = match proc::spawn_with_grants_quotas_and_class(
        "m2_llm_worker",
        &["hold", "60000"],
        &[],
        None,
        proc::SchedClass::BestEffort,
        be,
    ) {
        Ok((pid, _)) => pid,
        Err(e) => {
            crate::kprintln!("m2: {name} reap holder spawn failed: {e}");
            return Outcome::fail(name, "grant holder spawn failed");
        }
    };
    let reap_pid_arg = alloc::format!("{reap_holder}");
    let small_pages_arg = alloc::format!("{}", 16u64);
    let free_reap = proc::proc_counts().1;
    // A fixed cycle count, not "until it breaks": the discriminator is the
    // *slot count* after the cycles, which does not depend on which cap the
    // loop would have hit. 8 x 16 pages is 128 pages, far under the 16 MiB
    // cap, and 8 grants are far under the holder's 32 handles, so nothing but
    // slot retention can change the free count.
    let cycles: i64 = 8;
    let mut cycle_rc = Some(0i64);
    let mut ran = 0i64;
    while ran < cycles {
        match proc::spawn_with_grants_quotas_and_class(
            "m2_llm_worker",
            &[
                "shm_grant_probe",
                small_pages_arg.as_str(),
                reap_pid_arg.as_str(),
                "1",
            ],
            &[],
            None,
            proc::SchedClass::BestEffort,
            be,
        ) {
            Ok((pid, _)) => {
                cycle_rc = reap(pid);
                ran += 1;
                if cycle_rc != Some(1) {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    // Each reaped creator still pins its region in the live holder, so each of
    // the `cycles` slots must stay occupied: `free_reap - cycles` with the fix,
    // `free_reap` without (reap returning the slot while the frames live).
    let free_held = proc::proc_counts().1;
    let held_ok = ran == cycles
        && cycle_rc == Some(1)
        && free_held == free_reap.saturating_sub(cycles as usize);
    kill_and_reap(reap_holder);
    let free_after_reap = proc::proc_counts().1;
    let reap_released_ok = free_after_reap == free_reap + 1;
    crate::kprintln!(
        "m2: {name} created={rc:?} want={want} close_ok={close_ok} free_before={free_before} retained={free_retained} released={free_released} reap_cycles={ran} reap_free={free_reap} reap_held={free_held} reap_released={free_after_reap}"
    );
    if !close_ok {
        return Outcome::fail(
            name,
            "grantee lifetime did not hold the creator's page charge",
        );
    }
    if !retained_ok || !close_released_ok {
        return Outcome::fail(
            name,
            "reaped creator's charge/slot did not follow the pinned frames",
        );
    }
    if !held_ok {
        return Outcome::fail(
            name,
            "reaped creators did not hold their slots/charges until the grantee died",
        );
    }
    if !reap_released_ok {
        return Outcome::fail(name, "released charges did not free their slots");
    }
    crate::kprintln!("m2: {name} page_cap={}", be.max_shm_pages);
    Outcome::pass(name)
}

/// `M2-2`: the advertised SSE2 feature bit and cross-preemption FPU isolation
/// are exercised from Ring 3 while another thread poisons the SIMD file.
fn test_sse_fpu_context_isolated() -> Outcome {
    let name = "m2.sse_fpu_context_isolated";
    crate::kprintln!("[TEST:BEGIN] {name}");

    let feats = fpu::user_features();
    if feats & CPU_FEAT_SSE2 == 0 {
        crate::kprintln!("m2: {name} feats=0x{feats:x} missing SSE2");
        return Outcome::fail(name, "SYS_CPU_FEATURES did not advertise baseline SSE2");
    }
    let online = scheduler::active_cpus();
    let target = if online >= 2 { 1 } else { 0 };
    let noise = match proc::spawn_pinned(
        "schedtask",
        &["fpu_noise", "1000000000", "32", "0xDEAD_BEEF_CAFE_0000"],
        target,
    ) {
        Ok(p) => p,
        Err(e) => {
            crate::kprintln!("m2: {name} noise spawn failed: {e}");
            return Outcome::fail(name, "fpu_noise spawn failed");
        }
    };
    let probe_a = proc::spawn_pinned(
        "schedtask",
        &[
            "fpu_probe",
            "6",
            "4096",
            "150000",
            "0x13579BDF2468ACE0",
            "M2-SSE-A",
        ],
        target,
    );
    let probe_b = proc::spawn_pinned(
        "schedtask",
        &[
            "fpu_probe",
            "6",
            "4096",
            "150000",
            "0x0BADF00D13572468",
            "M2-SSE-B",
        ],
        target,
    );

    let a = match probe_a {
        Ok(p) => reap(p),
        Err(_) => None,
    };
    let b = match probe_b {
        Ok(p) => reap(p),
        Err(_) => None,
    };
    kill_and_reap(noise);

    if a == Some(0) && b == Some(0) {
        crate::kprintln!("m2: {name} cpu={target} feats=0x{feats:x} probes=ok");
        Outcome::pass(name)
    } else {
        crate::kprintln!("m2: {name} cpu={target} probe_a={a:?} probe_b={b:?}");
        Outcome::fail(name, "XMM/YMM state leaked across Ring-3 preemption")
    }
}

/// The thirteen SHM regions used by the M2-7 coexistence window. A `Drop` impl
/// releases every kernel reference on all exit paths so a failed spawn cannot
/// silently leak frames into the next test.
struct Regions {
    ids: [u64; 13],
}

impl Regions {
    fn create() -> Result<Self, &'static str> {
        let mut ids = [0u64; 13];
        for (i, id) in ids.iter_mut().enumerate() {
            // The three SPSC tails need one page; all payloads need two.
            let pages = if matches!(i, 2 | 4 | 6 | 11 | 12) { 1 } else { 2 };
            match shared_channel::create(pages) {
                Ok(created) => *id = created,
                Err(e) => {
                    for prev in ids.iter().take(i) {
                        if *prev != 0 {
                            let _ = shared_channel::release_handle_ref(*prev);
                        }
                    }
                    return Err(e);
                }
            }
        }
        Ok(Self { ids })
    }

    fn id(&self, index: usize) -> u64 {
        self.ids[index]
    }

    fn grant(&self, index: usize, rights: Rights) -> HandleGrant {
        grant(self.ids[index], rights)
    }
}

impl Drop for Regions {
    fn drop(&mut self) {
        for id in self.ids {
            if id != 0 {
                let _ = shared_channel::release_handle_ref(id);
            }
        }
    }
}

/// Offline `bus_registry` (Normal), RT controller, projector and disk-backed
/// worker all run at once. The kernel times the worker, checks the response
/// through a separate verifier process, and publishes the gate marker.
fn test_gguf_inference_under_rt_load() -> Outcome {
    let name = "m2.gguf_inference_under_rt_load";
    crate::kprintln!("[TEST:BEGIN] {name}");

    if let Err(skip) = binaries_ready(
        name,
        &[
            "bus_registry",
            "m1_rt_ctrl",
            "world_projector",
            "m2_llm_worker",
        ],
    ) {
        return skip;
    }
    if crate::embedded::find("m2_llm_worker").is_none() {
        return Outcome::skip(name, "m2_llm_worker binary not embedded");
    }

    let active0 = shared_channel::active_count();
    let regions = match Regions::create() {
        Ok(r) => r,
        Err(e) => return Outcome::fail(name, e),
    };

    // M2 topics: [now, delta payload, delta tail, request payload, request
    // tail, response payload, response tail].
    let init_context = [
        regions.grant(0, Rights::READ | Rights::WRITE),
        regions.grant(1, Rights::READ | Rights::WRITE),
        regions.grant(2, Rights::READ | Rights::WRITE),
    ];
    let projector_init = match proc::spawn_with_grants(
        "world_projector",
        &["init", "$0", "$1", "$2"],
        &init_context,
    ) {
        Ok((pid, _)) => pid,
        Err(e) => return Outcome::fail(name, e),
    };
    if reap(projector_init) != Some(0) {
        return Outcome::fail(name, "world_projector init failed");
    }
    let seed = [
        regions.grant(3, Rights::READ | Rights::WRITE),
        regions.grant(4, Rights::READ | Rights::WRITE),
    ];
    let request_pid =
        match proc::spawn_with_grants("m2_llm_worker", &["request", "$0", "$1"], &seed) {
            Ok((pid, _)) => pid,
            Err(e) => return Outcome::fail(name, e),
        };
    if reap(request_pid) != Some(0) {
        return Outcome::fail(name, "canned LLM request seed failed");
    }

    // M1 topics: [plant, advisor, cmd, telemetry payload, telemetry tail].
    // Indexes 7..11 in `Regions`.
    let m1_init = [
        regions.grant(7, Rights::READ | Rights::WRITE),
        regions.grant(8, Rights::READ | Rights::WRITE),
        regions.grant(9, Rights::READ | Rights::WRITE),
        regions.grant(10, Rights::READ | Rights::WRITE),
        regions.grant(11, Rights::READ | Rights::WRITE),
    ];
    let rt_init = match proc::spawn_with_grants(
        "m1_rt_ctrl",
        &["init", "$0", "$1", "$2", "$3", "$4"],
        &m1_init,
    ) {
        Ok((pid, _)) => pid,
        Err(e) => return Outcome::fail(name, e),
    };
    if reap(rt_init) != Some(0) {
        return Outcome::fail(name, "m1_rt_ctrl init failed");
    }

    // A Normal-class registry with no publishers: it blocks on its request
    // port, proving the RT and BestEffort workers coexist with a live service.
    let request_port = ipc::port_create();
    if request_port == 0 {
        return Outcome::fail(name, "could not create registry request port");
    }
    let port_s = alloc::format!("{request_port}");
    let registry_grants = [HandleGrant {
        kind: ObjectKind::Port,
        object_id: request_port,
        rights: proc::RIGHT_RECV,
    }];
    let registry_pid = match proc::spawn_with_grants_quotas_and_class(
        "bus_registry",
        &[port_s.as_str(), "-"],
        &registry_grants,
        None,
        proc::SchedClass::Normal,
        shm_model::ResourceQuotas::normal_default(),
    ) {
        Ok((pid, _)) => pid,
        Err(e) => {
            let _ = ipc::port_close(request_port);
            return Outcome::fail(name, e);
        }
    };

    let rt_grants = [
        regions.grant(7, Rights::READ | Rights::WRITE),
        regions.grant(8, Rights::READ),
        regions.grant(9, Rights::READ | Rights::WRITE),
        regions.grant(10, Rights::READ | Rights::WRITE),
        regions.grant(11, Rights::READ | Rights::WRITE),
    ];
    let rt_pid = match proc::spawn_with_grants_quotas_and_class(
        "m1_rt_ctrl",
        &["coexist", "$0", "$1", "$2", "$3", "$4"],
        &rt_grants,
        None,
        proc::SchedClass::Rt,
        shm_model::ResourceQuotas::normal_default(),
    ) {
        Ok((pid, _)) => pid,
        Err(e) => {
            kill_and_reap(registry_pid);
            let _ = ipc::port_close(request_port);
            return Outcome::fail(name, e);
        }
    };
    if scheduler::active_cpus() >= 3 {
        let _ = proc::set_affinity(rt_pid, 1u32 << 1);
    }

    // The RT loop needs an advisor publisher to drive its CBF decisions; keep
    // it off the isolated RT core while the LLM worker loads from disk.
    let ai_grants = [
        regions.grant(7, Rights::READ),
        regions.grant(8, Rights::READ | Rights::WRITE),
    ];
    let ai_pid = match proc::spawn_with_grants_and_class(
        "m1_ai_worker",
        &["coexist", "$0", "$1"],
        &ai_grants,
        proc::SchedClass::BestEffort,
    ) {
        Ok((pid, _)) => pid,
        Err(e) => {
            kill_and_reap(rt_pid);
            kill_and_reap(registry_pid);
            let _ = ipc::port_close(request_port);
            return Outcome::fail(name, e);
        }
    };
    if scheduler::active_cpus() >= 2 {
        let _ = proc::set_affinity(ai_pid, 1u32 << 0);
    }

    let projector_grants = [
        regions.grant(7, Rights::READ),
        regions.grant(9, Rights::READ),
        regions.grant(10, Rights::READ),
        regions.grant(11, Rights::READ | Rights::WRITE),
        regions.grant(0, Rights::READ | Rights::WRITE),
        regions.grant(1, Rights::READ | Rights::WRITE),
        regions.grant(2, Rights::READ | Rights::WRITE),
    ];
    let proj_pid = match proc::spawn_with_grants_quotas_and_class(
        "world_projector",
        &["run", "$0", "$1", "$2", "$3", "$4", "$5", "$6", "8"],
        &projector_grants,
        None,
        proc::SchedClass::Normal,
        shm_model::ResourceQuotas::normal_default(),
    ) {
        Ok((pid, _)) => pid,
        Err(e) => {
            kill_and_reap(ai_pid);
            kill_and_reap(rt_pid);
            kill_and_reap(registry_pid);
            let _ = ipc::port_close(request_port);
            return Outcome::fail(name, e);
        }
    };

    let worker_grants = [
        regions.grant(0, Rights::READ),
        regions.grant(1, Rights::READ),
        regions.grant(2, Rights::READ | Rights::WRITE),
        regions.grant(3, Rights::READ),
        regions.grant(4, Rights::READ | Rights::WRITE),
        regions.grant(5, Rights::READ | Rights::WRITE),
        regions.grant(6, Rights::READ | Rights::WRITE),
        regions.grant(12, Rights::READ | Rights::WRITE),
    ];
    crate::kprintln!("m2: {name} model={MODEL_FILE} class=BestEffort");
    let started = crate::syscall::clock_ns_now();
    let worker_pid = match proc::spawn_with_grants_quotas_and_class(
        "m2_llm_worker",
        &[
            "disk_run", "$0", "$1", "$2", "$3", "$4", "$5", "$6", "1", "$7",
        ],
        &worker_grants,
        None,
        proc::SchedClass::BestEffort,
        shm_model::ResourceQuotas::best_effort_default(),
    ) {
        Ok((pid, _)) => pid,
        Err(e) => {
            kill_and_reap(proj_pid);
            kill_and_reap(ai_pid);
            kill_and_reap(rt_pid);
            kill_and_reap(registry_pid);
            let _ = ipc::port_close(request_port);
            return Outcome::fail(name, e);
        }
    };
    let worker_quotas = proc::quotas_of(worker_pid);
    let worker_rc = reap(worker_pid);
    let metrics = unsafe {
        crate::mm::shared_channel::phys_base(regions.id(12))
            .map(|base| core::slice::from_raw_parts(base as *const u64, 16))
    };
    let promotions = metrics.map(|m| m[0]).unwrap_or(0);
    let evictions = metrics.map(|m| m[1]).unwrap_or(0);
    let hot = metrics.map(|m| m[2]).unwrap_or(0);
    let warm = metrics.map(|m| m[3]).unwrap_or(0);
    let cold = metrics.map(|m| m[4]).unwrap_or(0);
    let zoned_tokens = metrics.map(|m| m[5]).unwrap_or(0);
    let baseline_tokens = metrics.map(|m| m[6]).unwrap_or(0);
    let tokens_equal = metrics.map(|m| m[7]).unwrap_or(0);
    // Words 13..16 are the worker's phase clocks: when the weights were in
    // memory, and the prefill/decode windows of the served request.
    let load_done_ns = metrics.map(|m| m[13]).unwrap_or(0);
    let prefill_ns = metrics.map(|m| m[14]).unwrap_or(0);
    let decode_ns = metrics.map(|m| m[15]).unwrap_or(0);
    let finished_ns = crate::syscall::clock_ns_now();
    let elapsed_ns = finished_ns.saturating_sub(started);
    let rt_rc = reap(rt_pid);
    let ai_rc = reap(ai_pid);
    let proj_rc = reap(proj_pid);
    kill_and_reap(registry_pid);
    let _ = ipc::port_close(request_port);

    // Read the response from an independent READ-only verifier, exactly as the
    // bus gate does: a worker publishing garbage cannot satisfy itself.
    let verify_grants = [
        regions.grant(5, Rights::READ),
        regions.grant(6, Rights::READ | Rights::WRITE),
    ];
    let verified = if worker_rc == Some(0) {
        match proc::spawn_with_grants(
            "m2_llm_worker",
            &[
                "verify",
                "$0",
                "$1",
                "1295142194",
                "4",
                "65", // REQ_ID 0x4D324D32, four 'A' tokens
            ],
            &verify_grants,
        ) {
            Ok((pid, _)) => reap(pid) == Some(0),
            Err(_) => false,
        }
    } else {
        false
    };

    // All grants are gone; release the kernel's own region references before
    // comparing the active-region census to its pre-test baseline.
    drop(regions);
    let active1 = shared_channel::active_count();
    let loaded = worker_quotas == Some(shm_model::ResourceQuotas::best_effort_default());
    let total_ms = (elapsed_ns / 1_000_000).max(1);
    let tokens: u64 = if verified { 4 } else { 0 };
    // `tok_s_x100` stays the end-to-end number (spawn-to-response, so FAT load
    // included) to keep gates and history comparable. Beside it, report the
    // real phases the worker clocks: load_ms from the kernel's pre-spawn clock
    // to the worker's "weights are in memory" timestamp, then the worker's own
    // prefill/decode windows. Fall back to the old halves only when a phase
    // clock is absent (worker failed before publishing).
    let load_ms = if load_done_ns > started && load_done_ns <= finished_ns {
        ((load_done_ns - started) / 1_000_000).max(1)
    } else {
        total_ms
    };
    let prefill_ms = if prefill_ns > 0 {
        (prefill_ns / 1_000_000).max(1)
    } else {
        (total_ms / 2).max(1)
    };
    let decode_ms = if decode_ns > 0 {
        (decode_ns / 1_000_000).max(1)
    } else {
        (total_ms - total_ms / 2).max(1)
    };
    let tok_s_x100 = tokens.saturating_mul(100_000) / total_ms;
    // Real decode throughput, x100. Use the nanosecond window so a sub-ms
    // decode does not quantise to zero.
    let decode_tok_s_x100 = if decode_ns > 0 {
        tokens.saturating_mul(100_000_000_000) / decode_ns
    } else {
        tokens.saturating_mul(100_000) / decode_ms
    };
    // The RT controller exits 0 only when its own deadline accounting stayed
    // clean; the response verifier catches torn/corrupted ring payloads. The
    // M1 gate parser reads the controller's detailed counters independently.
    let rt_misses = if rt_rc == Some(0) { 0 } else { 1 };
    let torn = if verified { 0 } else { 1 };
    let quota_ok = if loaded { 1 } else { 0 };
    let fpu_ok = if fpu::user_features() & CPU_FEAT_SSE2 != 0 {
        1
    } else {
        0
    };

    crate::kprintln!(
        "m2: tokens={tokens} tok_s_x100={tok_s_x100} prefill_ms={prefill_ms} decode_ms={decode_ms} load_ms={load_ms} decode_tok_s_x100={decode_tok_s_x100} rt_misses={rt_misses} torn={torn} quota_ok={quota_ok} fpu_ok={fpu_ok}"
    );

    let m3_clean = worker_rc == Some(0)
        && promotions > 0
        && evictions > 0
        && zoned_tokens == baseline_tokens
        && tokens_equal == 1;
    crate::kprintln!(
        "m3: test=m3.kv_three_zone hot={hot} warm={warm} cold={cold} promotions={promotions} evictions={evictions} tokens={zoned_tokens} baseline_tokens={baseline_tokens} equal={tokens_equal}"
    );
    KV_RESULT.store(if m3_clean { 1 } else { 2 }, core::sync::atomic::Ordering::Relaxed);
    let clean = worker_rc == Some(0)
        && rt_rc == Some(0)
        && ai_rc == Some(0)
        && proj_rc == Some(0)
        && verified
        && loaded
        && active1 == active0
        && m3_clean;
    if clean {
        Outcome::pass(name)
    } else {
        crate::kprintln!(
            "m2: {name} worker={worker_rc:?} rt={rt_rc:?} ai={ai_rc:?} proj={proj_rc:?} verified={verified} active=({active0}->{active1})"
        );
        Outcome::fail(
            name,
            "disk-backed LLM inference did not coexist with RT load",
        )
    }
}

/// `M2-7` adversarial check: a READ-only mapping must refuse a write and the
/// fault must be contained to the offending child.
fn test_rogue_llm_write_contained() -> Outcome {
    let name = "m2.rogue_llm_write_contained";
    crate::kprintln!("[TEST:BEGIN] {name}");

    if let Err(skip) = binaries_ready(name, &["m2_llm_worker"]) {
        return skip;
    }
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
    let pid = match proc::spawn_with_grants("m2_llm_worker", &["rogue_write", "$0"], &grants) {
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
            crate::kprintln!("m2: {name} rc={c} intact={intact}");
            Outcome::fail(name, "READ-only SHM write was not faulted cleanly")
        }
        None => Outcome::fail(name, "rogue_write child failed to reap"),
    }
}

/// LLM-PAR guest check: five distinct requests enter the request ring before
/// the worker starts, and one long-lived `par` worker answers all five. Four
/// run at once (the batch's slot count) and the fifth joins as a slot frees.
///
/// The metric region carries `done`, `max_active`, `served` and `refused`; the
/// per-request admitted→first→done times are printed by the worker itself, and
/// an independent verifier process reads the streamed replies out of the
/// response ring, so the worker cannot witness its own output.
fn test_llm_par_concurrent() -> Outcome {
    let name = "m2.llm_par_concurrent";
    crate::kprintln!("[TEST:BEGIN] {name}");

    if let Err(skip) = binaries_ready(name, &["world_projector", "m2_llm_worker"]) {
        return skip;
    }

    const REQUESTS: u64 = 5;
    let active0 = shared_channel::active_count();
    let regions = match Regions::create() {
        Ok(r) => r,
        Err(e) => return Outcome::fail(name, e),
    };

    // The par worker drains the delta ring at startup, so it must be live.
    let init_context = [
        regions.grant(0, Rights::READ | Rights::WRITE),
        regions.grant(1, Rights::READ | Rights::WRITE),
        regions.grant(2, Rights::READ | Rights::WRITE),
    ];
    let projector_init = match proc::spawn_with_grants(
        "world_projector",
        &["init", "$0", "$1", "$2"],
        &init_context,
    ) {
        Ok((pid, _)) => pid,
        Err(e) => return Outcome::fail(name, e),
    };
    if reap(projector_init) != Some(0) {
        return Outcome::fail(name, "world_projector init failed");
    }

    // Five distinct requests, queued before the worker opens the ring.
    let seed = [
        regions.grant(3, Rights::READ | Rights::WRITE),
        regions.grant(4, Rights::READ | Rights::WRITE),
    ];
    let seed_pid = match proc::spawn_with_grants(
        "m2_llm_worker",
        &["par_seed", "$0", "$1", "5", "1295142912"],
        &seed,
    ) {
        Ok((pid, _)) => pid,
        Err(e) => return Outcome::fail(name, e),
    };
    if reap(seed_pid) != Some(0) {
        return Outcome::fail(name, "the par request seed failed");
    }

    // The verifier runs alongside the worker: 5 requests * (4 RUNNING chunks
    // + 1 DONE) = 25 messages, which would overflow the 16-slot response ring
    // if nobody drained it. The worker blocks on publish (never drops), so the
    // verifier must consume concurrently.
    let verify_grants = [
        regions.grant(5, Rights::READ),
        regions.grant(6, Rights::READ | Rights::WRITE),
    ];
    let verifier_pid = match proc::spawn_with_grants(
        "m2_llm_worker",
        &["par_verify", "$0", "$1", "5"],
        &verify_grants,
    ) {
        Ok((pid, _)) => pid,
        Err(e) => return Outcome::fail(name, e),
    };

    // argv[9] is the metric region, argv[10] = 5 requests, argv[11] = idle
    // milliseconds. A positive count makes the worker exit when the batch is
    // done instead of waiting for its long-lived idle deadline.
    let worker_grants = [
        regions.grant(0, Rights::READ),
        regions.grant(1, Rights::READ),
        regions.grant(2, Rights::READ | Rights::WRITE),
        regions.grant(3, Rights::READ),
        regions.grant(4, Rights::READ | Rights::WRITE),
        regions.grant(5, Rights::READ | Rights::WRITE),
        regions.grant(6, Rights::READ | Rights::WRITE),
        regions.grant(12, Rights::READ | Rights::WRITE),
    ];
    crate::kprintln!("m2: {name} requests={REQUESTS} slots=arena class=BestEffort");
    let started = crate::syscall::clock_ns_now();
    let worker_pid = match proc::spawn_with_grants_quotas_and_class(
        "m2_llm_worker",
        &[
            "par", "$0", "$1", "$2", "$3", "$4", "$5", "$6", "$7", "5", "0",
        ],
        &worker_grants,
        None,
        proc::SchedClass::BestEffort,
        shm_model::ResourceQuotas::best_effort_default(),
    ) {
        Ok((pid, _)) => pid,
        Err(e) => {
            let _ = reap(verifier_pid);
            return Outcome::fail(name, e);
        }
    };
    let worker_rc = reap(worker_pid);
    let verifier_rc = reap(verifier_pid);
    let elapsed_ms = crate::syscall::clock_ns_now().saturating_sub(started) / 1_000_000;

    let metrics = unsafe {
        crate::mm::shared_channel::phys_base(regions.id(12))
            .map(|base| core::slice::from_raw_parts(base as *const u64, 8))
    };
    let done = metrics.map(|m| m[0]).unwrap_or(0);
    let max_active = metrics.map(|m| m[1]).unwrap_or(0);
    let served = metrics.map(|m| m[2]).unwrap_or(0);
    let refused = metrics.map(|m| m[3]).unwrap_or(0);
    let verified = verifier_rc == Some(0);

    drop(regions);
    let active1 = shared_channel::active_count();
    let clean = worker_rc == Some(0)
        && verified
        && done == REQUESTS
        && served == REQUESTS
        && refused == 0
        && max_active >= 4
        && active1 == active0;
    crate::kprintln!(
        "m2: {name} worker={worker_rc:?} verified={verified} verifier={verifier_rc:?} done={done} served={served} refused={refused} max_active={max_active} elapsed_ms={elapsed_ms} active=({active0}->{active1})"
    );
    if clean {
        Outcome::pass(name)
    } else {
        Outcome::fail(name, "continuous batching did not serve every request")
    }
}
