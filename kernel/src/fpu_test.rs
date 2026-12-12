//! Ring-3 FPU/SSE/AVX isolation and BSP/AP parity tests (`M2-2`).
//!
//! Runs after `multicore_test::run_all()` (with AP scheduling active when
//! `cpus >= 2`) so tests exercise real hardware preemptions, voluntary blocking
//! syscalls, direct `sysretq` syscalls, and cross-CPU migrations.

use crate::arch::x86_64::{fpu, smp};
use crate::fpu_model::CPU_FEAT_SSE2;
use crate::proc;
use crate::scheduler;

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

fn kill_and_reap(pid: u16) {
    if pid == 0 {
        return;
    }
    let _ = proc::terminate(pid, -1);
    let _ = proc::join(pid);
    let _ = proc::reap(pid);
}

fn wait_and_reap(pid: u16) -> (Option<i64>, u32) {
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

/// Run the full M2-2 FPU/SSE/AVX isolation and BSP/AP parity suite.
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

    record(test_bsp_ap_parity());
    record(test_clean_entry_no_leak());
    record(test_preempt_and_syscall_isolation());
    record(test_cross_cpu_migration_isolation());

    let stats = scheduler::sched_lock_stats();
    crate::kprintln!(
        "[FPU] sched_lock_stats acq={} contended={} hold_max_ticks={}",
        stats.acquisitions,
        stats.contended,
        stats.hold_time_max
    );

    (passed, failed, skipped)
}

/// Every online CPU matches BSP's normalized `CR0`, `CR4`, and `XCR0`, and
/// `SYS_CPU_FEATURES` advertises at least baseline `SSE2`.
fn test_bsp_ap_parity() -> Outcome {
    let name = "fpu.bsp_ap_parity";
    crate::kprintln!("[TEST:BEGIN] {name}");
    let online = smp::online_count().max(1);
    let parity = fpu::bsp_ap_parity_ok(online);
    let feats = fpu::user_features();
    crate::kprintln!(
        "fpu: {name}: online={online} parity={parity} use_xsave={} cr4_fpu=0x{:x} xcr0=0x{:x} feats=0x{:x}",
        fpu::use_xsave(),
        fpu::required_cr4_fpu_bits(),
        fpu::active_xcr0(),
        feats
    );
    if !parity {
        return Outcome::fail(name, "BSP/AP CR0/CR4/XCR0 parity mismatch");
    }
    if (feats & CPU_FEAT_SSE2) == 0 {
        return Outcome::fail(name, "missing baseline SSE2 feature flag");
    }
    Outcome::pass(name)
}

/// Running an `fpu_noise` poison worker on a CPU and immediately launching a
/// fresh `fpu_entry` process on that same CPU observes canonical clean `FCW`
/// and `MXCSR` with zero leaked poison vectors.
fn test_clean_entry_no_leak() -> Outcome {
    let name = "fpu.clean_entry_no_leak";
    crate::kprintln!("[TEST:BEGIN] {name}");
    let target_cpu = if scheduler::active_cpus() >= 2 { 1 } else { 0 };

    let noise = match proc::spawn_pinned(
        "schedtask",
        &["fpu_noise", "40000", "0", "0xDEADBEEFCAFE0000"],
        target_cpu,
    ) {
        Ok(p) => p,
        Err(e) => {
            crate::kprintln!("fpu: {name}: noise spawn failed: {e}");
            return Outcome::fail(name, "fpu_noise spawn failed");
        }
    };
    let (noise_code, _) = wait_and_reap(noise);
    if noise_code != Some(0) {
        return Outcome::fail(name, "fpu_noise exited non-zero");
    }

    let entry = match proc::spawn_pinned(
        "schedtask",
        &["fpu_entry", "0xDEADBEEFCAFE0000"],
        target_cpu,
    ) {
        Ok(p) => p,
        Err(e) => {
            crate::kprintln!("fpu: {name}: entry spawn failed: {e}");
            return Outcome::fail(name, "fpu_entry spawn failed");
        }
    };
    let (entry_code, mask) = wait_and_reap(entry);
    crate::kprintln!(
        "fpu: {name}: cpu={target_cpu} noise_code={noise_code:?} entry_code={entry_code:?} mask=0x{mask:x}"
    );
    if entry_code == Some(0) && (mask & (1u32 << target_cpu)) != 0 {
        Outcome::pass(name)
    } else {
        Outcome::fail(name, "fresh Ring-3 thread saw non-clean FPU/MXCSR state")
    }
}

/// Co-pin `fpu_probe` and `fpu_noise` on one CPU so real hardware `irq_preempt`,
/// `SYS_YIELD` (`save_syscall_frame -> resume_user`), and direct `sysretq`
/// syscalls run while `fpu_noise` hammers `XMM0..15`, `YMM0..15`, `MXCSR`, and
/// `ST0`.
fn test_preempt_and_syscall_isolation() -> Outcome {
    let name = "fpu.preempt_and_syscall_isolation";
    crate::kprintln!("[TEST:BEGIN] {name}");
    let target_cpu = if scheduler::active_cpus() >= 2 { 1 } else { 0 };

    let noise = match proc::spawn_pinned(
        "schedtask",
        &["fpu_noise", "1000000000", "32", "0xDEAD_BEEF_CAFE_0000"],
        target_cpu,
    ) {
        Ok(p) => p,
        Err(e) => {
            crate::kprintln!("fpu: {name}: noise spawn failed: {e}");
            return Outcome::fail(name, "fpu_noise spawn failed");
        }
    };

    let probe = match proc::spawn_pinned(
        "schedtask",
        &[
            "fpu_probe",
            "6",
            "4096",
            "150000",
            "0x13579BDF2468ACE0",
            "FPU-PIN",
        ],
        target_cpu,
    ) {
        Ok(p) => p,
        Err(e) => {
            kill_and_reap(noise);
            crate::kprintln!("fpu: {name}: probe spawn failed: {e}");
            return Outcome::fail(name, "fpu_probe spawn failed");
        }
    };

    let (probe_code, probe_mask) = wait_and_reap(probe);
    kill_and_reap(noise);
    crate::kprintln!(
        "fpu: {name}: cpu={target_cpu} probe_code={probe_code:?} mask=0x{probe_mask:x}"
    );

    if probe_code == Some(0) && (probe_mask & (1u32 << target_cpu)) != 0 {
        Outcome::pass(name)
    } else {
        Outcome::fail(
            name,
            "FPU/SIMD register state corrupted across preemption/syscall",
        )
    }
}

/// Run unpinned `fpu_probe` pairs alongside unpinned `fpu_noise` workers so
/// threads migrate across active CPUs while preserving all vector registers.
fn test_cross_cpu_migration_isolation() -> Outcome {
    let name = "fpu.cross_cpu_migration_isolation";
    crate::kprintln!("[TEST:BEGIN] {name}");
    let cpus = scheduler::active_cpus();
    if cpus < 2 {
        return Outcome::skip(name, "needs >= 2 scheduling cpus");
    }

    let n0 = match proc::spawn(
        "schedtask",
        &["fpu_noise", "1000000000", "16", "0xDEAD_BEEF_1111_0000"],
    ) {
        Ok(p) => p,
        Err(_) => return Outcome::fail(name, "noise0 spawn failed"),
    };
    let n1 = match proc::spawn(
        "schedtask",
        &["fpu_noise", "1000000000", "16", "0xDEAD_BEEF_2222_0000"],
    ) {
        Ok(p) => p,
        Err(_) => {
            kill_and_reap(n0);
            return Outcome::fail(name, "noise1 spawn failed");
        }
    };

    let p0 = match proc::spawn(
        "schedtask",
        &[
            "fpu_probe",
            "4",
            "4096",
            "120000",
            "0x1122334455667788",
            "FPU-MIG0",
        ],
    ) {
        Ok(p) => p,
        Err(_) => {
            kill_and_reap(n0);
            kill_and_reap(n1);
            return Outcome::fail(name, "probe0 spawn failed");
        }
    };
    let p1 = match proc::spawn(
        "schedtask",
        &[
            "fpu_probe",
            "4",
            "4096",
            "120000",
            "0x8877665544332211",
            "FPU-MIG1",
        ],
    ) {
        Ok(p) => p,
        Err(_) => {
            kill_and_reap(p0);
            kill_and_reap(n0);
            kill_and_reap(n1);
            return Outcome::fail(name, "probe1 spawn failed");
        }
    };

    let (c0, m0) = wait_and_reap(p0);
    let (c1, m1) = wait_and_reap(p1);
    kill_and_reap(n0);
    kill_and_reap(n1);

    crate::kprintln!(
        "fpu: {name}: cpus={cpus} p0_code={c0:?} m0=0x{m0:x} p1_code={c1:?} m1=0x{m1:x}"
    );
    if c0 == Some(0) && c1 == Some(0) && m0 != 0 && m1 != 0 {
        Outcome::pass(name)
    } else {
        Outcome::fail(name, "cross-CPU FPU/SIMD isolation check failed")
    }
}
