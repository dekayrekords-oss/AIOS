//! Boot stress/soak testing: repeated QEMU launches with failure tracking.
//!
//! Each iteration uses a fully isolated [`crate::qemu::RunEnv`] (unique run
//! directory, writable disk, writable OVMF variables, scratch disk and serial
//! log) and launches QEMU in its own process group under a
//! [`crate::process::ChildGuard`], so only that iteration's VM is signalled and
//! reaped and no iteration can leave a QEMU behind.
//!
//! Classification is done by the pure [`classify_boot_log`], which is unit
//! tested on the host: a soak run's verdict never depends on I/O.

use crate::protocol;
use crate::qemu::{self, QemuConfig, QemuProcess, RunEnv};
use crate::run;
use crate::runner::{self, RunOutcome};
use crate::timeout::TimeoutBudget;
use std::io::Write;

/// Stress boot report.
#[derive(Debug, Default)]
pub struct StressReport {
    pub total: usize,
    pub successes: usize,
    pub panics: usize,
    pub timeouts: usize,
    pub ap_failures: usize,
    /// Iterations whose serial log was missing/foreign/empty/stale.
    pub unusable_logs: usize,
    pub setup_errors: usize,
    pub qemu_missing: bool,
    /// Run ids of every iteration, in order, for post-mortems.
    pub run_ids: Vec<String>,
}

impl StressReport {
    /// Anything that is not a clean boot counts as a failure.
    pub fn failures(&self) -> usize {
        self.panics + self.timeouts + self.ap_failures + self.unusable_logs + self.setup_errors
    }

    /// Human readable one-line verdict.
    pub fn verdict(&self) -> &'static str {
        if self.qemu_missing || self.failures() > 0 {
            "FAIL"
        } else {
            "PASS"
        }
    }
}

/// Outcome of a single soak iteration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootOutcome {
    Ok,
    Panic,
    Timeout,
    ApFailure,
    UnusableLog,
    SetupError,
    QemuMissing,
}

/// Wall-clock budget for one soak iteration when neither the command line nor
/// `AIOS_QEMU_TIMEOUT` set one.
///
/// A soak only has to reach the boot marker, not finish the suite, so this is
/// deliberately shorter than a `test` run's budget.
pub const DEFAULT_SOAK_BOOT_TIMEOUT_SECS: u64 = 15;

/// Run a stress/soak boot test: launch QEMU `count` times and track results.
///
/// `timeout_s` is the per-iteration budget; it is a parameter rather than a
/// constant because a one-vCPU soak pinned in CI needs a longer budget than a
/// local one (see the `soak1` command).
pub fn stress_boot(
    config: &QemuConfig,
    count: usize,
    timeout_s: u64,
) -> Result<StressReport, Box<dyn std::error::Error>> {
    let mut report = StressReport {
        total: count,
        ..Default::default()
    };

    for i in 1..=count {
        print!("Boot {i}/{count}... ");
        std::io::stdout().flush()?;

        let (outcome, run_id) = run_boot_iteration(config, timeout_s)?;
        if let Some(id) = run_id {
            report.run_ids.push(id);
        }
        match outcome {
            BootOutcome::Ok => {
                println!("OK");
                report.successes += 1;
            }
            BootOutcome::Panic => {
                println!("PANIC");
                report.panics += 1;
            }
            BootOutcome::Timeout => {
                println!("TIMEOUT");
                report.timeouts += 1;
            }
            BootOutcome::ApFailure => {
                println!("AP FAILURE");
                report.ap_failures += 1;
            }
            BootOutcome::UnusableLog => {
                println!("UNUSABLE LOG");
                report.unusable_logs += 1;
            }
            BootOutcome::SetupError => {
                println!("SETUP ERROR");
                report.setup_errors += 1;
            }
            BootOutcome::QemuMissing => {
                eprintln!("QEMU not available, aborting stress test");
                report.qemu_missing = true;
                report.total = i;
                break;
            }
        }
    }

    Ok(report)
}

/// Launch a single isolated QEMU run, wait for boot success (or timeout),
/// terminate/reap only that VM, and classify the result.
fn run_boot_iteration(
    config: &QemuConfig,
    timeout_s: u64,
) -> Result<(BootOutcome, Option<String>), Box<dyn std::error::Error>> {
    let mut run_env = match RunEnv::prepare(config) {
        Ok(env) => env,
        Err(e) => {
            // Missing QEMU surfaces at launch time, not here; this is a setup
            // error (e.g. disk image or OVMF absent).
            eprintln!("setup error: {e}");
            return Ok((BootOutcome::SetupError, None));
        }
    };
    let run_id = run_env.run.id().to_string();

    let mut cfg = config.clone();
    cfg.serial_log = Some(run_env.serial_log.clone());
    cfg.timeout_secs = Some(timeout_s);
    let log_path = run_env.serial_log.clone();

    let mut vm: QemuProcess = match qemu::launch_qemu(&cfg, &run_env) {
        Ok(vm) => vm,
        Err(e) => {
            return Ok((
                if qemu::is_qemu_missing_err(&*e) {
                    BootOutcome::QemuMissing
                } else {
                    BootOutcome::SetupError
                },
                Some(run_id),
            ));
        }
    };

    // A soak is budgeted with a single number on purpose: it only has to
    // reach the boot marker, so there is nothing to gain from the suite's
    // progress-aware clocks.
    let (outcome, _tracker) = runner::run_until(
        &mut vm,
        &log_path,
        &TimeoutBudget::from_secs(timeout_s),
        protocol::boot_success_marker,
    )?;

    // `run_until` reaped the VM unless it exited naturally; be certain.
    let _ = vm.terminate();

    // Stabilize the log, then validate it before a single marker is trusted.
    runner::wait_for_log_close(&log_path);

    let contents = match run::load_serial_log(&run_env.run) {
        Ok(log) => log.text,
        Err(problem) => {
            eprintln!("[{run_id}] serial log unusable: {problem}");
            run_env
                .run
                .record("failure.txt", &format!("serial log unusable: {problem}"))
                .ok();
            run_env.keep_artifacts();
            let problem_detail = problem.to_string();
            preserve_failure(
                &log_path,
                &run_id,
                BootOutcome::UnusableLog,
                &problem_detail,
                &run_env.run.git(),
                config,
            );
            return Ok((BootOutcome::UnusableLog, Some(run_id)));
        }
    };

    let classified = classify_boot_log(&contents, &outcome);
    if classified != BootOutcome::Ok {
        let detail = format!(
            "outcome={classified:?}\nqemu_exit={}\n",
            outcome
                .describe_exit()
                .unwrap_or_else(|| "terminated by harness".to_string())
        );
        run_env.run.record("failure.txt", &detail).ok();
        run_env.keep_artifacts();
        eprintln!(
            "Preserved failing soak run: {}",
            run_env.run.dir().display()
        );
        // The run directory lives under $TMPDIR, which CI never collects. The
        // log and its provenance also have to land in artifacts/baselines/,
        // the directory the pipeline uploads, or "10 boots, 1 panic" would
        // reach a human with nothing to look at.
        preserve_failure(
            &log_path,
            &run_id,
            classified,
            &detail,
            &run_env.run.git(),
            config,
        );
    }

    Ok((classified, Some(run_id)))
}

/// Copy a failing soak iteration's log and provenance into the artifact
/// directory, next to the failure artifacts of `test` runs.
///
/// A soak run is a run like any other, so Gate D's evidence rule applies to
/// it: the branch, commit and dirty state of the tree that panicked have to
/// survive the run directory being cleaned up.
fn preserve_failure(
    log_path: &std::path::Path,
    run_id: &str,
    outcome: BootOutcome,
    detail: &str,
    git: &crate::metadata::GitState,
    config: &QemuConfig,
) {
    let mut meta = String::from("# AIOS harness run artifact\n");
    meta.push_str("label=soak-failed\n");
    meta.push_str(&format!("run_id={run_id}\n"));
    meta.push_str(&format!("serial_log_source={}\n", log_path.display()));
    meta.push_str(&format!("outcome={outcome:?}\n"));
    meta.push_str(&format!(
        "cpus={}\nmemory_mb={}\nmachine={}\n",
        config.cpus, config.memory_mb, config.machine
    ));
    meta.push_str(&git.to_text());
    meta.push_str("validation=FAIL\n");
    meta.push_str(&format!(
        "validation_reason={}\n",
        detail.replace('\n', " ")
    ));

    runner::write_artifact(log_path, "soak-failed", &meta);
}

/// Classify a boot log: the verdict of one soak iteration.
///
/// Pure, so a soak run's verdict is testable without QEMU.
pub fn classify_boot_log(contents: &str, outcome: &RunOutcome) -> BootOutcome {
    let lower = contents.to_lowercase();

    if lower.contains("ap failed to start") || lower.contains("ap startup failed") {
        return BootOutcome::ApFailure;
    }
    if protocol::fatal_kernel_line(contents) {
        return BootOutcome::Panic;
    }
    if matches!(outcome, RunOutcome::Timeout { .. }) {
        return BootOutcome::Timeout;
    }
    if protocol::boot_success_marker(contents) {
        BootOutcome::Ok
    } else {
        BootOutcome::Timeout
    }
}

/// Print a stress boot report.
pub fn print_report(report: &StressReport) {
    println!();
    println!("=== AIOS Boot Stress Report ===");
    println!();
    println!("Boots attempted: {}", report.total);
    println!("Successful: {}", report.successes);
    println!("Panics: {}", report.panics);
    println!("Timeouts: {}", report.timeouts);
    println!("AP failures: {}", report.ap_failures);
    println!("Unusable logs: {}", report.unusable_logs);
    println!("Setup errors: {}", report.setup_errors);
    println!();

    if !report.run_ids.is_empty() {
        println!("Run ids: {}", report.run_ids.join(", "));
        println!();
    }

    println!("{}", report.verdict());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::progress::ProgressTracker;
    use crate::runner::RunOutcome;
    use crate::timeout::{TimeoutBudget, TimeoutReason};

    /// Any timeout: `classify_boot_log` only asks which variant it is, so the
    /// diagnosis carried by a real timeout is irrelevant here.
    fn timed_out() -> RunOutcome {
        RunOutcome::Timeout {
            diagnosis: ProgressTracker::new()
                .diagnose(TimeoutReason::Total, &TimeoutBudget::from_secs(1)),
        }
    }

    fn exited() -> RunOutcome {
        // Any exit status stands in for "QEMU ended on its own".
        let status = std::process::Command::new("sh")
            .arg("-c")
            .arg("exit 0")
            .status()
            .expect("run sh");
        RunOutcome::Exited { status }
    }

    const BOOTED: &str = "\
Hardware discovery complete.
Type 'help' at the aios> prompt. Boot shell ready.
";

    #[test]
    fn a_booted_log_is_ok() {
        assert_eq!(
            classify_boot_log(BOOTED, &RunOutcome::MarkerMatch),
            BootOutcome::Ok
        );
        assert_eq!(classify_boot_log(BOOTED, &exited()), BootOutcome::Ok);
    }

    #[test]
    fn a_panic_outranks_everything_else() {
        let log = format!("{BOOTED}KERNEL PANIC: null pointer\n");
        assert_eq!(
            classify_boot_log(&log, &RunOutcome::MarkerMatch),
            BootOutcome::Panic
        );
        assert_eq!(
            classify_boot_log("TRIPLE FAULT", &timed_out()),
            BootOutcome::Panic
        );
    }

    #[test]
    fn an_ap_failure_is_classified_separately() {
        assert_eq!(
            classify_boot_log("AP failed to start\n", &exited()),
            BootOutcome::ApFailure
        );
        assert_eq!(
            classify_boot_log("AP startup failed\n", &exited()),
            BootOutcome::ApFailure
        );
    }

    #[test]
    fn a_timeout_without_a_boot_marker_is_a_timeout() {
        assert_eq!(
            classify_boot_log("nothing here\n", &timed_out()),
            BootOutcome::Timeout
        );
    }

    #[test]
    fn an_empty_log_is_a_timeout_not_a_success() {
        assert_eq!(classify_boot_log("", &exited()), BootOutcome::Timeout);
    }

    #[test]
    fn report_counts_anything_unclean_as_a_failure() {
        let report = StressReport {
            total: 10,
            successes: 7,
            panics: 1,
            timeouts: 1,
            ap_failures: 0,
            unusable_logs: 1,
            setup_errors: 0,
            qemu_missing: false,
            run_ids: Vec::new(),
        };
        assert_eq!(report.failures(), 3);
        assert_eq!(report.verdict(), "FAIL");

        let clean = StressReport {
            total: 10,
            successes: 10,
            ..Default::default()
        };
        assert_eq!(clean.failures(), 0);
        assert_eq!(clean.verdict(), "PASS");
    }

    #[test]
    fn missing_qemu_always_fails_the_soak() {
        let report = StressReport {
            total: 1,
            qemu_missing: true,
            ..Default::default()
        };
        assert_eq!(report.verdict(), "FAIL");
    }
}
