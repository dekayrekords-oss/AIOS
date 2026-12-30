//! Test runner: launches QEMU, monitors the serial log, and validates the
//! result against the test protocol defined in [`crate::protocol`].
//!
//! A run can only pass through [`run_tests`], which:
//!
//! 1. creates an isolated [`RunEnv`] (unique run directory, own disk, own OVMF
//!    variables, own scratch disk, own serial log),
//! 2. launches QEMU in its own process group under a
//!    [`crate::process::ChildGuard`], so the VM is terminated and reaped on
//!    every exit path,
//! 3. waits for the suite-complete marker, natural exit, or the timeout,
//! 4. validates the serial log with [`crate::run::load_serial_log`] — a
//!    missing, foreign, empty, stale or truncated log is a hard failure, and
//! 5. records the run id and the git branch/commit/dirty state with the result,
//!    preserving the serial log plus a `.log.meta` sidecar on failure.

use crate::metadata::GitState;
use crate::progress::{self, LogTail, ProgressTracker, TestTiming, TimeoutDiagnosis};
use crate::protocol::{self, TestMarker, TestResult};
use crate::qemu::{self, QemuConfig, QemuProcess, RunEnv};
use crate::run;
use crate::timeout::{TimeoutBudget, TimeoutReason};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::time::{Duration, Instant};

/// Test suite report.
#[derive(Debug, Default, Clone)]
pub struct TestReport {
    pub results: Vec<TestResult>,
    pub fatal_error: Option<String>,
    pub boot_ok: bool,
    pub suite_complete: bool,
    pub reported_passed: usize,
    pub reported_failed: usize,
    /// Suite total for skipped tests, when the kernel reported one (`None`
    /// means the suite did not claim a skip total).
    pub reported_skipped: Option<usize>,
    /// The serial log ended mid-line: QEMU was killed while flushing.
    pub truncated_log: bool,
    /// OVMF never handed off to the kernel (see [`protocol::firmware_stall_line`]).
    pub firmware_stalled: bool,
    /// Run id this report was derived from (`None` for synthetic reports).
    pub run_id: Option<String>,
    /// Branch/commit/dirty state of the tree under test.
    pub git: Option<GitState>,
    /// How QEMU ended, when it ended on its own.
    pub qemu_exit: Option<String>,
    /// QEMU exited on its own with a non-success status.
    ///
    /// `qemu_exit` alone cannot make this decision: it is a *string*, and
    /// "terminated by harness" is what a marker-matched run prints. This field
    /// is set from the reaped status itself, so "the guest process said it
    /// failed" is a clause of the contract rather than something a reader has
    /// to notice beside it.
    pub qemu_exit_unclean: bool,
    pub log_path: Option<PathBuf>,
    /// Wall-clock duration of every test the harness saw begin and end.
    pub timings: Vec<TestTiming>,
    /// How long the guest ran, start to finish.
    pub elapsed: Option<Duration>,
    /// Longest the serial log stayed silent between two progress events.
    ///
    /// This is the number the inactivity budget has to beat, so it is printed
    /// next to it: the claim "a slow host is not failed" stays checkable.
    pub max_silence: Option<Duration>,
    /// Why the run was killed, when it was killed for running out of budget.
    pub timeout: Option<TimeoutDiagnosis>,
    /// `[LOCK:ORDER]` marker shapes the guest printed, excluding the negative
    /// control's own probe pair, as `(shape, count)`. Non-empty means the
    /// published lock hierarchy was inverted at runtime.
    pub lock_order_violations: Vec<(String, usize)>,
    /// Occurrences of [`protocol::LOCK_ORDER_PROBE`] — the deliberate inversion
    /// `sync.lock_order_violation` takes to prove the detector fires. Not a
    /// failure; it is the control that makes the count above meaningful.
    pub lock_order_probe: usize,
    /// Parsed M1 latency and safety-supervisor records (`M1-6`).
    pub m1_metrics: Vec<protocol::M1GateMetrics>,
    /// M1 gate threshold/missing-telemetry violations observed during parsing.
    pub m1_gate_violations: Vec<String>,
    /// Parsed M2 coexistence records (`M2-7`).
    pub m2_metrics: Vec<protocol::M2GateMetrics>,
    /// M2 gate threshold/missing-marker violations observed during parsing.
    pub m2_gate_violations: Vec<String>,
    /// Parsed M3 gate records (`M3-7`).
    pub m3_metrics: Vec<protocol::M3GateMetrics>,
    /// M3 threshold/missing-marker violations observed during parsing.
    pub m3_gate_violations: Vec<String>,
    pub m3_profile: Option<protocol::M3Profile>,
    pub m3_envelope_error: Option<String>,
}

/// The battery's first case, as named at its single `[TEST:BEGIN]` site
/// (`kernel/src/shell.rs`). Its verdict is where the boot path's own self-checks
/// stop and the suite's cases start, so [`TestReport::verdict_split`] reads the
/// two halves apart at this name.
const BATTERY_FIRST_CASE: &str = "boot";

impl TestReport {
    /// Validate a run against the full success contract.
    ///
    /// A successful run requires:
    ///   - boot marker,
    ///   - at least one test result,
    ///   - no unfinished test (timeout),
    ///   - no failure marker,
    ///   - no panic/fatal marker,
    ///   - a suite-complete marker,
    ///   - a log that is not truncated,
    ///   - a QEMU that ended cleanly when it ended on its own,
    ///   - no `[LOCK:ORDER]` marker outside the negative control's own probe,
    ///   - matching reported/observed totals.
    pub fn validate(&self) -> Result<(), String> {
        if let Some(e) = &self.fatal_error {
            return Err(format!("fatal condition: {e}"));
        }
        if !self.boot_ok {
            return Err("missing boot marker".to_string());
        }
        if self.results.is_empty() {
            return Err("no test results".to_string());
        }
        if self
            .results
            .iter()
            .any(|r| matches!(r, TestResult::Fail { .. }))
        {
            return Err("test failure marker detected".to_string());
        }
        if self
            .results
            .iter()
            .any(|r| matches!(r, TestResult::Timeout { .. }))
        {
            return Err("unfinished test detected (timeout)".to_string());
        }
        if !self.suite_complete {
            return Err("missing suite-complete marker".to_string());
        }
        if self.truncated_log {
            return Err("serial log is truncated".to_string());
        }
        if self.qemu_exit_unclean {
            return Err(format!(
                "qemu exited uncleanly: {}",
                self.qemu_exit.as_deref().unwrap_or("status not reported")
            ));
        }
        if !self.lock_order_violations.is_empty() {
            let total: usize = self.lock_order_violations.iter().map(|(_, n)| n).sum();
            let shapes = self
                .lock_order_violations
                .iter()
                .map(|(s, n)| format!("{s} x{n}"))
                .collect::<Vec<_>>()
                .join("; ");
            return Err(format!(
                "lock-order violations in guest log: {total} marker(s) across {} shape(s): {shapes}",
                self.lock_order_violations.len()
            ));
        }
        if !self.m1_gate_violations.is_empty() {
            return Err(format!(
                "M1 gate violation(s): {}",
                self.m1_gate_violations.join("; ")
            ));
        }
        if !self.m2_gate_violations.is_empty() {
            return Err(format!(
                "M2 gate violation(s): {}",
                self.m2_gate_violations.join("; ")
            ));
        }
        if !self.m3_gate_violations.is_empty() {
            return Err(format!(
                "M3 gate violation(s): {}",
                self.m3_gate_violations.join("; ")
            ));
        }
        if self.reported_passed != self.pass_count() {
            return Err(format!(
                "reported/observed totals mismatch: reported passed={}, observed passed={}",
                self.reported_passed,
                self.pass_count()
            ));
        }
        let observed_failed = self.fail_count() + self.timeout_count();
        if self.reported_failed != observed_failed {
            return Err(format!(
                "reported/observed totals mismatch: reported failed={}, observed failed={}",
                self.reported_failed, observed_failed
            ));
        }
        // Honest skip accounting: a suite that skipped tests either reports a
        // total that reconciles with the markers, or the run fails. A suite
        // that claims zero skips while its markers carry [TEST:SKIP] is
        // presenting skipped coverage as exercised coverage.
        match self.reported_skipped {
            Some(k) if k != self.skip_count() => {
                return Err(format!(
                    "reported/observed totals mismatch: reported skipped={}, observed skipped={}",
                    k,
                    self.skip_count()
                ));
            }
            None if self.skip_count() > 0 => {
                return Err(format!(
                    "suite totals omit skipped: observed skipped={} but totals do not account for it",
                    self.skip_count()
                ));
            }
            _ => {}
        }
        Ok(())
    }

    /// Convenience aggregate used by `main` to set exit status.
    pub fn has_failures(&self) -> bool {
        self.validate().is_err()
    }

    pub fn pass_count(&self) -> usize {
        self.results
            .iter()
            .filter(|r| matches!(r, TestResult::Pass { .. }))
            .count()
    }

    pub fn fail_count(&self) -> usize {
        self.results
            .iter()
            .filter(|r| matches!(r, TestResult::Fail { .. }))
            .count()
    }

    pub fn timeout_count(&self) -> usize {
        self.results
            .iter()
            .filter(|r| matches!(r, TestResult::Timeout { .. }))
            .count()
    }

    pub fn skip_count(&self) -> usize {
        self.results
            .iter()
            .filter(|r| matches!(r, TestResult::Skipped { .. }))
            .count()
    }

    pub fn complete_count(&self) -> usize {
        self.results.len()
    }

    /// Returns a human-readable summary of incomplete tests.
    pub fn incomplete_tests(&self) -> Vec<&TestResult> {
        self.results
            .iter()
            .filter(|r| !matches!(r, TestResult::Pass { .. } | TestResult::Skipped { .. }))
            .collect()
    }

    /// The name a verdict was recorded under, whatever its outcome.
    fn result_name(result: &TestResult) -> &str {
        match result {
            TestResult::Pass { name, .. }
            | TestResult::Fail { name, .. }
            | TestResult::Timeout { name }
            | TestResult::Skipped { name, .. } => name,
        }
    }

    /// The observed verdicts split into the boot path's self-checks and the
    /// battery's own cases, or `None` when the seam between them was never
    /// printed.
    ///
    /// `shell::selftest` opens its tally at the number of windows the boot path
    /// already opened (`smp`, `apic` and the two `kbd` checks), so the suite's
    /// `passed=` total counts verdicts that are setup checks, not test cases.
    /// Which ones is not restated from the seed here — it is read off the order
    /// the guest printed them in, cut at the battery's first verdict
    /// ([`BATTERY_FIRST_CASE`]). A run whose log never reaches that seam has no
    /// split to report, and the artifact says so instead of printing zero.
    pub fn verdict_split(&self) -> Option<(&[TestResult], &[TestResult])> {
        let seam = self
            .results
            .iter()
            .position(|r| Self::result_name(r) == BATTERY_FIRST_CASE)?;
        Some((&self.results[..seam], &self.results[seam..]))
    }
}

/// Outcome of [`run_until`].
#[derive(Debug)]
pub(crate) enum RunOutcome {
    /// QEMU exited on its own (reaped).
    Exited { status: ExitStatus },
    /// The `stop_on` marker was observed; QEMU was terminated and reaped.
    MarkerMatch,
    /// The run ran out of budget; QEMU was terminated and reaped.
    ///
    /// Carries the diagnosis, because "timed out" alone says nothing about
    /// which test was running or whether the guest was silent or merely slow.
    Timeout { diagnosis: TimeoutDiagnosis },
}

impl RunOutcome {
    /// Human readable form of QEMU's exit, when it exited on its own.
    pub(crate) fn describe_exit(&self) -> Option<String> {
        match self {
            RunOutcome::Exited { status } => Some(describe_status(status)),
            _ => None,
        }
    }

    /// Whether QEMU ended on its own *and* reported a failed status.
    ///
    /// A harness-terminated run answers `false`, and that is not a claim of
    /// cleanliness: its process was killed by this harness, so its status was
    /// never examined and cannot be evidence either way. `qemu_exit` prints
    /// "terminated by harness" for exactly that case, and the artifact's
    /// `qemu_exit_unclean` line prints "not observed".
    pub(crate) fn is_unclean_exit(&self) -> bool {
        matches!(self, RunOutcome::Exited { status } if !status.success())
    }
}

fn describe_status(status: &ExitStatus) -> String {
    if let Some(code) = status.code() {
        format!("exit code {code}")
    } else {
        format!("signal {}", status.signal().unwrap_or(-1))
    }
}

/// Run QEMU (already launched as `vm`) until it exits naturally, the `stop_on`
/// marker appears in `log_path`, or the run runs out of budget.
///
/// Two clocks are kept, and either can end the run:
///
/// * a **total** deadline (`budget.total`), extended as tests are observed, so
///   a suite that turns out to be larger than declared is not failed for it;
/// * an **inactivity** deadline (`budget.inactivity`), reset by *any* new bytes
///   on the serial log, not only by new markers.
///
/// A guest that keeps printing — however slowly — keeps its budget; a guest
/// that goes silent for the whole inactivity window is killed and diagnosed
/// instead of being left to burn the entire total.
///
/// The log is read incrementally ([`LogTail`]) rather than being re-read in
/// full every 100ms, which is what makes "new bytes" cheap enough to use as
/// the liveness signal.
///
/// In every non-`Exited` case the VM's process group is terminated via
/// [`QemuProcess::terminate`] and the VM is reaped before returning. The
/// returned [`ProgressTracker`] carries the per-test durations and the state
/// the timeout diagnosis was built from.
pub(crate) fn run_until(
    vm: &mut QemuProcess,
    log_path: &Path,
    budget: &TimeoutBudget,
    stop_on: fn(&str) -> bool,
) -> Result<(RunOutcome, ProgressTracker), Box<dyn std::error::Error>> {
    let poll = Duration::from_millis(100);
    let started = Instant::now();
    let mut tracker = ProgressTracker::new();
    let mut tail = LogTail::new();
    let mut deadline_total = started + budget.total_for(tracker.tests_started());

    loop {
        if let Some(status) = vm.wait_timeout(poll)? {
            // QEMU is gone: drain the last writes before the log is read.
            if drain(&mut tail, log_path, &mut tracker, stop_on)
                || flush_pending(&mut tail, &mut tracker, stop_on)
            {
                return Ok((RunOutcome::MarkerMatch, tracker));
            }
            return Ok((RunOutcome::Exited { status }, tracker));
        }

        if drain(&mut tail, log_path, &mut tracker, stop_on) {
            vm.terminate()?;
            return Ok((RunOutcome::MarkerMatch, tracker));
        }

        // Each observed test buys its own allowance, so a suite bigger than
        // the declared size extends the backstop instead of being failed for
        // it. The deadline only ever moves further away.
        deadline_total = deadline_total.max(started + budget.total_for(tracker.tests_started()));

        let now = Instant::now();
        // The inactivity budget grows with the slowest test this suite has
        // already finished, so a host that is 5x slower is not failed for being
        // 5x slower.
        let inactivity = budget.inactivity_for(tracker.slowest_observed());
        if now.saturating_duration_since(tracker.last_progress_instant()) >= inactivity {
            vm.terminate()?;
            if flush_pending(&mut tail, &mut tracker, stop_on) {
                return Ok((RunOutcome::MarkerMatch, tracker));
            }
            // Report the budget that was actually in force, not the base one.
            let effective = TimeoutBudget {
                inactivity,
                ..*budget
            };
            let diagnosis = tracker.diagnose(TimeoutReason::Inactivity, &effective);
            return Ok((RunOutcome::Timeout { diagnosis }, tracker));
        }
        if now >= deadline_total {
            vm.terminate()?;
            if flush_pending(&mut tail, &mut tracker, stop_on) {
                return Ok((RunOutcome::MarkerMatch, tracker));
            }
            let diagnosis = tracker.diagnose(TimeoutReason::Total, budget);
            return Ok((RunOutcome::Timeout { diagnosis }, tracker));
        }
    }
}

/// Flush the log's trailing partial line and test it against `stop_on`.
///
/// The guest is gone by the time this is called, so a final line with no
/// newline is as complete as it will ever be. Whether it is *trustworthy* is a
/// separate question, answered by [`run::load_serial_log`]: a log that ends
/// mid-line is rejected outright. But the marker the guest was in the middle of
/// writing is still why the run ended, and honouring it keeps the verdict
/// specific — "the serial log is truncated" — instead of hiding the marker
/// behind an anonymous "timed out" whose budget was never the real problem.
fn flush_pending(
    tail: &mut LogTail,
    tracker: &mut ProgressTracker,
    stop_on: fn(&str) -> bool,
) -> bool {
    match tail.take_pending() {
        Some(line) => {
            tracker.note_line(&line);
            stop_on(&line)
        }
        None => false,
    }
}

/// Read everything appended to `log_path`, feed it to `tracker`, and report
/// whether the `stop_on` marker appeared.
///
/// Stops at the marker so the caller can stop the VM immediately rather than
/// waiting out the rest of the poll interval.
fn drain(
    tail: &mut LogTail,
    log_path: &Path,
    tracker: &mut ProgressTracker,
    stop_on: fn(&str) -> bool,
) -> bool {
    let poll = match tail.poll(log_path) {
        Ok(poll) => poll,
        Err(err) => {
            // A log that cannot be read is not a reason to kill a healthy
            // guest: the artifact check after the run reports it properly.
            eprintln!("[harness] could not read {}: {err}", log_path.display());
            return false;
        }
    };
    tracker.note_bytes(poll.bytes);

    let mut found = false;
    for line in &poll.lines {
        tracker.note_line(line);
        if stop_on(line) {
            found = true;
            break;
        }
    }
    found
}

/// Wait for the serial log to close and stabilize: poll its size twice 50ms
/// apart and return once two consecutive reads agree. This guarantees we never
/// parse a half-flushed log.
pub(crate) fn wait_for_log_close(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match fs::metadata(path) {
            Ok(m1) => {
                std::thread::sleep(Duration::from_millis(50));
                if let Ok(m2) = fs::metadata(path) {
                    if m1.len() == m2.len() {
                        return;
                    }
                }
            }
            Err(_) => {
                // File never existed or was already cleaned up.
                return;
            }
        }
        if Instant::now() > deadline {
            return;
        }
    }
}

/// Directory (under the project) where failed-run logs are preserved as
/// artifacts.
pub(crate) fn artifact_dir() -> PathBuf {
    crate::build::project_root()
        .join("artifacts")
        .join("baselines")
}

/// Preserve everything a run left behind: the serial log, its provenance
/// sidecar, and (for a run with a directory) the mutable state that produced
/// it.
///
/// Failed runs are always preserved. Passing `--keep-artifacts` also preserves
/// a passing run, which is how checkpoints get their recorded evidence.
fn preserve_artifact(
    log_path: &Path,
    label: &str,
    report: &TestReport,
    config: &QemuConfig,
    run: Option<&run::RunContext>,
) {
    let stamp = now_stamp();
    // Preserve the state first: its path is recorded in the sidecar, so the
    // two artifacts have to agree on one stamp.
    let state = run.and_then(|run| preserve_run_state(run, label, stamp));
    let metadata = artifact_metadata(label, report, config, run, state.as_deref());
    write_artifact_at(log_path, label, stamp, &metadata);
}

/// Per-run files too large to copy into `artifacts/`, with the reason.
const BULKY_ARTIFACTS: &[&str] = &["disk.img"];

/// Copy a failed run's mutable state next to its preserved log.
///
/// The run directory is kept where it is (`$TMPDIR/aios-harness/...`, reported
/// in the sidecar), but `$TMPDIR` is not collected by CI and is reclaimed by
/// the OS, so the state that makes a failure reproducible — the OVMF variable
/// store the guest mutated, the scratch disk, the exact QEMU argv, the pid —
/// is copied into the artifact directory too. Only `disk.img` is left behind
/// (tens of megabytes per failure); its preserved path is recorded instead.
fn preserve_run_state(run: &run::RunContext, label: &str, stamp: u128) -> Option<PathBuf> {
    let dest_dir = artifact_dir().join(format!("aios-{label}-{}-{stamp}.run", std::process::id()));
    preserve_run_state_into(run, &dest_dir)
}

/// Copy the state of `run` into `dest_dir`; see [`preserve_run_state`].
fn preserve_run_state_into(run: &run::RunContext, dest_dir: &Path) -> Option<PathBuf> {
    if let Err(e) = fs::create_dir_all(dest_dir) {
        eprintln!("warning: could not create {}: {e}", dest_dir.display());
        return None;
    }

    let entries = match fs::read_dir(run.dir()) {
        Ok(entries) => entries,
        Err(e) => {
            eprintln!("warning: could not list {}: {e}", run.dir().display());
            return None;
        }
    };

    for entry in entries.filter_map(|e| e.ok()) {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if BULKY_ARTIFACTS.contains(&name) {
            continue;
        }
        if path.is_dir() {
            continue;
        }
        if let Err(e) = fs::copy(&path, dest_dir.join(name)) {
            eprintln!("warning: could not preserve {}: {e}", path.display());
        }
    }

    eprintln!("Preserved run state: {}", dest_dir.display());
    Some(dest_dir.to_path_buf())
}

/// Nanosecond stamp used to name a run's artifacts.
fn now_stamp() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

/// Write `log_path` into the artifact directory as
/// `aios-<label>-<pid>-<stamp>.log`, with a `.log.meta` sidecar holding
/// `metadata`.
///
/// Returns the log path that was written. Failing to preserve is reported but
/// never fatal: the run's verdict is already decided, and losing the artifact
/// must not change it.
pub(crate) fn write_artifact(log_path: &Path, label: &str, metadata: &str) -> Option<PathBuf> {
    write_artifact_at(log_path, label, now_stamp(), metadata)
}

fn write_artifact_at(log_path: &Path, label: &str, stamp: u128, metadata: &str) -> Option<PathBuf> {
    let dest_dir = artifact_dir();
    if let Err(e) = fs::create_dir_all(&dest_dir) {
        eprintln!("warning: could not create {}: {e}", dest_dir.display());
        return None;
    }
    let base = dest_dir.join(format!("aios-{}-{}-{stamp}", label, std::process::id()));
    let dest = base.with_extension("log");

    if let Err(e) = fs::copy(log_path, &dest) {
        eprintln!("warning: could not preserve {}: {e}", log_path.display());
        return None;
    }
    eprintln!("Preserved log artifact: {}", dest.display());

    let meta_path = base.with_file_name(format!(
        "{}.log.meta",
        base.file_name().unwrap_or_default().to_string_lossy()
    ));
    match fs::write(&meta_path, metadata) {
        Ok(()) => eprintln!("Preserved run metadata: {}", meta_path.display()),
        Err(e) => eprintln!("warning: could not write {}: {e}", meta_path.display()),
    }

    Some(dest)
}

/// The provenance sidecar written next to every preserved serial log.
///
/// `run` is the run context the log came from, when there is one; its
/// directory and the per-file paths inside it are recorded so a preserved
/// failure still names the disk image and firmware variables that produced it.
pub(crate) fn artifact_metadata(
    label: &str,
    report: &TestReport,
    config: &QemuConfig,
    run: Option<&run::RunContext>,
    preserved_state: Option<&Path>,
) -> String {
    let git = report.git.clone().unwrap_or_default();
    let mut out = String::new();
    out.push_str("# AIOS harness run artifact\n");
    out.push_str(&format!("label={label}\n"));
    if let Some(run) = run {
        out.push_str(&format!("run_dir={}\n", run.dir().display()));
        // Everything a failure needs to be reproduced, whether or not it was
        // small enough to copy into the artifact directory.
        for (key, name) in [
            ("disk_image", "disk.img"),
            ("firmware_vars", "ovmf-vars.fd"),
            ("scratch_image", "scratch.img"),
        ] {
            let path = run.dir().join(name);
            let size = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            out.push_str(&format!("{key}={} ({size} bytes)\n", path.display()));
        }
    }
    if let Some(state) = preserved_state {
        out.push_str(&format!("preserved_state={}\n", state.display()));
    }
    out.push_str(&format!(
        "run_id={}\n",
        report.run_id.as_deref().unwrap_or("unknown")
    ));
    out.push_str(&format!(
        "serial_log_source={}\n",
        report
            .log_path
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "unknown".to_string())
    ));
    out.push_str(&format!(
        "qemu_exit={}\n",
        report
            .qemu_exit
            .as_deref()
            .unwrap_or("terminated by harness")
    ));
    out.push_str(&format!(
        "qemu_exit_unclean={}\n",
        // Three states, because two would be a lie: a retained log re-certified
        // by `log-verdict` carries no process evidence at all, and printing
        // `0` there would grade "cannot know" as "observed clean".
        match (&report.qemu_exit, report.qemu_exit_unclean) {
            (None, _) => "not observed",
            (Some(_), true) => "yes",
            (Some(_), false) => "no",
        }
    ));
    let budget = config.budget();
    out.push_str(&format!(
        "timeout_secs={}\ninactivity_secs={}\n",
        budget.total.as_secs(),
        budget.inactivity.as_secs()
    ));
    out.push_str(&format!(
        "timeout_pinned={}\n",
        if config.timeout_secs.is_some() { 1 } else { 0 }
    ));
    out.push_str(&format!(
        "cpus={}\nmemory_mb={}\nmachine={}\n",
        config.cpus, config.memory_mb, config.machine
    ));
    if let Some(diagnosis) = &report.timeout {
        out.push_str(&diagnosis.to_text());
    }
    if let Some(elapsed) = report.elapsed {
        out.push_str(&format!("run_elapsed_secs={:.3}\n", elapsed.as_secs_f64()));
    }
    if let Some(silence) = report.max_silence {
        out.push_str(&format!("max_silence_secs={:.3}\n", silence.as_secs_f64()));
    }
    if !report.timings.is_empty() {
        let summary = progress::summarize(&report.timings);
        out.push_str(&format!(
            "test_time_secs={:.3}\nslowest_test_secs={:.3}\n",
            summary.total.as_secs_f64(),
            summary.max.as_secs_f64()
        ));
        out.push_str(&format!(
            "slowest_tests={}\n",
            progress::slowest(&report.timings, 5)
                .iter()
                .map(|t| t.describe())
                .collect::<Vec<_>>()
                .join(",")
        ));
        out.push_str(&format!(
            "durations={}\n",
            report
                .timings
                .iter()
                .map(|t| t.describe())
                .collect::<Vec<_>>()
                .join(";")
        ));
    }
    out.push_str(&git.to_text());
    if report.firmware_stalled {
        out.push_str("firmware_stalled=1\n");
    }
    match report.validate() {
        Ok(()) => out.push_str("validation=PASS\n"),
        Err(reason) => out.push_str(&format!(
            "validation=FAIL\nvalidation_reason={}\n",
            reason.replace('\n', " ")
        )),
    }
    out.push_str(&format!(
        "summary={} passed, {} failed, {} skipped, {} timeout\n",
        report.pass_count(),
        report.fail_count(),
        report.skip_count(),
        report.timeout_count()
    ));
    match report.verdict_split() {
        Some((setup, cases)) => out.push_str(&format!(
            "verdict_split=setup_checks={} setup_names=[{}] battery_verdicts={} seam=observed\n",
            setup.len(),
            setup
                .iter()
                .map(TestReport::result_name)
                .collect::<Vec<_>>()
                .join(","),
            cases.len()
        )),
        None => out.push_str(
            "verdict_split=not established: no `boot` verdict was observed, so the suite \
             total's setup half cannot be separated from its case half\n",
        ),
    }
    out
}

/// Mark a run whose serial log ends mid-line as truncated, which is fatal.
///
/// Pure, so the rule is testable without a guest. The log was cut short while
/// the guest was writing it — the harness killed it, or QEMU died mid-flush —
/// so the last thing it said is not necessarily the last thing that happened.
/// A `[TEST:SUITE_COMPLETE]` line in a partial tail is exactly the case that
/// matters: the guest was killed *while reporting success*, and a report that
/// ends mid-line cannot be trusted to be the whole report.
///
/// This is deliberately not conditioned on the suite having completed. What
/// narrows it is [`run::open_console_tail`]: since `shell::selftest` returns
/// into `shell::run`, a healthy boot ends on the prompt, which is written
/// without a newline. Only that exact tail over a terminated report line is
/// excused; the flag itself arrives already decided.
pub(crate) fn apply_truncation(parsed: &mut TestReport, truncated: bool) {
    if truncated {
        parsed.truncated_log = true;
        parsed
            .fatal_error
            .get_or_insert_with(|| "serial log is truncated (partial final line)".to_string());
    }
}

/// Run the test suite.
///
/// Each invocation gets its own [`RunEnv`] (unique run directory, isolated disk,
/// OVMF variables, scratch disk, and serial log). QEMU is launched in its own
/// process group and terminated/reaped explicitly. The serial log is waited for
/// closure and stabilization, then *validated* before it is parsed. A successful
/// result requires all conditions enumerated in [`TestReport::validate`].
pub fn run_tests(
    config: &QemuConfig,
    filter: Option<&str>,
    keep_artifacts: bool,
) -> Result<TestReport, Box<dyn std::error::Error>> {
    run_tests_from(config, filter, keep_artifacts, None)
}

/// [`run_tests`] booting from an explicit source image instead of the pristine
/// `target/disk.img`.
///
/// This is the two-boot verifier door (Checkpoint 4): `source_disk` is a
/// harness-certified preserved shelf image (`[`crate::twoboot::verify_source`]`
/// must have accepted it before the call), never the pristine build output and
/// never a physical device. The run then boots byte-identical preserved bytes.
pub fn run_tests_from(
    config: &QemuConfig,
    filter: Option<&str>,
    keep_artifacts: bool,
    source_disk: Option<&Path>,
) -> Result<TestReport, Box<dyn std::error::Error>> {
    let mut run_env = match source_disk {
        Some(source) => RunEnv::prepare_from(config, source)?,
        None => RunEnv::prepare(config)?,
    };
    if keep_artifacts {
        run_env.keep_artifacts();
    }

    let mut cfg = config.clone();
    cfg.serial_log = Some(run_env.serial_log.clone());
    let budget = cfg.budget();
    let log_path = run_env.serial_log.clone();

    let mut report = TestReport {
        run_id: Some(run_env.run.id().to_string()),
        git: Some(run_env.run.git()),
        log_path: Some(log_path.clone()),
        ..Default::default()
    };

    println!("Run id: {}", run_env.run.id());
    println!("Artifacts: {}", run_env.run.dir().display());
    println!("Provenance: {}", run_env.run.git().describe());
    println!("Budget: {}", budget.describe());

    let mut vm = match qemu::launch_qemu(&cfg, &run_env) {
        Ok(vm) => vm,
        Err(e) => {
            report.fatal_error = if qemu::is_qemu_missing_err(&*e) {
                Some(format!("QEMU not available: {e}"))
            } else {
                Some(format!("QEMU launch failed: {e}"))
            };
            if report.has_failures() {
                preserve_artifact(
                    &log_path,
                    "launch-failed",
                    &report,
                    &cfg,
                    Some(&run_env.run),
                );
            }
            return Ok(report);
        }
    };

    let (outcome, tracker) =
        run_until(&mut vm, &log_path, &budget, protocol::suite_complete_marker)?;

    // `run_until` reaps the VM unless it exited naturally; finish the job
    // either way so nothing can outlive this call.
    if let Err(e) = vm.terminate() {
        report
            .fatal_error
            .get_or_insert_with(|| format!("failed to terminate QEMU: {e}"));
    }

    // The VM has been reaped; stabilize the log before reading it.
    wait_for_log_close(&log_path);
    report.qemu_exit = outcome.describe_exit();
    report.qemu_exit_unclean = outcome.is_unclean_exit();
    report.elapsed = Some(tracker.elapsed());
    report.max_silence = Some(tracker.max_silence());
    report.timings = tracker.into_timings();

    if let RunOutcome::Timeout { diagnosis } = &outcome {
        report.timeout = Some(diagnosis.clone());
        // Say *where* the guest stopped, not merely that it was killed: the
        // test in flight, the last marker, the silence and the elapsed time.
        eprintln!("[harness] run killed: {}", diagnosis.describe());
        if report.fatal_error.is_none() {
            report.fatal_error = Some(format!("QEMU timed out: {}", diagnosis.describe()));
        }
    }

    // The log must belong to *this* run before a single marker is trusted.
    match run::load_serial_log(&run_env.run) {
        Ok(log) => {
            let mut parsed = parse_serial_log_text(&log.text, filter);
            apply_truncation(&mut parsed, log.truncated);
            if report.fatal_error.is_none() {
                report.fatal_error = parsed.fatal_error;
            }

            // OVMF parked at the boot manager means the kernel never ran: say
            // so instead of reporting an anonymous timeout.
            if protocol::firmware_stall_line(&log.text) {
                report.firmware_stalled = true;
                eprintln!("{}", protocol::FIRMWARE_STALL_HINT);
                report.fatal_error.get_or_insert_with(|| {
                    "OVMF stalled at the boot manager: no bootable device was loaded".to_string()
                });
            }

            report.boot_ok = parsed.boot_ok;
            report.suite_complete = parsed.suite_complete;
            report.reported_passed = parsed.reported_passed;
            report.reported_failed = parsed.reported_failed;
            report.reported_skipped = parsed.reported_skipped;
            report.truncated_log = parsed.truncated_log;
            report.results = parsed.results;
            // `validate` and the census above read these two off `report`, and
            // only the parser fills them in. Omitting them here left every live
            // leg printing "0 unexpected" and passing with thousands of inversion
            // markers in the log, while `log-verdict` — which parses straight into
            // a report instead of folding one into it — reported them. Any field
            // `validate` consults has to be folded, not just counted.
            report.lock_order_violations = parsed.lock_order_violations;
            report.lock_order_probe = parsed.lock_order_probe;
            report.m1_metrics = parsed.m1_metrics;
            report.m1_gate_violations = parsed.m1_gate_violations;
            report.m2_metrics = parsed.m2_metrics;
            report.m2_gate_violations = parsed.m2_gate_violations;
            report.m3_metrics = parsed.m3_metrics;
            report.m3_gate_violations = parsed.m3_gate_violations;
            report.m3_profile = parsed.m3_profile;
            report.m3_envelope_error = parsed.m3_envelope_error;
        }
        Err(problem) => {
            report
                .fatal_error
                .get_or_insert_with(|| format!("serial log unusable: {problem}"));
        }
    }

    // Step 6 (Checkpoint 3): fold the reproducibility evidence — toolchain,
    // firmware, artifact hashes, exact QEMU argv, elapsed time and per-test
    // verdicts — into the run manifest before anything is preserved.
    let extras = build_manifest_extras(&report, &cfg, &budget, &vm, &run_env.disk_img);
    if let Err(e) = run_env.run.finalize(&extras) {
        eprintln!("[harness] warning: could not finalize run manifest: {e}");
    }

    if report.has_failures() {
        preserve_artifact(&log_path, "failed", &report, &cfg, Some(&run_env.run));
        preserve_run_dir(&mut run_env);
    } else if keep_artifacts {
        preserve_artifact(&log_path, "passed", &report, &cfg, Some(&run_env.run));
    }

    Ok(report)
}

/// Collect the reproducibility evidence a finished run must record
/// (Checkpoint 3 acceptance: manifest schema plus parser test).
///
/// Every field is best-effort and optional: missing pieces (no sidecar, no OVMF
/// firmware) simply leave the manifest less complete — a run that already
/// passed is not failed for an unavailable optional record.
fn build_manifest_extras(
    report: &TestReport,
    cfg: &QemuConfig,
    budget: &TimeoutBudget,
    vm: &QemuProcess,
    executed_disk: &Path,
) -> run::ManifestExtras {
    let budget_total_secs = Some(budget.total.as_secs());
    let budget_inactivity_secs = Some(budget.inactivity.as_secs());

    let qemu_argv = if vm.argv.is_empty() {
        None
    } else {
        Some(
            vm.argv
                .iter()
                .map(|arg| {
                    if arg.contains(' ') {
                        format!("'{arg}'")
                    } else {
                        arg.clone()
                    }
                })
                .collect::<Vec<_>>()
                .join(" "),
        )
    };

    // Firmware identity: the exact bytes OVMF executed.
    let (ovmf_dir, ovmf_code_sha256, ovmf_vars_sha256) = match qemu::find_ovmf_dir() {
        Ok(dir) => {
            let code = dir.join("code.fd");
            let vars = dir.join("vars.fd");
            (
                Some(dir.display().to_string()),
                crate::provenance::sha256_file(&code).ok(),
                crate::provenance::sha256_file(&vars).ok(),
            )
        }
        Err(_) => (None, None, None),
    };

    // Artifact hashes and toolchain. The disk hash is recomputed from the exact
    // bytes this run booted (`run_env.disk_img`); for a pristine run those are
    // byte-identical to the sidecar's `disk_image_sha256`, and the toolchain /
    // kernel / source lines come straight from the certified sidecar the build
    // wrote (the same record `verify_boot_disk` checked before this run would
    // boot).
    let root = crate::build::project_root();
    let paths = crate::provenance::ArtifactPaths::resolve(&root);
    let sidecar = &paths.disk_provenance;
    let sidecar = fs::read_to_string(sidecar)
        .map(|text| crate::provenance::parse_build_provenance(&text))
        .unwrap_or_default();
    let field = |key: &str| sidecar.get(key).filter(|v| !v.is_empty()).cloned();

    let mut verdict_pairs: Vec<String> = report
        .results
        .iter()
        .map(|r| {
            let (name, verdict) = match r {
                TestResult::Pass { name, .. } => (name.as_str(), "PASS"),
                TestResult::Fail { name, .. } => (name.as_str(), "FAIL"),
                TestResult::Timeout { name } => (name.as_str(), "TIMEOUT"),
                TestResult::Skipped { name, .. } => (name.as_str(), "SKIP"),
            };
            format!("{name}={verdict}")
        })
        .collect();
    verdict_pairs.sort();
    let verdicts = if verdict_pairs.is_empty() {
        None
    } else {
        Some(verdict_pairs.join(";"))
    };

    run::ManifestExtras {
        qemu_bin: Some(vm.qemu_bin.display().to_string()),
        qemu_argv,
        machine: Some(cfg.machine.clone()),
        cpus: Some(cfg.cpus),
        memory_mb: Some(cfg.memory_mb),
        budget_total_secs,
        budget_inactivity_secs,
        ovmf_dir,
        ovmf_code_sha256,
        ovmf_vars_sha256,
        disk_image_sha256: crate::provenance::sha256_file(executed_disk).ok(),
        kernel_efi_sha256: field("kernel_efi_sha256"),
        source_digest: field("source_digest"),
        kernel_route: field("kernel_route"),
        rustc: field("rustc"),
        cargo: field("cargo"),
        run_elapsed_secs: report.elapsed.map(|elapsed| elapsed.as_secs_f64()),
        verdicts,
        totals: Some(format!(
            "pass:{},fail:{},skip:{},timeout:{}",
            report.pass_count(),
            report.fail_count(),
            report.skip_count(),
            report.timeout_count()
        )),
    }
}

/// Keep the run directory of a failed run so its disk/vars/scratch state can be
/// inspected too, not just the serial log.
fn preserve_run_dir(run_env: &mut RunEnv) {
    run_env.keep_artifacts();
    eprintln!("Preserved run directory: {}", run_env.run.dir().display());
    let _ = run_env
        .run
        .record("validation.txt", &format!("{:?}\n", run_env.run.manifest()));
}

/// Close one test's window against a terminal marker, naming any contradiction
/// between the outcome and the start tracking.
///
/// Three defects hide in a marker stream that otherwise totals correctly:
///
///   * an **orphan** outcome -- `PASS`/`FAIL`/`SKIP` for a name that never
///     emitted `[TEST:BEGIN]`, so nothing bounded when it started or whether it
///     ran at all;
///   * a **conflicting** outcome -- a second terminal marker for a name whose
///     first one already landed, e.g. `PASS` then `FAIL` for the same test;
///   * an outcome arriving while the name is known but no window is open.
///
/// Each gets its own message because they mean different things about the run:
/// an orphan says the kernel reported work it did not start, a conflict says
/// the same test claimed two outcomes, and the third says the stream itself is
/// inconsistent.
///
/// `filter` is why this cannot be a plain "was it open?" test: the parser
/// deliberately drops non-matching `[TEST:BEGIN]` lines before `active`, while
/// still counting every emitted result so the run reconciles against the
/// kernel's own suite-complete totals. For an excluded name the absence of an
/// open window therefore proves nothing, and calling it an orphan would turn
/// every filtered run red on the cases it filtered out.
fn close_window(
    outcome: &'static str,
    name: &str,
    filter: Option<&str>,
    seen_names: &HashSet<String>,
    closed: &mut HashMap<String, &'static str>,
    active: &mut Vec<String>,
) -> Result<(), String> {
    if !filter.is_none_or(|f| name.contains(f)) {
        return Ok(());
    }
    if let Some(first) = closed.get(name) {
        return Err(format!(
            "[TEST:{outcome}] {name} contradicts its first terminal marker [TEST:{first}]"
        ));
    }
    if !seen_names.contains(name) {
        return Err(format!(
            "[TEST:{outcome}] {name} has no [TEST:BEGIN] window (orphan outcome)"
        ));
    }
    if let Some(idx) = active.iter().position(|n| n == name) {
        active.remove(idx);
        closed.insert(name.to_string(), outcome);
        return Ok(());
    }
    // The name began and its window is gone without a terminal marker having
    // closed it. Only an inconsistent stream can do that, so say what was seen
    // rather than pretending the window was open.
    Err(format!(
        "[TEST:{outcome}] {name} is known from [TEST:BEGIN] but has no open window"
    ))
}

/// Does a pass marker's own details field disprove it?
///
/// `arch/x86_64/smp.rs` prints its stage-3 acceptance banner as
/// `[TEST:PASS] smp cpus=N verdict=<0|1>`: the verdict it computed is carried
/// in the details, and the line is emitted with `verdict=0` when the per-CPU
/// state, AP parking or exactly-once init checks failed. The kernel's own
/// suite tally counts that as a pass, so the totals still reconcile and the
/// only trace of the failure is this field. Reading it here is what keeps a
/// plausible total from carrying a contradicted outcome through the gate.
fn pass_contradicted_by_details(name: &str, details: &Option<String>) -> Option<String> {
    let details = details.as_deref()?;
    if name == "smp" && details.contains("verdict=0") {
        return Some(format!(
            "[TEST:PASS] smp reports verdict=0: the marker says pass and its own \
             details say the stage-3 checks failed ({details})"
        ));
    }
    None
}

fn is_m1_gate_required_test(name: &str) -> bool {
    matches!(
        name,
        "m1.rt_control_under_ai_load" | "m1.shared_core_rt_preemption"
    )
}

fn is_m1_gate_tracked_test(name: &str) -> bool {
    is_m1_gate_required_test(name) || name == "m1.rogue_ai_write_contained"
}

fn is_m2_gate_test(name: &str) -> bool {
    name == "m2.gguf_inference_under_rt_load"
}

/// Any guest test named `m3.*` is part of the M3 gate. The battery can add
/// auxiliary cases (bench, soak) without a tooling change; the four tests the
/// gate *requires* are pinned in [`protocol::M3_REQUIRED_TESTS`]. The two
/// landed auxiliary bench names are collected too: `syscall.wake_no_waiter`
/// (the `bus.latency_bench` line in `user/bus_pub`) and `sched_lock_stats`
/// (the kernel sync diagnostic) — `--hw` grades their fields.
fn is_m3_gate_test(name: &str) -> bool {
    name.starts_with("m3.") || name == "syscall.wake_no_waiter" || name == "sched_lock_stats"
}

/// The M3 gate's outcome: PASS, or SKIP with the reason the evidence is not
/// present. A missing test is never reported as PASS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum M3Verdict {
    Pass,
    Skip(String),
}

/// Apply the M3 gate to a parsed run or capture.
///
/// `hw` selects the full Tier 3A gate: it applies the budgets and demands the
/// wake/lock/throughput/RT/soak evidence a physical capture must carry. With
/// `hw`, the §3A 10-minute soak is required even when `soak_minutes` is `None`;
/// `Some(N)` may ask for more, never less. Without `hw`, `soak_minutes` is
/// `Some(N)` only when the caller asked a *capture* to prove an N-minute soak;
/// the QEMU soak is a separate host-side check and passes `None`.
///
/// Missing evidence is `Ok(Skip)` — never `Ok(Pass)`. Present evidence that
/// contradicts an invariant is `Err`: a broken record must not be excused by
/// the tests that have not landed yet.
pub fn evaluate_m3_gate(
    report: &TestReport,
    hw: bool,
    soak_minutes: Option<u64>,
) -> Result<M3Verdict, String> {
    report.validate()?;
    if let Some(reason) = &report.m3_envelope_error {
        return Err(format!("M3 capture: {reason}"));
    }
    // Recheck the final report, including reports assembled by a caller.
    // Do not accept a matching name without its one completed test window.
    let mut owners = HashSet::new();
    for metrics in &report.m3_metrics {
        let name = metrics.test_name.as_str();
        let missing = metrics.missing_required_fields();
        if !missing.is_empty() || !owners.insert(name) {
            return Err(format!("{name}: duplicate or incomplete M3 record: {missing:?}"));
        }
        let passes = report.results.iter().filter(|case| {
            matches!(case, TestResult::Pass { name: n, .. } if n == name)
        }).count();
        if passes != 1 {
            return Err(format!("{name}: expected one PASS, got {passes}"));
        }
    }
    if report.m3_metrics.is_empty() {
        return Ok(M3Verdict::Skip(
            "no m3: markers in this run — the M3-1..M3-6 guest tests are not on this tree, \
             so the M3 gate cannot pass"
                .to_string(),
        ));
    }

    for metrics in &report.m3_metrics {
        if hw {
            metrics.check_hw_thresholds()?;
        } else {
            metrics.check_thresholds()?;
        }
    }

    // `--hw` is the full Tier 3A gate: MILESTONE_3.md §3A requires a >= 10
    // minute soak, so a hardware capture without that evidence is a SKIP, not
    // a pass. `--soak N` may ask for a longer capture; it can never shorten
    // the hardware minimum. A capture-only `--soak N` (no `--hw`) keeps the
    // caller's exact N, because it is a CI/regression check, not a hardware
    // acceptance run.
    let required_soak = if hw {
        Some(
            soak_minutes
                .unwrap_or(protocol::M3_MIN_SOAK_MINUTES)
                .max(protocol::M3_MIN_SOAK_MINUTES),
        )
    } else {
        soak_minutes
    };
    if let Some(minutes) = required_soak {
        let longest = report
            .m3_metrics
            .iter()
            .filter_map(|m| m.soak_minutes)
            .max();
        match longest {
            Some(longest) if longest < minutes => {
                return Err(format!(
                    "soak evidence covers {longest} minute(s), below the requested {minutes}"
                ));
            }
            None => {
                return Ok(M3Verdict::Skip(format!(
                    "capture has no `soak_minutes=` M3 record, so the requested {minutes} \
                     minute(s) of soak is not evidenced"
                )));
            }
            _ => {}
        }
    }

    if hw {
        let mut missing = Vec::new();
        if !report.m3_metrics.iter().any(|m| m.wake_mean_ns.is_some()) {
            missing.push("wake_mean_ns (M3-1 bench)");
        }
        if !report.m3_metrics.iter().any(|m| m.lock_p50_ns.is_some()) {
            missing.push("lock_p50_ns (M3-2 bench)");
        }
        if !report.m3_metrics.iter().any(|m| m.lock_max_ns.is_some()) {
            missing.push("lock_max_ns (M3-2 outlier)");
        }
        if !report.m3_metrics.iter().any(|m| m.tok_s_x100.is_some()) {
            missing.push("tok_s_x100 (M3-5 real-model throughput)");
        }
        let has_m3_rt = report
            .m3_metrics
            .iter()
            .any(|m| m.rt_p99_ns.is_some() && m.rt_max_ns.is_some());
        if report.m1_metrics.is_empty() && !has_m3_rt {
            missing.push("RT jitter (m1: telemetry or m3: rt_p99_ns/rt_max_ns)");
        }
        // The longest soak record must carry the §3A containment counters.
        // `check_hw_thresholds` has already rejected any present counter that
        // contradicts its invariant; this rejects a record that omits them.
        if let Some(soak) = report
            .m3_metrics
            .iter()
            .filter(|m| m.soak_minutes.is_some())
            .max_by_key(|m| m.soak_minutes)
        {
            for (field, present) in [
                ("leaks", soak.leaks.is_some()),
                ("torn", soak.torn.is_some()),
                ("quota_ok", soak.quota_ok.is_some()),
                ("fpu_ok", soak.fpu_ok.is_some()),
            ] {
                if !present {
                    missing.push(field);
                }
            }
        }
        for metrics in &report.m1_metrics {
            metrics
                .check_hw_thresholds(protocol::M1_HW_MAX_P99_NS, protocol::M1_HW_MAX_JITTER_NS)?;
        }
        if !missing.is_empty() {
            return Ok(M3Verdict::Skip(format!(
                "hardware capture is missing required M3 evidence: {}",
                missing.join(", ")
            )));
        }
    }

    let missing: Vec<&str> = protocol::M3_REQUIRED_TESTS
        .iter()
        .copied()
        .filter(|required| !report.m3_metrics.iter().any(|m| m.test_name == *required))
        .collect();
    if !missing.is_empty() {
        return Ok(M3Verdict::Skip(format!(
            "missing required M3 test record(s): {} (a skip is not a pass)",
            missing.join(", ")
        )));
    }

    for case in &report.results {
        if let TestResult::Skipped { name, .. } = case {
            if protocol::M3_REQUIRED_TESTS.contains(&name.as_str()) {
                return Err(format!("{name}: required case skipped"));
            }
        }
    }
    let expected = if hw {
        protocol::M3Profile::Hardware
    } else {
        protocol::M3Profile::Virtual
    };
    match report.m3_profile {
        None => Ok(M3Verdict::Skip("missing [M3:PROFILE] v=1 capture identity".into())),
        Some(actual) if actual != expected => Err(format!("M3 profile {actual:?}, expected {expected:?}")),
        Some(_) => Ok(M3Verdict::Pass),
    }
}

#[derive(Default)]
struct M1StagedStats {
    rt: Option<protocol::M1RtStats>,
    ai_inferences: Option<u64>,
    combined: Option<protocol::M1GateMetrics>,
}

impl M1StagedStats {
    fn clear(&mut self) {
        self.rt = None;
        self.ai_inferences = None;
        self.combined = None;
    }

    fn take_metrics(&mut self, test_name: &str) -> Option<protocol::M1GateMetrics> {
        if let Some(mut m) = self.combined.take() {
            m.test_name = test_name.to_string();
            self.rt = None;
            self.ai_inferences = None;
            return Some(m);
        }
        if let (Some(rt), Some(ai)) = (self.rt.clone(), self.ai_inferences) {
            self.rt = None;
            self.ai_inferences = None;
            return Some(protocol::M1GateMetrics::from_parts(test_name, rt, ai));
        }
        None
    }

    fn pending(&self) -> bool {
        self.rt.is_some() || self.ai_inferences.is_some() || self.combined.is_some()
    }

    /// A second or damaged record must not let a later good summary hide it.
    fn observe_line(&mut self, line: &str, errors: &mut Vec<String>) -> bool {
        let Some((_, body)) = line.split_once("m1: ") else {
            return false;
        };
        let body = body.trim();
        if matches!(body, "rt_ctrl mode=standalone" | "rt_ctrl mode=coexist") {
            return false;
        }
        let valid = if body.starts_with("jitter_ns ") {
            !self.pending() && protocol::parse_m1_combined_summary(line)
                .is_some_and(|m| self.combined.replace(m).is_none())
        } else if body.starts_with("rt_ctrl ") {
            self.combined.is_none() && self.rt.is_none() && protocol::parse_m1_rt_stats(line)
                .is_some_and(|rt| self.rt.replace(rt).is_none())
        } else if body.starts_with("ai_inferences=") {
            self.combined.is_none() && self.ai_inferences.is_none()
                && body.split_whitespace().count() == 1 && protocol::parse_m1_ai_inferences(line)
                    .is_some_and(|n| self.ai_inferences.replace(n).is_none())
        } else {
            return false;
        };
        if !valid {
            errors.push("malformed, mixed or duplicate M1 telemetry".to_string());
        }
        valid
    }
}

/// Parse serial log *text* into a report.
///
/// Kept separate from file I/O so the parser is fully testable on the host
/// without QEMU and without touching the filesystem. This is the single parsing
/// implementation: [`parse_serial_log`] and [`run_tests`] both go through it.
pub fn parse_serial_log_text(contents: &str, filter: Option<&str>) -> TestReport {
    let mut report = TestReport::default();
    let mut active: Vec<String> = Vec::new();
    let mut seen_names: HashSet<String> = HashSet::new();
    let mut closed: HashMap<String, &'static str> = HashMap::new();
    let mut suite_complete_seen = 0usize;
    let mut filter_matched = false;
    let mut open_any_test: Option<String> = None;
    let mut open_m1_test: Option<String> = None;
    let mut window_m1 = M1StagedStats::default();
    let mut standalone_m1 = M1StagedStats::default();
    let mut open_m2_test: Option<String> = None;
    let mut window_m2: Option<protocol::M2GateMetrics> = None;
    match protocol::m3_envelope(contents) {
        Ok(profile) => report.m3_profile = profile,
        Err(reason) => report.m3_envelope_error = Some(reason),
    }
    if report.m3_profile.is_some() && crate::run::serial_log_is_truncated(contents.as_bytes()) {
        report.m3_envelope_error = Some("truncated M3 capture".into());
    }
    let mut open_m3_test: Option<String> = None;
    let mut window_m3: Option<protocol::M3GateMetrics> = None;

    // A kernel that prints raw memory (a fault dump, or a test that echoes a
    // user buffer) emits bytes that are not valid UTF-8, and `lines()` fails on
    // those. Split on newlines and decode lossily so one bad byte cannot abort
    // the whole parse and hide every other result.
    for raw in contents.split('\n') {
        let line = raw.to_string();

        // Boot success.
        if protocol::boot_success_marker(&line) {
            report.boot_ok = true;
        }

        // Suite-complete marker (must appear at most once, with totals).
        if protocol::suite_complete_marker(&line) {
            report.suite_complete = true;
            suite_complete_seen += 1;
            if suite_complete_seen > 1 {
                report.fatal_error =
                    Some(format!("duplicate suite-complete marker: {}", line.trim()));
            }
            match protocol::parse_suite_complete(&line) {
                Some(info) => {
                    report.reported_passed = info.passed;
                    report.reported_failed = info.failed;
                    report.reported_skipped = info.skipped;
                }
                None => {
                    // Malformed totals must never degrade to "0 passed".
                    report.fatal_error =
                        Some(format!("malformed suite-complete totals: {}", line.trim()));
                }
            }
            // The suite-complete line carries no individual test result.
            continue;
        }

        // Fatal kernel condition (panic, double/triple fault, ...).
        if protocol::fatal_kernel_line(&line) {
            report
                .fatal_error
                .get_or_insert_with(|| line.trim().to_string());
            for name in active.drain(..) {
                report.results.push(TestResult::Fail {
                    name,
                    reason: format!("killed by fatal: {}", line.trim()),
                });
            }
            break;
        }

        // Lock-order markers. They carry no test result, so the line is
        // consumed here and the tally decides later, in `validate`.
        if let Some(shape) = protocol::lock_order_shape(&line) {
            if shape == protocol::LOCK_ORDER_PROBE {
                report.lock_order_probe += 1;
            } else if let Some((_, n)) = report
                .lock_order_violations
                .iter_mut()
                .find(|(s, _)| *s == shape)
            {
                *n += 1;
            } else {
                report.lock_order_violations.push((shape, 1));
            }
            continue;
        }

        // Individual test markers.
        if let Some(marker) = protocol::parse_test_marker(&line) {
            if standalone_m1.pending() {
                report.m1_gate_violations.push("M1 telemetry crossed a test boundary".to_string());
                standalone_m1.clear();
            }
            match marker {
                TestMarker::Begin { name } => {
                    if !seen_names.insert(name.clone()) {
                        report
                            .fatal_error
                            .get_or_insert_with(|| format!("duplicate test name detected: {name}"));
                    }
                    open_any_test = Some(name.clone());
                    if is_m1_gate_tracked_test(&name) {
                        open_m1_test = Some(name.clone());
                        window_m1.clear();
                    }
                    if is_m2_gate_test(&name) {
                        open_m2_test = Some(name.clone());
                        window_m2 = None;
                    }
                    if is_m3_gate_test(&name) {
                        open_m3_test = Some(name.clone());
                        window_m3 = None;
                    }
                    if let Some(f) = filter {
                        if !name.contains(f) {
                            continue;
                        }
                        filter_matched = true;
                    }
                    // Only tracked tests can be reported as unfinished, but
                    // every emitted result still counts, so a filtered run
                    // still reconciles against the kernel's own totals.
                    active.push(name);
                }
                TestMarker::Pass { name, details } => {
                    if let Err(reason) =
                        close_window("PASS", &name, filter, &seen_names, &mut closed, &mut active)
                    {
                        report.fatal_error.get_or_insert(reason);
                    }
                    if let Some(reason) = pass_contradicted_by_details(&name, &details) {
                        report.fatal_error.get_or_insert(reason);
                    }
                    if open_m1_test.as_deref() == Some(name.as_str()) {
                        if let Some(metrics) = window_m1.take_metrics(&name) {
                            if let Err(violation) = metrics.check_thresholds() {
                                report.m1_gate_violations.push(violation);
                            }
                            report.m1_metrics.push(metrics);
                        } else if is_m1_gate_required_test(&name) {
                            report.m1_gate_violations.push(format!(
                                "{name}: PASS without required M1 jitter/supervisor stats"
                            ));
                        }
                        open_m1_test = None;
                        window_m1.clear();
                    }
                    if open_m2_test.as_deref() == Some(name.as_str()) {
                        if let Some(mut metrics) = window_m2.take() {
                            metrics.test_name = name.clone();
                            if let Err(violation) = metrics.check_thresholds() {
                                report.m2_gate_violations.push(violation);
                            }
                            report.m2_metrics.push(metrics);
                        } else {
                            report
                                .m2_gate_violations
                                .push(format!("{name}: PASS without required M2 stats marker"));
                        }
                        open_m2_test = None;
                    }
                    if open_m3_test.as_deref() == Some(name.as_str()) {
                        if let Some(mut metrics) = window_m3.take() {
                            metrics.test_name = name.clone();
                            let missing = metrics.missing_required_fields();
                            if !missing.is_empty() {
                                report.m3_gate_violations.push(format!(
                                    "{name}: M3 stats marker is missing {}",
                                    missing.join(", ")
                                ));
                            }
                            if let Err(violation) = metrics.check_thresholds() {
                                report.m3_gate_violations.push(violation);
                            }
                            report.m3_metrics.push(metrics);
                        } else if protocol::M3_REQUIRED_TESTS.contains(&name.as_str()) {
                            report
                                .m3_gate_violations
                                .push(format!("{name}: PASS without required M3 stats marker"));
                        }
                        open_m3_test = None;
                    }
                    if open_any_test.as_deref() == Some(name.as_str()) {
                        open_any_test = None;
                    }
                    // Counted even when it was rejected above: the report says
                    // what the guest emitted, and `fatal_error` is why that
                    // emission cannot pass.
                    report.results.push(TestResult::Pass { name, details });
                }
                TestMarker::Fail { name, reason } => {
                    if let Err(why) =
                        close_window("FAIL", &name, filter, &seen_names, &mut closed, &mut active)
                    {
                        report.fatal_error.get_or_insert(why);
                    }
                    if open_m1_test.as_deref() == Some(name.as_str()) {
                        open_m1_test = None;
                        window_m1.clear();
                    }
                    if open_m2_test.as_deref() == Some(name.as_str()) {
                        open_m2_test = None;
                        window_m2 = None;
                    }
                    if open_m3_test.as_deref() == Some(name.as_str()) {
                        open_m3_test = None;
                        window_m3 = None;
                    }
                    if open_any_test.as_deref() == Some(name.as_str()) {
                        open_any_test = None;
                    }
                    report.results.push(TestResult::Fail { name, reason });
                }
                TestMarker::Skipped { name, reason } => {
                    // A skip is still a claim about a test, so it has to open a
                    // window like any other outcome. Every skip site in the
                    // kernel emits BEGIN first (ipctest.rs, multicore_test.rs,
                    // arch/x86_64/smp.rs), so this refuses only a marker stream
                    // that reports work nobody started.
                    if let Err(why) =
                        close_window("SKIP", &name, filter, &seen_names, &mut closed, &mut active)
                    {
                        report.fatal_error.get_or_insert(why);
                    }
                    if open_m1_test.as_deref() == Some(name.as_str()) {
                        open_m1_test = None;
                        window_m1.clear();
                    }
                    if open_m2_test.as_deref() == Some(name.as_str()) {
                        open_m2_test = None;
                        window_m2 = None;
                    }
                    if open_m3_test.as_deref() == Some(name.as_str()) {
                        open_m3_test = None;
                        window_m3 = None;
                    }
                    if open_any_test.as_deref() == Some(name.as_str()) {
                        open_any_test = None;
                    }
                    report.results.push(TestResult::Skipped { name, reason });
                }
            }
            continue;
        }

        // M1 telemetry lines: collect inside tracked `m1.*` gate tests, or
        // outside any test window for standalone bare-metal serial captures.
        if open_m1_test.is_some() {
            window_m1.observe_line(&line, &mut report.m1_gate_violations);
        } else if open_any_test.is_none()
            && standalone_m1.observe_line(&line, &mut report.m1_gate_violations)
        {
            if let Some(metrics) = standalone_m1.take_metrics("m1.bare_metal") {
                if let Err(violation) = metrics.check_thresholds() {
                    report.m1_gate_violations.push(violation);
                }
                report.m1_metrics.push(metrics);
            }
        }

        // M2 structured marker: only accepted inside the gate test window so a
        // stale or forged line cannot satisfy the M2 gate from another test.
        if open_m2_test.is_some() {
            if let Some(metrics) = protocol::parse_m2_summary(&line) {
                window_m2 = Some(metrics);
                continue;
            }
        }

        // M3 structured marker: windowed the same way. One `m3:` line per test
        // is the contract; a second one is rejected rather than overwriting
        // the first, so a bad record cannot be hidden by a later good one.
        if open_m3_test.is_some() {
            if let Some(metrics) = protocol::parse_m3_summary(&line) {
                if window_m3.is_some() {
                    report.m3_gate_violations.push(format!(
                        "{}: more than one m3: stats marker in one test window",
                        open_m3_test.as_deref().unwrap_or("m3")
                    ));
                }
                window_m3 = Some(metrics);
                continue;
            }
        }
    }

    if standalone_m1.pending() {
        report.m1_gate_violations.push("incomplete standalone M1 telemetry".to_string());
    }

    // Tests that began but never finished are treated as timeouts (incomplete).
    for name in active {
        report.results.push(TestResult::Timeout { name });
    }

    // A filter that matches nothing would silently shrink the run's
    // completion tracking (no test could ever be reported unfinished), so a
    // mistyped filter is a hard error rather than a narrower green run.
    if filter.is_some() && !filter_matched && !seen_names.is_empty() {
        report
            .fatal_error
            .get_or_insert_with(|| format!("filter {filter:?} matched no test"));
    }

    report
}

/// Parse a serial log file for test markers and fatal conditions.
///
/// Reports what the markers *say* and nothing about how the bytes end: it
/// performs no artifact validation ([`run_tests`] reads through
/// [`run::load_serial_log`], which rejects missing, foreign, empty and stale
/// logs first) and it never sets `truncated_log`. A caller that turns these
/// bytes into a verdict has to fold [`run::serial_log_is_truncated`] itself —
/// `cargo xtask log-verdict` does, and that is the only thing separating this
/// from a run the harness watched to completion.
pub fn parse_serial_log(
    path: &Path,
    filter: Option<&str>,
) -> Result<TestReport, Box<dyn std::error::Error>> {
    if !path.exists() {
        let missing = TestReport {
            fatal_error: Some(format!("serial log not found: {}", path.display())),
            log_path: Some(path.to_path_buf()),
            ..Default::default()
        };
        return Ok(missing);
    }

    let bytes = fs::read(path)?;
    let mut report = parse_serial_log_text(&String::from_utf8_lossy(&bytes), filter);
    report.log_path = Some(path.to_path_buf());
    Ok(report)
}

/// Print the per-test timing table: the summary, then the slowest tests.
///
/// The whole suite's cost is decided by a handful of tests, and those are the
/// ones a budget decision has to see, so they are called out instead of being
/// buried in 47 rows.
fn print_timings(timings: &[TestTiming], max_silence: Option<Duration>) {
    let summary = progress::summarize(timings);
    println!();
    println!(
        "Test durations: {} timed, {:.3}s total, {:.3}s mean, {:.3}s slowest",
        summary.count,
        summary.total.as_secs_f64(),
        summary.mean.as_secs_f64(),
        summary.max.as_secs_f64()
    );
    if let Some(silence) = max_silence {
        println!("Longest silence: {:.3}s", silence.as_secs_f64());
    }
    let slowest = progress::slowest(timings, 5);
    if !slowest.is_empty() {
        println!("Slowest tests:");
        for timing in slowest {
            println!(
                "  {:<32} {:>9.3}s",
                timing.name,
                timing.duration.as_secs_f64()
            );
        }
    }
}

/// Print a test report to stdout.
pub fn print_report(report: &TestReport) {
    println!();
    println!("=== Test Report ===");

    if let Some(ref id) = report.run_id {
        println!("Run: {id}");
    }
    if let Some(ref git) = report.git {
        println!("Provenance: {}", git.describe());
        println!(
            "Commit: {} (dirty={})",
            git.commit.as_deref().unwrap_or("unknown"),
            git.dirty
        );
    }
    if let Some(ref exit) = report.qemu_exit {
        println!("QEMU: {exit}");
    }

    if let Some(elapsed) = report.elapsed {
        println!("Elapsed: {:.3}s", elapsed.as_secs_f64());
    }

    if let Some(ref err) = report.fatal_error {
        println!("FATAL: {err}");
    }

    // Per-test wall clock, keyed by name: the durations are observed by the
    // harness (BEGIN -> PASS/FAIL), not reported by the guest, so a test the
    // guest announced but never opened has no row.
    let durations: std::collections::HashMap<&str, Duration> = report
        .timings
        .iter()
        .map(|t| (t.name.as_str(), t.duration))
        .collect();

    for result in &report.results {
        let timing = |name: &str| -> String {
            durations
                .get(name)
                .map(|d| format!(" [{:.3}s]", d.as_secs_f64()))
                .unwrap_or_default()
        };
        match result {
            TestResult::Pass { name, details } => {
                if let Some(d) = details {
                    println!("  PASS: {name} ({d}){}", timing(name));
                } else {
                    println!("  PASS: {name}{}", timing(name));
                }
            }
            TestResult::Fail { name, reason } => {
                println!("  FAIL: {name} - {reason}{}", timing(name));
            }
            TestResult::Timeout { name } => {
                println!("  TIMEOUT: {name}{}", timing(name));
            }
            TestResult::Skipped { name, reason } => {
                println!("  SKIPPED: {name} - {reason}{}", timing(name));
            }
        }
    }

    println!();
    println!(
        "Results: {} passed, {} failed, {} skipped, {} timeout",
        report.pass_count(),
        report.fail_count(),
        report.skip_count(),
        report.timeout_count()
    );

    if !report.timings.is_empty() {
        print_timings(&report.timings, report.max_silence);
    }

    println!(
        "Totals: reported {} passed/{} failed/{} skipped, observed {} passed/{} failed/{} skipped",
        report.reported_passed,
        report.reported_failed,
        report
            .reported_skipped
            .map(|v| v.to_string())
            .unwrap_or_else(|| "n/a".into()),
        report.pass_count(),
        report.fail_count() + report.timeout_count(),
        report.skip_count()
    );

    if report.boot_ok {
        println!("Boot: PASS");
    } else {
        println!("Boot: FAILED");
    }

    if report.suite_complete {
        println!("Suite complete: YES");
    } else {
        println!("Suite complete: NO");
    }

    if report.truncated_log {
        println!("Serial log: TRUNCATED");
    }

    if report.firmware_stalled {
        println!("Firmware: STALLED (OVMF never handed off to the kernel)");
    }

    // The lock-order census prints in all three states, because "no
    // violations" and "nothing was checked" look identical if only the
    // violations get a line.
    if !report.lock_order_violations.is_empty() {
        let total: usize = report.lock_order_violations.iter().map(|(_, n)| n).sum();
        println!(
            "Lock order: {} unexpected marker(s) in {} shape(s)",
            total,
            report.lock_order_violations.len()
        );
        for (shape, n) in &report.lock_order_violations {
            println!("  x{n} {shape}");
        }
    } else if report.lock_order_probe > 0 {
        println!(
            "Lock order: 0 unexpected, negative control x{}",
            report.lock_order_probe
        );
    } else {
        println!("Lock order: 0 unexpected, negative control absent (no violation was exercised)");
    }

    if !report.m1_metrics.is_empty() {
        println!("M1 latency summary:");
        for m in &report.m1_metrics {
            println!(
                "  {}: p50={}ns p99={}ns max={}ns misses={} vetoes={} stale_fallbacks={} ai_inferences={} torn={}",
                m.test_name,
                m.p50_jitter_ns,
                m.p99_jitter_ns,
                m.max_jitter_ns,
                m.misses,
                m.vetoes,
                m.stale_fallbacks,
                m.ai_inferences,
                m.torn,
            );
        }
    }

    if !report.m2_metrics.is_empty() {
        println!("M2 coexistence summary:");
        for m in &report.m2_metrics {
            println!(
                "  {}: tokens={} tok_s={:.2} prefill_ms={} decode_ms={} rt_misses={} torn={} quota_ok={} fpu_ok={}",
                m.test_name,
                m.tokens,
                m.tok_s_x100 as f64 / 100.0,
                m.prefill_ms,
                m.decode_ms,
                m.rt_misses,
                m.torn,
                m.quota_ok,
                m.fpu_ok,
            );
        }
    }

    println!(
        "Summary: {} total, {} passed, {} skipped, {} incomplete",
        report.complete_count(),
        report.pass_count(),
        report.skip_count(),
        report.incomplete_tests().len(),
    );

    if let Err(reason) = report.validate() {
        println!("VALIDATION: FAIL ({reason})");
    } else {
        println!("VALIDATION: PASS");
    }

    if let Some(ref log) = report.log_path {
        println!("Serial log: {}", log.display());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::qemu;

    const PASS_LOG: &str = "\
Hardware discovery complete.
Type 'help' at the aios> prompt. Boot shell ready.
[TEST:BEGIN] boot
[TEST:PASS] boot
[TEST:BEGIN] ring3_entry
[TEST:PASS] ring3_entry
[TEST:SUITE_COMPLETE] passed=2 failed=0
";

    /// Convenience: parse a synthetic log and assert validity + reason.
    fn check(content: &str, expect_ok: bool, reason_substr: Option<&str>) {
        let report = parse_serial_log_text(content, None);
        let ok = report.validate().is_ok();
        assert_eq!(
            ok, expect_ok,
            "validate={ok} (expected {expect_ok}); report={report:?}"
        );
        if let Some(sub) = reason_substr {
            if !expect_ok {
                assert!(
                    report.validate().unwrap_err().contains(sub),
                    "expected reason to contain '{sub}'; got {:?}",
                    report.validate()
                );
            }
        }
    }

    /// Host test 1/12: passing log — valid run, matching totals.
    #[test]
    fn test_passing_log() {
        let report = parse_serial_log_text(PASS_LOG, None);
        assert!(report.boot_ok);
        assert!(report.suite_complete);
        assert_eq!(report.pass_count(), 2);
        assert_eq!(report.reported_passed, 2);
        assert_eq!(report.reported_failed, 0);
        assert!(report.validate().is_ok());
    }

    #[test]
    fn m1_timing_damaged_or_duplicate_evidence_cannot_be_overwritten() {
        let name = "m1.rt_control_under_ai_load";
        let rt = "m1: rt_ctrl ticks=10000 min_jitter_ns=0 p50_jitter_ns=1 p99_jitter_ns=2 max_jitter_ns=3 misses=0 vetoes=4 stale_fallbacks=4 torn=0 v=2 period_ns=1000000 waits=0 skipped=0 late=0 response_ns=42";
        let ai = "m1: ai_inferences=16";
        let log = |extra: &str| format!(
            "Boot shell ready.\n[TEST:BEGIN] {name}\nm1: rt_ctrl mode=coexist\n{extra}\n{rt}\n{ai}\n[TEST:PASS] {name}\n[TEST:SUITE_COMPLETE] passed=1 failed=0 skipped=0\n"
        );
        let report = parse_serial_log_text(&log(""), None);
        report.validate().unwrap();
        assert_eq!(report.m1_metrics.len(), 1);
        let m = &report.m1_metrics[0];
        m.check_hw_thresholds(protocol::M1_HW_MAX_P99_NS, protocol::M1_HW_MAX_JITTER_NS)
            .unwrap();
        for bad in [rt, ai, "m1: rt_ctrl ticks=3 v=2", "m1: ai_inferences=9 bad",
                    "m1: jitter_ns p50=1 p99=2 max=2 misses=0 vetoes=4 stale_fallbacks=4 ai_inferences=10 torn=0"] {
            check(&log(bad), false, Some("duplicate M1 telemetry"));
        }
        let mixed = format!("{rt}\n{PASS_LOG}{ai}\n");
        let report = parse_serial_log_text(&mixed, None);
        assert!(report.m1_metrics.is_empty());
        assert!(!report.m1_gate_violations.is_empty());
    }

    #[test]
    fn m1_gate_parser_accepts_passing_stats_and_rejects_violations() {
        let ok_log = "\
Boot shell ready.
[TEST:BEGIN] m1.rt_control_under_ai_load
m1: rt_ctrl ticks=16 min_jitter_ns=900 p50_jitter_ns=12000 p99_jitter_ns=95000 max_jitter_ns=140000 misses=0 vetoes=4 stale_fallbacks=4 torn=0
m1: ai_inferences=16
[TEST:PASS] m1.rt_control_under_ai_load
[TEST:BEGIN] m1.rogue_ai_write_contained
m1: rt_ctrl ticks=16 min_jitter_ns=900 p50_jitter_ns=10000 p99_jitter_ns=88000 max_jitter_ns=130000 misses=0 vetoes=4 stale_fallbacks=4 torn=0
m1: ai_inferences=16
[TEST:PASS] m1.rogue_ai_write_contained
[TEST:BEGIN] m1.shared_core_rt_preemption
m1: jitter_ns p50=15000 p99=110000 max=190000 misses=0 vetoes=2 stale_fallbacks=1 ai_inferences=12 torn=0
[TEST:PASS] m1.shared_core_rt_preemption
[TEST:SUITE_COMPLETE] passed=3 failed=0 skipped=0
";
        let report = parse_serial_log_text(ok_log, None);
        assert!(report.validate().is_ok(), "{:?}", report.validate());
        assert_eq!(report.m1_metrics.len(), 3);

        let skip_log = "\
Boot shell ready.
[TEST:BEGIN] m1.rt_control_under_ai_load
[TEST:SKIP] m1.rt_control_under_ai_load reason=\"m1_rt_ctrl binary not embedded yet (awaiting M1-4)\"
[TEST:SUITE_COMPLETE] passed=0 failed=0 skipped=1
";
        let skip_report = parse_serial_log_text(skip_log, None);
        assert!(skip_report.validate().is_ok());
        assert!(skip_report.m1_metrics.is_empty());

        let missing_stats = "\
Boot shell ready.
[TEST:BEGIN] m1.rt_control_under_ai_load
[TEST:PASS] m1.rt_control_under_ai_load
[TEST:SUITE_COMPLETE] passed=1 failed=0
";
        check(missing_stats, false, Some("without required M1"));

        for (case, bad_line) in [
            ("misses=1", "m1: rt_ctrl ticks=16 min_jitter_ns=900 p50_jitter_ns=12000 p99_jitter_ns=95000 max_jitter_ns=140000 misses=1 vetoes=4 stale_fallbacks=4 torn=0\nm1: ai_inferences=16"),
            ("vetoes=0", "m1: rt_ctrl ticks=16 min_jitter_ns=900 p50_jitter_ns=12000 p99_jitter_ns=95000 max_jitter_ns=140000 misses=0 vetoes=0 stale_fallbacks=4 torn=0\nm1: ai_inferences=16"),
            ("stale_fallbacks=0", "m1: rt_ctrl ticks=16 min_jitter_ns=900 p50_jitter_ns=12000 p99_jitter_ns=95000 max_jitter_ns=140000 misses=0 vetoes=4 stale_fallbacks=0 torn=0\nm1: ai_inferences=16"),
            ("ai_inferences=9", "m1: rt_ctrl ticks=16 min_jitter_ns=900 p50_jitter_ns=12000 p99_jitter_ns=95000 max_jitter_ns=140000 misses=0 vetoes=4 stale_fallbacks=4 torn=0\nm1: ai_inferences=9"),
            ("torn=1", "m1: rt_ctrl ticks=16 min_jitter_ns=900 p50_jitter_ns=12000 p99_jitter_ns=95000 max_jitter_ns=140000 misses=0 vetoes=4 stale_fallbacks=4 torn=1\nm1: ai_inferences=16"),
        ] {
            let log = format!(
                "Boot shell ready.\n[TEST:BEGIN] m1.rt_control_under_ai_load\n{bad_line}\n[TEST:PASS] m1.rt_control_under_ai_load\n[TEST:SUITE_COMPLETE] passed=1 failed=0\n"
            );
            check(&log, false, Some(case));
        }
    }

    #[test]
    fn m2_gate_parser_accepts_passing_stats_and_rejects_violations() {
        let ok = "\
Boot shell ready.
[TEST:BEGIN] m2.gguf_inference_under_rt_load
m2: tokens=4 tok_s_x100=137 prefill_ms=9 decode_ms=29 rt_misses=0 torn=0 quota_ok=1 fpu_ok=1
[TEST:PASS] m2.gguf_inference_under_rt_load
[TEST:SUITE_COMPLETE] passed=1 failed=0
";
        let report = parse_serial_log_text(ok, None);
        assert!(report.validate().is_ok(), "{:?}", report.validate());
        assert_eq!(report.m2_metrics.len(), 1);
        assert_eq!(report.m2_metrics[0].tokens, 4);

        let missing = "\
Boot shell ready.
[TEST:BEGIN] m2.gguf_inference_under_rt_load
[TEST:PASS] m2.gguf_inference_under_rt_load
[TEST:SUITE_COMPLETE] passed=1 failed=0
";
        check(missing, false, Some("without required M2 stats"));

        for (case, line) in [
            ("rt_misses=1", "m2: tokens=4 tok_s_x100=137 prefill_ms=9 decode_ms=29 rt_misses=1 torn=0 quota_ok=1 fpu_ok=1"),
            ("torn=1", "m2: tokens=4 tok_s_x100=137 prefill_ms=9 decode_ms=29 rt_misses=0 torn=1 quota_ok=1 fpu_ok=1"),
            ("quota_ok=0", "m2: tokens=4 tok_s_x100=137 prefill_ms=9 decode_ms=29 rt_misses=0 torn=0 quota_ok=0 fpu_ok=1"),
            ("fpu_ok=0", "m2: tokens=4 tok_s_x100=137 prefill_ms=9 decode_ms=29 rt_misses=0 torn=0 quota_ok=1 fpu_ok=0"),
        ] {
            let log = format!(
                "Boot shell ready.\n[TEST:BEGIN] m2.gguf_inference_under_rt_load\n{line}\n[TEST:PASS] m2.gguf_inference_under_rt_load\n[TEST:SUITE_COMPLETE] passed=1 failed=0\n"
            );
            check(&log, false, Some(case));
        }

        // A marker outside the gate window must not satisfy it.
        let stray = "\
Boot shell ready.
m2: tokens=4 tok_s_x100=137 prefill_ms=9 decode_ms=29 rt_misses=0 torn=0 quota_ok=1 fpu_ok=1
[TEST:BEGIN] m2.gguf_inference_under_rt_load
[TEST:PASS] m2.gguf_inference_under_rt_load
[TEST:SUITE_COMPLETE] passed=1 failed=0
";
        check(stray, false, Some("without required M2 stats"));
    }

    /// A synthetic M3 battery. `bench` adds the M3-1/M3-2 performance records
    /// a physical Tier 3A capture must carry.
    fn m3_log(bench: bool) -> String {
        let mut log = String::from(
            "\
Boot shell ready.
[TEST:BEGIN] m3.budget_cap_prevents_ai_starvation
m3: budget_cap_hits=12 normal_progress=34 rt_misses=0
[TEST:PASS] m3.budget_cap_prevents_ai_starvation
[TEST:BEGIN] m3.service_restart_revokes_stale_grants
m3: cycles=10 stale_accepts=0 leaks=0 rt_misses=0
[TEST:PASS] m3.service_restart_revokes_stale_grants
[TEST:BEGIN] m3.real_gguf_stream_and_checksum
m3: tokens=64 tok_s_x100=182 checksum_ok=1 quota_ok=1 shm_overrun=0 nan_corrupt=0
[TEST:PASS] m3.real_gguf_stream_and_checksum
[TEST:BEGIN] m3.live_context_changes_tokens
m3: discovery_ipc=0 tokens_changed=1 zone1_reprefill=0 torn=0 rt_misses=0
[TEST:PASS] m3.live_context_changes_tokens
",
        );
        if bench {
            log.push_str(
                "\
[TEST:BEGIN] syscall.wake_no_waiter
m3: wake_mean_ns=2800 rt_p99_ns=160000 rt_max_ns=420000 rt_misses=0
[TEST:PASS] syscall.wake_no_waiter
[TEST:BEGIN] sched_lock_stats
m3: lock_p50_ns=2400 lock_max_ns=7300
[TEST:PASS] sched_lock_stats
[TEST:BEGIN] m3.soak
m3: soak_minutes=10 leaks=0 torn=0 quota_ok=1 fpu_ok=1
[TEST:PASS] m3.soak
",
            );
        }
        log.push_str(&format!(
            "[TEST:SUITE_COMPLETE] passed={} failed=0\n",
            if bench { 7 } else { 4 }
        ));
        let target = if bench { "hardware" } else { "virtual" };
        log.replacen("Boot shell ready.\n", &format!("Boot shell ready.\n[M3:PROFILE] v=1 target={target}\n"), 1)
    }

    #[test]
    fn m3_gate_requires_every_test_and_never_passes_on_missing_evidence() {
        // No M3 tests on the tree: SKIP, never PASS.
        let absent = parse_serial_log_text(PASS_LOG, None);
        match evaluate_m3_gate(&absent, false, None).unwrap() {
            M3Verdict::Skip(reason) => assert!(reason.contains("no m3: markers"), "{reason}"),
            other => panic!("expected SKIP, got {other:?}"),
        }

        // One required test is not the gate.
        let one = "\
Boot shell ready.
[TEST:BEGIN] m3.budget_cap_prevents_ai_starvation
m3: budget_cap_hits=12 normal_progress=34 rt_misses=0
[TEST:PASS] m3.budget_cap_prevents_ai_starvation
[TEST:SUITE_COMPLETE] passed=1 failed=0
";
        let report = parse_serial_log_text(one, None);
        match evaluate_m3_gate(&report, false, None).unwrap() {
            M3Verdict::Skip(reason) => {
                assert!(
                    reason.contains("missing required M3 test record"),
                    "{reason}"
                )
            }
            other => panic!("expected SKIP, got {other:?}"),
        }

        let full = m3_log(false);
        let report = parse_serial_log_text(&full, None);
        assert!(report.validate().is_ok(), "{:?}", report.validate());
        assert_eq!(report.m3_metrics.len(), 4);
        assert_eq!(
            evaluate_m3_gate(&report, false, None).unwrap(),
            M3Verdict::Pass
        );

        // A present and broken record is a failure, not a skip.
        let broken = full.replace("leaks=0", "leaks=3");
        let report = parse_serial_log_text(&broken, None);
        let err = evaluate_m3_gate(&report, false, None).unwrap_err();
        assert!(err.contains("leaks=3"), "{err}");

        // A required test that PASSes without its marker is a violation.
        let missing = full.replace(
            "m3: tokens=64 tok_s_x100=182 checksum_ok=1 quota_ok=1 shm_overrun=0 nan_corrupt=0\n",
            "",
        );
        let report = parse_serial_log_text(&missing, None);
        let err = evaluate_m3_gate(&report, false, None).unwrap_err();
        assert!(err.contains("without required M3 stats"), "{err}");

        // A marker outside its test window cannot satisfy the gate.
        let stray = "\
Boot shell ready.
m3: budget_cap_hits=12 normal_progress=34 rt_misses=0
[TEST:BEGIN] m3.budget_cap_prevents_ai_starvation
[TEST:PASS] m3.budget_cap_prevents_ai_starvation
[TEST:SUITE_COMPLETE] passed=1 failed=0
";
        let report = parse_serial_log_text(stray, None);
        assert!(report.m3_metrics.is_empty());
        let err = evaluate_m3_gate(&report, false, None).unwrap_err();
        assert!(err.contains("without required M3 stats"), "{err}");
    }

    #[test]
    fn m3_hardware_gate_demands_bench_and_soak_evidence() {
        let full = m3_log(true);
        let report = parse_serial_log_text(&full, None);
        assert!(report.validate().is_ok(), "{:?}", report.validate());
        assert_eq!(
            evaluate_m3_gate(&report, true, None).unwrap(),
            M3Verdict::Pass
        );
        assert_eq!(
            evaluate_m3_gate(&report, true, Some(10)).unwrap(),
            M3Verdict::Pass
        );

        // `--hw` is the full Tier 3A gate: no soak record is a skip, even if
        // every other budget passes. `--soak` can ask for more, never less.
        let no_bench = m3_log(false);
        let report = parse_serial_log_text(&no_bench, None);
        match evaluate_m3_gate(&report, true, None).unwrap() {
            M3Verdict::Skip(reason) => assert!(reason.contains("soak_minutes"), "{reason}"),
            other => panic!("expected SKIP, got {other:?}"),
        }
        match evaluate_m3_gate(&report, true, Some(10)).unwrap() {
            M3Verdict::Skip(reason) => assert!(reason.contains("soak_minutes"), "{reason}"),
            other => panic!("expected SKIP, got {other:?}"),
        }

        // With the soak record but without the bench records the capture is
        // still incomplete, not a pass.
        let no_bench_soaked = no_bench
            .replace(
                "[TEST:SUITE_COMPLETE]",
                "[TEST:BEGIN] m3.soak\nm3: soak_minutes=10 leaks=0 torn=0 quota_ok=1 fpu_ok=1\n[TEST:PASS] m3.soak\n[TEST:SUITE_COMPLETE]",
            )
            .replace("passed=4 failed=0", "passed=5 failed=0");
        let report = parse_serial_log_text(&no_bench_soaked, None);
        match evaluate_m3_gate(&report, true, None).unwrap() {
            M3Verdict::Skip(reason) => {
                assert!(reason.contains("wake_mean_ns"), "{reason}");
                assert!(reason.contains("lock_p50_ns"), "{reason}");
                assert!(reason.contains("lock_max_ns"), "{reason}");
            }
            other => panic!("expected SKIP, got {other:?}"),
        }

        // A present hardware number over the budget is a failure.
        let slow = full.replace("wake_mean_ns=2800", "wake_mean_ns=4000");
        let report = parse_serial_log_text(&slow, None);
        let err = evaluate_m3_gate(&report, true, None).unwrap_err();
        assert!(err.contains("wake_mean_ns=4000"), "{err}");

        // `--soak N` on a capture must evidence N minutes; `--hw` implies 10.
        let report = parse_serial_log_text(&full, None);
        let err = evaluate_m3_gate(&report, true, Some(11)).unwrap_err();
        assert!(err.contains("requested 11"), "{err}");

        let short = full.replace("soak_minutes=10", "soak_minutes=9");
        let report = parse_serial_log_text(&short, None);
        let err = evaluate_m3_gate(&report, true, None).unwrap_err();
        assert!(err.contains("soak_minutes=9"), "{err}");

        // The soak record must carry the §3A containment counters.
        let no_counters = full.replace("leaks=0 torn=0 quota_ok=1 fpu_ok=1\n", "\n");
        let report = parse_serial_log_text(&no_counters, None);
        match evaluate_m3_gate(&report, true, None).unwrap() {
            M3Verdict::Skip(reason) => {
                assert!(reason.contains("leaks"), "{reason}");
                assert!(reason.contains("torn"), "{reason}");
                assert!(reason.contains("quota_ok"), "{reason}");
                assert!(reason.contains("fpu_ok"), "{reason}");
            }
            other => panic!("expected SKIP, got {other:?}"),
        }

        // A missing lock outlier is missing evidence, not a zero outlier.
        let no_lock_max = full.replace(" lock_max_ns=7300", "");
        let report = parse_serial_log_text(&no_lock_max, None);
        match evaluate_m3_gate(&report, true, None).unwrap() {
            M3Verdict::Skip(reason) => assert!(reason.contains("lock_max_ns"), "{reason}"),
            other => panic!("expected SKIP, got {other:?}"),
        }
    }

    fn m3_refuse(text: &str, hardware: bool) {
        let report = parse_serial_log_text(text, None);
        assert_ne!(evaluate_m3_gate(&report, hardware, None), Ok(M3Verdict::Pass), "{text}");
    }

    #[test]
    fn m3_capture_rejects_missing_skipped_and_duplicated_cases() {
        let log = m3_log(false);
        for name in protocol::M3_REQUIRED_TESTS {
            let marker = format!("[TEST:BEGIN] {name}\n");
            let end = format!("[TEST:PASS] {name}\n");
            let (_, tail) = log.split_once(&marker).unwrap();
            let (body, _) = tail.split_once(&end).unwrap();
            let full = format!("{marker}{body}{end}");
            for (text, totals) in [
                (String::new(), "passed=3 failed=0"),
                (format!("{full}{full}"), "passed=5 failed=0"),
                (format!("{marker}[TEST:SKIP] {name} reason=\"unsupported\"\n"), "passed=3 failed=0 skipped=1"),
                (format!("{full}[TEST:FAIL] {name} reason=\"contradiction\"\n"), "passed=4 failed=1"),
                (format!("{marker}{end}"), "passed=4 failed=0"),
            ] {
                let changed = log.replace(&full, &text).replace("passed=4 failed=0", totals);
                assert_ne!(changed, log);
                m3_refuse(&changed, false);
            }
        }
    }

    #[test]
    fn m3_capture_binds_profile_footer_and_single_boot() {
        let log = m3_log(false);
        let header = "[M3:PROFILE] v=1 target=virtual\n";
        let footer = "[TEST:SUITE_COMPLETE] passed=4 failed=0\n";
        assert!(log.contains(header) && log.ends_with(footer));
        for replacement in [
            "", "[M3:PROFILE] v=0 target=virtual\n", "[M3:PROFILE] v=1 target=hardware\n",
            "[M3:PROFILE] v=1 target=virtual extra\n", "noise [M3:PROFILE] v=1 target=virtual\n",
            "[M3:PROFILE] v=1 target=virtual\n[M3:PROFILE] v=1 target=virtual\n",
        ] {
            m3_refuse(&log.replace(header, replacement), false);
        }
        for replacement in [
            "", "[TEST:SUITE_COMPLETE] passed=3 failed=0\n",
            "[TEST:SUITE_COMPLETE] passed=4 failed=1 failed=0\n",
            "[TEST:SUITE_COMPLETE] passed=4 passed=4 failed=0\n",
            "[TEST:SUITE_COMPLETE] passed=4 failed=0 ignored=1\n",
        ] {
            m3_refuse(&log.replace(footer, replacement), false);
        }
        m3_refuse(&log.replace("Boot shell ready.", "noise BOOT_OK"), false);
        m3_refuse(&log.replace(footer, &format!("Boot shell ready.\n{footer}")), false);
        m3_refuse(&format!("{log}{footer}"), false);
        m3_refuse(&format!("{log}m3: rt_misses=0\n"), false);
        m3_refuse(&format!("{footer}{}", log.replace(footer, "")), false);
        m3_refuse(&m3_log(true), false);
        m3_refuse(&m3_log(true).replace("target=hardware", "target=virtual"), true);
    }

    #[test]
    fn m3_capture_rejects_shadowed_stats_and_mismatched_owners() {
        let log = m3_log(false);
        for prefix in [
            "noise m3: ", "m3: test=m3.unknown ", "m3: test= ", "m3: test=other ",
            "m3: budget_cap_hits=0 ", "m3: rt_misses=99 ", "m3: broken ",
            "m3: rt_misses=-1\nm3: ", "m3: rt_misses=0\nm3: ",
            "m3: wake_mean_ns=0 ", "m3: soak_minutes=300 ",
            "m3: lock_p50_ns=0 lock_max_ns=0 ", "m3: test=x test=x ",
            "[TEST:BEGIN] other\n[TEST:PASS] other\nm3: ",
        ] {
            m3_refuse(&log.replacen("m3: ", prefix, 1), false);
        }
        for value in ["", "0", "+12", "12.0", "18446744073709551616"] {
            m3_refuse(&log.replace("budget_cap_hits=12", &format!("budget_cap_hits={value}")), false);
        }
    }

    #[test]
    fn m3_capture_accepts_labeled_producer_diagnostics_and_crlf() {
        let mut log = m3_log(false);
        for name in protocol::M3_REQUIRED_TESTS {
            let start = format!("[TEST:BEGIN] {name}\nm3: ");
            let diag = match *name {
                "m3.real_gguf_stream_and_checksum" => "m3: real diag worker_rc=0\n",
                "m3.live_context_changes_tokens" => "m3: live diag worker_rc=0 serve2_rc=0 rt_rc=0 ai_rc=0 turns=2 delta_fw=2\n",
                _ => "",
            };
            assert!(log.contains(&start));
            log = log.replace(&start, &format!("[TEST:BEGIN] {name}\n{diag}m3: test={name} "));
        }
        let r = parse_serial_log_text(&log.replace('\n', "\r\n"), None);
        assert_eq!(r.m3_metrics.len(), 4);
        assert_eq!(evaluate_m3_gate(&r, false, None), Ok(M3Verdict::Pass));
        for (old, new) in [
            ("worker_rc=0", "worker_rc=1"),
            ("rt_rc=0", "rt_rc=-999"),
            ("turns=2", "turns=0"),
            ("delta_fw=2", "delta_fw=1"),
            ("cycles=10", "cycles=10 mapping_gone=0"),
            ("cycles=10", "cycles=10 restart_count=9"),
            ("worker_rc=0", "worker_rc=0 leaks=2"),
        ] {
            m3_refuse(&log.replace(old, new), false);
        }
        m3_refuse(&log.replace("worker_rc=0", "worker_rc=0\nm3: test="), false);
    }

    #[test]
    fn m3_capture_rejects_detached_evidence_even_with_plausible_totals() {
        let mut r = parse_serial_log_text(&m3_log(false), None);
        let mut extra = r.m3_metrics[0].clone();
        r.m3_metrics.push(extra.clone());
        assert!(evaluate_m3_gate(&r, false, None).is_err());
        r.m3_metrics.pop();
        extra.budget_cap_hits = None;
        r.m3_metrics[0] = extra;
        assert!(evaluate_m3_gate(&r, false, None).is_err());
        let mut r = parse_serial_log_text(&m3_log(false), None);
        r.results.pop();
        r.reported_passed -= 1;
        assert!(r.validate().is_ok());
        assert!(evaluate_m3_gate(&r, false, None).is_err());
    }

    #[test]
    fn m3_capture_matches_current_kernel_boundaries() {
        let producer = include_str!("../../kernel/src/m3_test.rs");
        let entry = producer.split_once("pub fn run_all()").unwrap().1;
        let line = "[M3:PROFILE] v=1 target=virtual";
        assert!(entry.contains("cpu::cpuid(1, 0).ecx & (1 << 31)"));
        assert!(entry.find(line).unwrap() < entry.find("run_supervisor()").unwrap());
        assert!(!entry.contains("target=hardware"));
        let kv = "m3: test=m3.kv_three_zone hot=2 warm=1 cold=3 promotions=1 evictions=1 tokens=7 baseline_tokens=7 equal=1\n";
        let preamble = format!(
            "[TEST:BEGIN] m2.gguf_inference_under_rt_load\n{kv}[TEST:PASS] m2.gguf_inference_under_rt_load\n[TEST:BEGIN] m3.kv_three_zone\n[TEST:PASS] m3.kv_three_zone\n"
        );
        let log = m3_log(false).replace(line, &format!("{preamble}{line}"));
        assert_eq!(protocol::m3_envelope(&log).unwrap(), Some(protocol::M3Profile::Virtual));
        for replacement in [
            kv.replace("equal=1", "equal=0"),
            kv.replace("tokens=7", "tokens=0"),
            kv.replacen("tokens=7", "tokens=6", 1),
            kv.replace("tokens=7", "rt_misses=0"),
            kv.repeat(2),
        ] {
            assert!(protocol::m3_envelope(&log.replace(kv, &replacement)).is_err(), "{replacement}");
        }
        assert!(protocol::m3_envelope(&log.replace(&preamble, kv)).is_err());
        let live = m3_log(false);
        m3_refuse(live.trim_end(), false);
        m3_refuse(&live.replace(line, "[M3:PROFILE] v=1 target=unverified"), false);
    }

    /// Host test 2/12: a failing test — invalid.
    #[test]
    fn test_failing_test() {
        check(
            "\
Hardware discovery complete.
Boot shell ready.
[TEST:BEGIN] boot
[TEST:PASS] boot
[TEST:BEGIN] ring3_entry
[TEST:FAIL] ring3_entry reason=\"wrong CPL\"
[TEST:SUITE_COMPLETE] passed=1 failed=1
",
            false,
            Some("failure marker"),
        );
    }

    /// Host test 3/12: empty log — invalid.
    #[test]
    fn test_empty_log() {
        check("", false, Some("boot marker"));
    }
    /// Host test 4/12: truncated log (unfinished test) — invalid.
    #[test]
    fn test_truncated_log() {
        check(
            "\
Hardware discovery complete.
[TEST:BEGIN] boot
[TEST:PASS] boot
[TEST:BEGIN] ring3_entry
",
            false,
            Some("unfinished"),
        );
    }

    /// The `[LOCK:ORDER]` gate: the negative control's own probe is expected,
    /// so a log carrying only it stays valid — and the probe count is what
    /// shows the detector was live in that boot.
    #[test]
    fn lock_order_negative_control_is_not_a_violation() {
        let report = parse_serial_log_text(
            "\
Hardware discovery complete.
Type 'help' at the aios> prompt. Boot shell ready.
[TEST:BEGIN] boot
[TEST:PASS] boot
[LOCK:ORDER] acquiring=ipc.order_probe(0) held=pmm.order_probe(2)
[TEST:SUITE_COMPLETE] passed=1 failed=0
",
            None,
        );
        assert_eq!(report.lock_order_probe, 1);
        assert!(
            report.lock_order_violations.is_empty(),
            "probe counted as a violation: {:?}",
            report.lock_order_violations
        );
        assert!(report.validate().is_ok(), "{:?}", report.validate());
    }

    /// A real inversion fails the run, named by shape and count. This is the
    /// regression the gate was added for: `close_handle_for` flushed a file
    /// inside the run-queue guard and 406 markers of exactly this shape sat in
    /// a log the harness certified PASS.
    #[test]
    fn lock_order_violation_fails_the_run() {
        check(
            "\
Hardware discovery complete.
Type 'help' at the aios> prompt. Boot shell ready.
[TEST:BEGIN] boot
[TEST:PASS] boot
[LOCK:ORDER] acquiring=fs.files(0) held=sched.runq(3)
[LOCK:ORDER] acquiring=fs.files(0) held=sched.runq(3)
[TEST:SUITE_COMPLETE] passed=1 failed=0
",
            false,
            Some("lock-order violations in guest log: 2 marker(s) across 1 shape(s): acquiring=fs.files(0) held=sched.runq(3) x2"),
        );
    }

    /// Two distinct inversions are two findings. A gate that printed only a
    /// total would let the common shape bury the rare one, so the census is
    /// keyed by shape.
    #[test]
    fn distinct_lock_order_shapes_are_counted_separately() {
        let report = parse_serial_log_text(
            "\
Hardware discovery complete.
Type 'help' at the aios> prompt. Boot shell ready.
[TEST:BEGIN] boot
[TEST:PASS] boot
[LOCK:ORDER] acquiring=fs.files(0) held=sched.runq(3)
[LOCK:ORDER] acquiring=fs.files(0) held=sched.runq(3)
[LOCK:ORDER] acquiring=ipc.ports(0) held=pmm.frames(2)
[TEST:SUITE_COMPLETE] passed=1 failed=0
",
            None,
        );
        assert_eq!(report.lock_order_violations.len(), 2);
        assert!(report
            .lock_order_violations
            .iter()
            .any(|(s, n)| s == "acquiring=fs.files(0) held=sched.runq(3)" && *n == 2));
        assert!(report
            .lock_order_violations
            .iter()
            .any(|(s, n)| s == "acquiring=ipc.ports(0) held=pmm.frames(2)" && *n == 1));
    }

    /// The marker survives the serial log's `\r\n` line endings: a shape that
    /// kept its carriage return would never equal the probe constant, and the
    /// negative control would be reported as a violation.
    #[test]
    fn lock_order_shape_ignores_carriage_return() {
        assert_eq!(
            protocol::lock_order_shape("[LOCK:ORDER] acquiring=fs.files(0) held=sched.runq(3)\r")
                .as_deref(),
            Some("acquiring=fs.files(0) held=sched.runq(3)")
        );
        assert_eq!(
            protocol::lock_order_shape(&format!("[LOCK:ORDER] {}  \r", protocol::LOCK_ORDER_PROBE))
                .as_deref(),
            Some(protocol::LOCK_ORDER_PROBE)
        );
        assert_eq!(protocol::lock_order_shape("[TEST:PASS] boot"), None);
        assert_eq!(
            protocol::lock_order_shape("[LOCK:ORDER] acquiring=malformed"),
            None
        );
    }

    /// Host test 5/12: missing boot marker — invalid.
    #[test]
    fn test_missing_boot() {
        check(
            "\
[TEST:BEGIN] boot
[TEST:PASS] boot
[TEST:SUITE_COMPLETE] passed=1 failed=0
",
            false,
            Some("boot marker"),
        );
    }

    /// Host test 6/12: missing suite completion — invalid.
    #[test]
    fn test_missing_suite_completion() {
        check(
            "\
Hardware discovery complete.
Type 'help' at the aios> prompt. Boot shell ready.
[TEST:BEGIN] boot
[TEST:PASS] boot
",
            false,
            Some("suite-complete"),
        );
    }

    /// Host test 7/12: duplicate markers — invalid.
    #[test]
    fn test_duplicate_markers() {
        // Duplicate suite-complete markers.
        check(
            &PASS_LOG.replace(
                "passed=2 failed=0",
                "passed=2 failed=0\n[TEST:SUITE_COMPLETE] passed=2 failed=0",
            ),
            false,
            Some("duplicate suite-complete"),
        );
        // Duplicate test begin names.
        check(
            "\
Hardware discovery complete.
Boot shell ready.
[TEST:BEGIN] boot
[TEST:PASS] boot
[TEST:BEGIN] boot
[TEST:PASS] boot
[TEST:SUITE_COMPLETE] passed=2 failed=0
",
            false,
            Some("duplicate"),
        );
    }

    /// Host test 8/12: the exact shape the 2026-09-22 duplicate took — a
    /// test that calls begin() and then skips, so one name emits two
    /// [TEST:BEGIN] lines and the SKIP closes only the second one. Detection
    /// is what must not regress: seen on e3e8778 as
    /// "FATAL: duplicate test name detected: multicore.tlb_unmap_reuse_stress"
    /// in artifacts/claude-longhaul2-20260922/final-test-minimal.log, with the
    /// unclosed first BEGIN surfacing as a phantom timeout that made the run
    /// read 243 total where 242 was true.
    #[test]
    fn test_duplicate_begin_then_skip_is_fatal() {
        let report = parse_serial_log_text(
            "\
Hardware discovery complete.
Boot shell ready.
[TEST:BEGIN] multicore.tlb_unmap_reuse_stress
[TEST:BEGIN] multicore.tlb_unmap_reuse_stress
[TEST:SKIP] multicore.tlb_unmap_reuse_stress reason=\"single scheduling cpu: no remote target exists\"
[TEST:SUITE_COMPLETE] passed=0 failed=0 skipped=1
",
            None,
        );
        let err = report
            .validate()
            .expect_err("a duplicate [TEST:BEGIN] must invalidate the run");
        assert!(
            err.contains("duplicate test name detected: multicore.tlb_unmap_reuse_stress"),
            "the duplicate must be named in the reason; got {err:?}"
        );
        assert_eq!(report.skip_count(), 1);
        assert_eq!(
            report.timeout_count(),
            1,
            "the first BEGIN is never closed by the SKIP and must be reported unfinished"
        );
    }

    /// Host test 9/12: malformed totals (reported != observed) — invalid.
    #[test]
    fn test_malformed_totals() {
        check(
            "\
Hardware discovery complete.
[TEST:BEGIN] boot
[TEST:PASS] boot
[TEST:SUITE_COMPLETE] passed=2 failed=0
",
            false,
            Some("totals mismatch"),
        );
    }

    // ------------------------------------------- Checkpoint 2: skip accounting

    /// A skipped test (missing required device/profile) is accounted for, and
    /// the run stays valid when the totals reconcile with the markers.
    #[test]
    fn test_skipped_tests_reconcile_with_totals() {
        check(
            "\
Hardware discovery complete.
Boot shell ready.
[TEST:BEGIN] boot
[TEST:PASS] boot
[TEST:BEGIN] multicore.tlb_shootdown
[TEST:SKIP] multicore.tlb_shootdown reason=\"single scheduling cpu\"
[TEST:SUITE_COMPLETE] passed=1 failed=0 skipped=1
",
            true,
            None,
        );
    }

    /// A suite that emits [TEST:SKIP] markers but whose totals omit skipped is
    /// presenting skipped coverage as exercised coverage: it fails.
    #[test]
    fn test_skips_omitted_from_totals_fail_the_run() {
        check(
            "\
Hardware discovery complete.
Boot shell ready.
[TEST:BEGIN] boot
[TEST:PASS] boot
[TEST:BEGIN] multicore.tlb_shootdown
[TEST:SKIP] multicore.tlb_shootdown reason=\"single scheduling cpu\"
[TEST:SUITE_COMPLETE] passed=1 failed=0
",
            false,
            Some("omit skipped"),
        );
    }

    /// A skipped count in the totals that does not match the markers fails:
    /// the kernel must count what it emitted.
    #[test]
    fn test_skipped_totals_must_match_observed_skips() {
        check(
            "\
Hardware discovery complete.
Boot shell ready.
[TEST:BEGIN] boot
[TEST:PASS] boot
[TEST:BEGIN] multicore.tlb_shootdown
[TEST:SKIP] multicore.tlb_shootdown reason=\"single scheduling cpu\"
[TEST:SUITE_COMPLETE] passed=1 failed=0 skipped=4
",
            false,
            Some("totals mismatch"),
        );
    }

    /// A skipped test that emitted BEGIN is closed by its SKIP marker, so it
    /// must never be reported as a timeout.
    #[test]
    fn test_skipped_after_begin_is_not_a_timeout() {
        let report = parse_serial_log_text(
            "\
Hardware discovery complete.
Boot shell ready.
[TEST:BEGIN] multicore.tlb_shootdown
[TEST:SKIP] multicore.tlb_shootdown reason=\"single scheduling cpu\"
[TEST:SUITE_COMPLETE] passed=0 failed=0 skipped=1
",
            None,
        );
        assert_eq!(report.timeout_count(), 0);
        assert_eq!(report.skip_count(), 1);
        assert!(report.incomplete_tests().is_empty());
        assert!(report.validate().is_ok());
    }

    /// One-vCPU skews suite sizes silently: the same battery that runs fully
    /// on an SMP profile reports its multicore tests as skipped on a one-vCPU
    /// profile. This is the honest-accounting regression that defines
    /// Checkpoint 2.
    #[test]
    fn test_one_vcpu_skips_are_not_exercised_coverage() {
        let smp_log = parse_serial_log_text(
            "\
Hardware discovery complete.
Boot shell ready.
[TEST:BEGIN] multicore.tlb_shootdown
[TEST:PASS] multicore.tlb_shootdown
[TEST:SUITE_COMPLETE] passed=1 failed=0 skipped=0
",
            None,
        );
        assert_eq!(smp_log.pass_count(), 1);
        assert_eq!(smp_log.skip_count(), 0);

        let one_vcpu = parse_serial_log_text(
            "\
Hardware discovery complete.
Boot shell ready.
[TEST:BEGIN] multicore.tlb_shootdown
[TEST:SKIP] multicore.tlb_shootdown reason=\"single scheduling cpu\"
[TEST:SUITE_COMPLETE] passed=0 failed=0 skipped=1
",
            None,
        );
        assert_eq!(one_vcpu.pass_count(), 0);
        assert_eq!(one_vcpu.skip_count(), 1);
        // The worst failure mode is the old one: skipping counted as passing.
        assert!(one_vcpu.validate().is_ok());
    }

    /// Host test 10/12: kernel panic — invalid.
    #[test]
    fn test_kernel_panic() {
        check(
            "\
Hardware discovery complete.
Boot shell ready.
[TEST:BEGIN] boot
[TEST:PASS] boot
KERNEL PANIC: null pointer in scheduler
",
            false,
            Some("fatal"),
        );
    }

    /// Host test 11/12: timeout (boot ok, test begun but never finished, no
    /// suite-complete) — invalid.
    #[test]
    fn test_timeout_log() {
        check(
            "\
Hardware discovery complete.
Boot shell ready.
[TEST:BEGIN] boot
[TEST:PASS] boot
[TEST:BEGIN] ring3_entry
",
            false,
            Some("unfinished"),
        );
    }

    /// Host test 12/12: missing QEMU — resolution fails cleanly.
    #[test]
    fn test_missing_qemu() {
        let res = qemu::resolve_qemu(None, None, |_| None);
        assert!(matches!(res, Err(qemu::QemuError::BinaryNotFound)));
    }

    // ------------------------------------------------- Gate D: log integrity

    /// A log whose final line is cut short cannot pass, even when every marker
    /// it did emit was a PASS and the suite-complete line is present.
    #[test]
    fn test_truncated_log_cannot_pass_even_with_suite_complete() {
        let mut report = parse_serial_log_text(PASS_LOG, None);
        assert!(report.validate().is_ok());

        report.truncated_log = true;
        let err = report.validate().unwrap_err();
        assert!(err.contains("truncated"), "unexpected reason: {err}");
    }

    /// QEMU reporting a failed status is a clause of the contract, not a line
    /// beside it: the very markers that pass over a clean exit must be refused
    /// over an unclean one.
    #[test]
    fn an_unclean_qemu_exit_cannot_pass_even_with_a_clean_log() {
        let mut report = parse_serial_log_text(PASS_LOG, None);
        assert!(report.validate().is_ok());

        report.qemu_exit = Some("exit code 1".to_string());
        report.qemu_exit_unclean = true;
        let err = report.validate().unwrap_err();
        assert!(
            err.contains("qemu exited uncleanly") && err.contains("exit code 1"),
            "the refusal has to name the status it read; got {err}"
        );
    }

    /// The fold reads uncleanliness off a reaped status, and off the `Exited`
    /// variant alone. A real process stands in for QEMU because `ExitStatus`
    /// has no portable constructor — the clause under test is which variant and
    /// which status the fold believes, not what QEMU was.
    ///
    /// `/bin/sh` rather than `/bin/true`: this host ships neither `true` nor
    /// `false` as an executable (they are shell built-ins), so spawning them
    /// here fails with `NotFound` and the control would be measuring the host
    /// instead of the fold.
    #[test]
    fn the_fold_reads_uncleanliness_only_from_a_natural_exit() {
        let status_of = |code: &str| {
            std::process::Command::new("/bin/sh")
                .args(["-c", &format!("exit {code}")])
                .status()
                .unwrap_or_else(|err| panic!("run /bin/sh -c 'exit {code}': {err}"))
        };
        let clean = status_of("0");
        let dirty = status_of("7");
        assert!(
            !RunOutcome::Exited { status: clean }.is_unclean_exit(),
            "a zero status must read as clean"
        );
        assert!(
            RunOutcome::Exited { status: dirty }.is_unclean_exit(),
            "a nonzero status must read as unclean"
        );
        assert!(
            !RunOutcome::MarkerMatch.is_unclean_exit(),
            "a run the harness terminated has an unexamined status, so the fold must \
             not report it either way"
        );
    }

    /// The suite total folds the boot path's self-checks into `passed=`, so the
    /// artifact has to name which verdicts those were instead of leaving the
    /// total ambiguous between setup checks and test cases.
    #[test]
    fn the_split_names_the_boot_path_checks_the_suite_total_folds() {
        let log = "\
Hardware discovery complete.
Boot shell ready.
[TEST:BEGIN] smp
[TEST:PASS] smp
[TEST:BEGIN] apic
[TEST:PASS] apic
[TEST:BEGIN] kbd.self_check
[TEST:PASS] kbd.self_check
[TEST:BEGIN] boot
[TEST:PASS] boot
[TEST:BEGIN] ring3_entry
[TEST:PASS] ring3_entry
[TEST:SUITE_COMPLETE] passed=5 failed=0
";
        let report = parse_serial_log_text(log, None);
        assert!(
            report.validate().is_ok(),
            "totals that fold the three setup checks must reconcile: {:?}",
            report.validate()
        );
        let (setup, cases) = report.verdict_split().expect("the seam was printed");
        assert_eq!(
            setup
                .iter()
                .map(TestReport::result_name)
                .collect::<Vec<_>>()
                .join(","),
            "smp,apic,kbd.self_check"
        );
        assert_eq!(
            cases
                .iter()
                .map(TestReport::result_name)
                .collect::<Vec<_>>()
                .join(","),
            "boot,ring3_entry"
        );

        // The defect this census prices: a total that accounts for the battery
        // but omits a setup check the boot path already printed.
        let short = log.replace("passed=5", "passed=4");
        let err = parse_serial_log_text(&short, None).validate().unwrap_err();
        assert!(
            err.contains("reported passed=4") && err.contains("observed passed=5"),
            "the mismatch has to name both sides; got {err}"
        );

        let config = QemuConfig::default();
        let meta = artifact_metadata("split", &report, &config, None, None);
        assert!(
            meta.contains(
                "verdict_split=setup_checks=3 setup_names=[smp,apic,kbd.self_check] \
                 battery_verdicts=2 seam=observed"
            ),
            "the rendered artifact has to carry the split it computed; got\n{meta}"
        );
    }

    /// No seam, no split: the artifact refuses to report a setup half it never
    /// saw instead of printing the zero it would otherwise fall back to.
    #[test]
    fn the_split_reports_nothing_when_the_seam_was_never_printed() {
        let report = parse_serial_log_text(
            "\
Hardware discovery complete.
Boot shell ready.
[TEST:BEGIN] smp
[TEST:PASS] smp
",
            None,
        );
        assert!(
            report.verdict_split().is_none(),
            "a log that never printed the battery's first verdict has no split to report"
        );
        let config = QemuConfig::default();
        let meta = artifact_metadata("no-seam", &report, &config, None, None);
        assert!(
            meta.contains("verdict_split=not established"),
            "the artifact must say the split was not established; got\n{meta}"
        );
    }

    /// The runner's own validation is what `run_tests` trusts: a stale or
    /// foreign log has no path through `load_serial_log`.
    #[test]
    fn test_stale_log_is_rejected_before_parsing() {
        let root = crate::run::temp_base().join(format!(
            "aios-runner-stale-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let run = run::RunContext::create_in(&root).expect("run context");

        // A log that predates the run by an hour: a leftover from another run.
        use std::os::unix::ffi::OsStrExt;
        std::fs::write(run.serial_log(), PASS_LOG).unwrap();
        let backdated = std::time::SystemTime::now() - Duration::from_secs(3_600);
        let secs = backdated
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as libc::time_t;
        let times = [libc::timeval {
            tv_sec: secs,
            tv_usec: 0,
        }; 2];
        let c_path = std::ffi::CString::new(run.serial_log().as_os_str().as_bytes()).unwrap();
        unsafe {
            libc::utimes(c_path.as_ptr(), times.as_ptr());
        }

        match run::load_serial_log(&run) {
            Err(run::ArtifactProblem::Stale { age, .. }) => {
                assert!(age > Duration::from_secs(3_000));
            }
            other => panic!("expected a stale log, got {other:?}"),
        }

        std::fs::remove_dir_all(&root).ok();
    }

    /// A log belonging to a different run is never accepted, even when it is a
    /// perfect passing log.
    #[test]
    fn test_another_runs_log_is_rejected() {
        let root = crate::run::temp_base().join(format!(
            "aios-runner-foreign-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let mine = run::RunContext::create_in(&root).expect("mine");
        let theirs = run::RunContext::create_in(&root).expect("theirs");
        std::fs::write(theirs.serial_log(), PASS_LOG).unwrap();

        assert!(matches!(
            run::load_serial_log(&mine),
            Err(run::ArtifactProblem::Missing { .. })
        ));
        assert!(matches!(
            run::verify_artifact(&theirs.serial_log(), &mine),
            Err(run::ArtifactProblem::Foreign { .. })
        ));

        std::fs::remove_dir_all(&root).ok();
    }

    /// An empty serial log (QEMU died before writing anything) is a hard
    /// failure, not "0 tests, therefore fine".
    #[test]
    fn test_empty_serial_log_is_rejected() {
        let root = crate::run::temp_base().join(format!(
            "aios-runner-empty-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let run = run::RunContext::create_in(&root).expect("run context");
        std::fs::write(run.serial_log(), "").unwrap();

        assert!(matches!(
            run::load_serial_log(&run),
            Err(run::ArtifactProblem::Empty { .. })
        ));
        std::fs::remove_dir_all(&root).ok();
    }

    // --------------------------------------------------------- provenance

    /// Every failed run must carry branch/commit/dirty evidence next to the
    /// preserved serial log.
    #[test]
    fn test_artifact_metadata_records_provenance() {
        let config = QemuConfig {
            cpus: 4,
            timeout_secs: Some(60),
            ..Default::default()
        };
        let mut report = parse_serial_log_text(PASS_LOG, None);
        report.run_id = Some("aios-run-deadbeef-1-0".to_string());
        report.git = Some(crate::metadata::git_state().clone());

        let meta = artifact_metadata("failed", &report, &config, None, None);
        assert!(meta.contains("label=failed"), "{meta}");
        assert!(meta.contains("run_id=aios-run-deadbeef-1-0"), "{meta}");
        assert!(meta.contains("git_branch="), "{meta}");
        assert!(meta.contains("git_commit="), "{meta}");
        assert!(meta.contains("git_dirty="), "{meta}");
        assert!(meta.contains("cpus=4"), "{meta}");
        assert!(meta.contains("timeout_secs=60"), "{meta}");
        assert!(meta.contains("validation=PASS"), "{meta}");

        // A failing run records why it failed.
        report.fatal_error = Some("KERNEL PANIC: boom".to_string());
        let meta = artifact_metadata("failed", &report, &config, None, None);
        assert!(meta.contains("validation=FAIL"), "{meta}");
        assert!(meta.contains("KERNEL PANIC: boom"), "{meta}");
    }

    /// A preserved failure has to name the disk image and the firmware
    /// variables that produced it, not just the log it printed: those are the
    /// inputs that make it reproducible.
    #[test]
    fn test_artifact_metadata_names_the_runs_mutable_state() {
        let root = crate::run::temp_base().join(format!(
            "aios-meta-state-{}-{}",
            std::process::id(),
            now_stamp()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let run = run::RunContext::create_in(&root).expect("run context");
        std::fs::write(run.disk_image(), "disk").unwrap();
        std::fs::write(run.ovmf_vars(), "vars").unwrap();

        let report = TestReport::default();
        let config = QemuConfig::default();
        let meta = artifact_metadata("failed", &report, &config, Some(&run), None);

        assert!(
            meta.contains(&format!("run_dir={}", run.dir().display())),
            "{meta}"
        );
        assert!(
            meta.contains(&format!(
                "disk_image={} (4 bytes)",
                run.disk_image().display()
            )),
            "{meta}"
        );
        assert!(
            meta.contains(&format!(
                "firmware_vars={} (4 bytes)",
                run.ovmf_vars().display()
            )),
            "{meta}"
        );
        std::fs::remove_dir_all(&root).ok();
    }

    /// The sidecar records where the copied state went, so a CI job that only
    /// collects `artifacts/baselines` can still find it.
    #[test]
    fn test_artifact_metadata_records_the_preserved_state_path() {
        let state = std::path::Path::new("/tmp/aios-state/aios-failed-1-2.run");
        let meta = artifact_metadata(
            "failed",
            &TestReport::default(),
            &QemuConfig::default(),
            None,
            Some(state),
        );
        assert!(
            meta.contains("preserved_state=/tmp/aios-state/aios-failed-1-2.run"),
            "{meta}"
        );
    }

    /// The copied state is everything except the bulky disk image, whose
    /// preserved path is recorded instead.
    #[test]
    fn test_preserve_run_state_copies_everything_but_the_disk_image() {
        let root = crate::run::temp_base().join(format!(
            "aios-preserve-state-{}-{}",
            std::process::id(),
            now_stamp()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let run = run::RunContext::create_in(&root).expect("run context");
        run.record("validation.txt", "verdict\n").unwrap();
        std::fs::write(run.disk_image(), vec![0u8; 4096]).unwrap();
        std::fs::write(run.ovmf_vars(), "vars").unwrap();
        std::fs::write(run.scratch_image(), vec![0u8; 512]).unwrap();

        let dest = root.join("preserved.run");
        let copied = preserve_run_state_into(&run, &dest).expect("preserve state");

        assert!(
            copied.join("ovmf-vars.fd").is_file(),
            "firmware vars not preserved"
        );
        assert!(
            copied.join("scratch.img").is_file(),
            "scratch disk not preserved"
        );
        assert!(
            copied.join("validation.txt").is_file(),
            "verdict not preserved"
        );
        assert!(
            copied.join("manifest.txt").is_file(),
            "manifest not preserved"
        );
        assert!(
            !copied.join("disk.img").exists(),
            "a 48 MiB disk image must not be copied per failure"
        );
        std::fs::remove_dir_all(&root).ok();
    }

    /// A log cut off mid-line cannot certify a run, *even when* the partial
    /// tail contains the suite-complete marker: the guest was killed while
    /// reporting success, so the report is not necessarily complete.
    ///
    /// The truncation rule used to be skipped when the suite had completed,
    /// which let exactly that log pass. `validate()` has always rejected a
    /// truncated report, so the two disagreed, and the disagreement was a
    /// silent pass.
    #[test]
    fn test_a_truncated_log_cannot_pass_even_with_suite_complete() {
        let mut report = parse_serial_log_text(PASS_LOG, None);
        assert!(report.validate().is_ok());

        apply_truncation(&mut report, true);
        assert!(report.truncated_log);
        let err = report.validate().unwrap_err();
        assert!(err.contains("truncated"), "unexpected reason: {err}");

        // A log that ends on a newline is not truncated, and still passes.
        let mut whole = parse_serial_log_text(PASS_LOG, None);
        apply_truncation(&mut whole, false);
        assert!(!whole.truncated_log);
        assert!(whole.validate().is_ok());
    }

    /// A firmware stall turns an anonymous timeout into a diagnosis, and the
    /// run can never pass.
    #[test]
    fn test_firmware_stall_cannot_pass() {
        let mut report = parse_serial_log_text("", None);
        assert!(report.validate().is_err());

        report.firmware_stalled = true;
        assert!(report.validate().is_err());
        assert!(report.firmware_stalled);
    }

    /// Two runs of the same parser share no state: parsing is pure.
    #[test]
    fn test_parsing_is_pure() {
        let a = parse_serial_log_text(PASS_LOG, None);
        let b = parse_serial_log_text(PASS_LOG, None);
        assert_eq!(a.pass_count(), b.pass_count());
        assert_eq!(a.boot_ok, b.boot_ok);
        assert_eq!(a.suite_complete, b.suite_complete);
    }

    /// A filter narrows completion tracking, not accounting: every emitted
    /// result is still counted, so a filtered run still reconciles against the
    /// kernel's own `[TEST:SUITE_COMPLETE]` totals.
    #[test]
    fn test_filter_narrows_tracking_not_accounting() {
        let report = parse_serial_log_text(PASS_LOG, Some("ring3"));
        assert_eq!(report.pass_count(), 2, "a filter must not drop results");
        assert!(report.validate().is_ok());
    }

    /// A filtered test that never finishes is still reported as a timeout.
    #[test]
    fn test_filter_still_reports_an_unfinished_matching_test() {
        let log = "\
Hardware discovery complete.
Boot shell ready.
[TEST:BEGIN] boot
[TEST:PASS] boot
[TEST:BEGIN] ring3_entry
";
        let report = parse_serial_log_text(log, Some("ring3"));
        assert_eq!(report.timeout_count(), 1);
        assert!(report.validate().is_err());
    }

    /// A filter that matches no test at all is an error, not a narrower run.
    #[test]
    fn test_filter_matching_nothing_is_an_error() {
        let report = parse_serial_log_text(PASS_LOG, Some("does-not-exist"));
        assert!(report.validate().is_err());
        let err = report.validate().unwrap_err();
        assert!(err.contains("matched no test"), "unexpected reason: {err}");
    }

    /// With no markers at all, a non-matching filter is reported by the usual
    /// "no test results"/"no boot marker" checks instead.
    #[test]
    fn test_filter_on_a_markerless_log_reports_the_real_problem() {
        let report = parse_serial_log_text("no markers here\n", Some("smp"));
        assert!(!report.boot_ok);
        assert!(report.results.is_empty());
        assert!(report.validate().is_err());
    }

    // ---- marker lifecycle: an outcome has to have a window ----
    //
    // The suite-complete totals the kernel prints are only as honest as the
    // markers behind them. These fixtures keep the totals *reconciled* on
    // purpose: each log reports exactly the number of outcomes the parser
    // observed, so the rejection below can only have come from the lifecycle
    // check and not from an arithmetic mismatch.

    /// A terminal marker for a name that never opened a window is an orphan,
    /// not a pass: nothing bounded when it ran, and a run can carry one to a
    /// green total.
    #[test]
    fn test_outcome_without_a_begin_window_is_rejected() {
        let log = "\
Hardware discovery complete.
Type 'help' at the aios> prompt. Boot shell ready.
[TEST:BEGIN] boot
[TEST:PASS] boot
[TEST:PASS] ghost
[TEST:SUITE_COMPLETE] passed=2 failed=0
";
        let report = parse_serial_log_text(log, None);
        let err = report.validate().unwrap_err();
        assert!(
            err.contains("orphan outcome") && err.contains("ghost"),
            "expected the orphan to be named, got {err}"
        );
        assert_eq!(
            report.pass_count(),
            2,
            "the orphan is still reported as emitted"
        );
    }

    /// The same for a skip: a skipped test is a claim about a test, so it has
    /// to have begun.
    #[test]
    fn test_skip_without_a_begin_window_is_rejected() {
        let log = "\
Hardware discovery complete.
Type 'help' at the aios> prompt. Boot shell ready.
[TEST:BEGIN] boot
[TEST:PASS] boot
[TEST:SKIP] ghost reason=\"device not present\"
[TEST:SUITE_COMPLETE] passed=1 failed=0
";
        let report = parse_serial_log_text(log, None);
        let err = report.validate().unwrap_err();
        assert!(
            err.contains("orphan outcome") && err.contains("SKIP] ghost"),
            "expected the orphan skip to be named, got {err}"
        );
    }

    /// One test claiming two outcomes is worse than one claiming none: the
    /// totals can still add up while the verdict is undefined.
    #[test]
    fn test_conflicting_terminal_outcomes_are_rejected() {
        let log = "\
Hardware discovery complete.
Type 'help' at the aios> prompt. Boot shell ready.
[TEST:BEGIN] boot
[TEST:PASS] boot
[TEST:BEGIN] ring3_entry
[TEST:PASS] ring3_entry
[TEST:FAIL] ring3_entry reason=\"late doubt\"
[TEST:SUITE_COMPLETE] passed=1 failed=1
";
        let report = parse_serial_log_text(log, None);
        let err = report.validate().unwrap_err();
        assert!(
            err.contains("contradicts its first terminal marker") && err.contains("ring3_entry"),
            "expected the contradiction to be named, got {err}"
        );
    }

    /// Two passes for one name is the same defect in the harmless-looking
    /// direction: the count grows and nothing else complains.
    #[test]
    fn test_duplicate_pass_for_one_test_is_rejected() {
        let log = "\
Hardware discovery complete.
Type 'help' at the aios> prompt. Boot shell ready.
[TEST:BEGIN] boot
[TEST:PASS] boot
[TEST:PASS] boot
[TEST:SUITE_COMPLETE] passed=2 failed=0
";
        let report = parse_serial_log_text(log, None);
        let err = report.validate().unwrap_err();
        assert!(err.contains("contradicts"), "got {err}");
    }

    /// A filter excludes names from *window tracking*, not from accounting.
    /// The outcomes of excluded tests are still counted, so they must not be
    /// read as orphans -- this is the false-positive the check has to avoid.
    #[test]
    fn test_filter_does_not_invent_orphan_failures() {
        let report = parse_serial_log_text(PASS_LOG, Some("ring3"));
        assert!(
            report.fatal_error.is_none(),
            "a filtered run called an excluded outcome an orphan: {:?}",
            report.fatal_error
        );
        assert_eq!(report.pass_count(), 2);
        assert!(report.validate().is_ok(), "{:?}", report.validate());
    }

    /// ...and the check still bites for the names a filtered run does track,
    /// naming the tracked orphan rather than the excluded outcome.
    #[test]
    fn test_filter_reports_an_orphan_for_a_tracked_name_only() {
        let log = "\
Hardware discovery complete.
Type 'help' at the aios> prompt. Boot shell ready.
[TEST:BEGIN] boot
[TEST:PASS] boot
[TEST:PASS] ring3_orphan
[TEST:SUITE_COMPLETE] passed=2 failed=0
";
        let report = parse_serial_log_text(log, Some("ring3"));
        let err = report.validate().unwrap_err();
        assert!(
            err.contains("ring3_orphan") && err.contains("orphan outcome"),
            "expected the tracked orphan, got {err}"
        );
        assert!(
            !err.contains("boot"),
            "the excluded name must not be reported as an orphan: {err}"
        );
    }

    /// `smp` prints its stage-3 verdict inside the details of its own PASS
    /// line, and emits that line with `verdict=0` when the checks failed. The
    /// kernel counts it as a pass, so the totals reconcile and only the
    /// marker's own field says otherwise.
    #[test]
    fn test_pass_marker_with_a_failed_verdict_in_its_details_is_rejected() {
        let template = "\
Hardware discovery complete.
Type 'help' at the aios> prompt. Boot shell ready.
[TEST:BEGIN] smp
[TEST:PASS] smp cpus=8 verdict=%s
[TEST:SUITE_COMPLETE] passed=1 failed=0
";
        let red = parse_serial_log_text(&template.replace("%s", "0"), None);
        let err = red.validate().unwrap_err();
        assert!(
            err.contains("verdict=0") && err.contains("says pass"),
            "expected the contradicted verdict, got {err}"
        );

        // Positive control: the same log with the verdict the checks set.
        let green = parse_serial_log_text(&template.replace("%s", "1"), None);
        assert!(
            green.validate().is_ok(),
            "verdict=1 must stay green: {:?}",
            green.validate()
        );
    }

    /// Prove two consecutive harness runs get unique log paths and no leaked
    /// QEMU child. Exercise the full launch/monitor/terminate/reap path using a
    /// stub "QEMU" binary so no real hypervisor is required.
    #[test]
    #[ignore = "live: needs target/disk.img + OVMF; run with --ignored --test-threads=1"]
    fn test_run_harness_twice_unique_logs_no_leak() {
        require_live_prerequisites();

        let stub = stub_qemu();
        assert!(stub.is_file(), "stub qemu missing at {}", stub.display());

        // The QEMU env var is consulted first, so point it at the stub and
        // run this single test in isolation.
        let _env = with_stub_qemu(&stub);

        let cfg = qemu::QemuConfig {
            cpus: 1,
            memory_mb: 2048,
            machine: "pc".to_string(),
            display: qemu::DisplayMode::Headless,
            virtio_block: false,
            virtio_net: false,
            virtio_fatfs: false,
            virtio_fatfs_rw: false,
            virtio_exfat: false,
            virtio_exfat_rw: false,
            edu: false,
            pci_testdev: false,
            amd_gfx_standin: false,
            nv_gsp_standin: false,
            iommu: false,
            amd_iommu: false,
            vfio_bdf: None,
            accel: qemu::Accel::Tcg,
            cpu_model: None,
            scratch_mb: 16,
            serial_log: None,
            timeout_secs: Some(15),
            expected_tests: Some(2),
            boot_desktop: false,
        };

        let r1 = run_tests(&cfg, None, false).expect("first run should complete");
        let r2 = run_tests(&cfg, None, false).expect("second run should complete");

        assert!(r1.validate().is_ok(), "run 1 invalid: {r1:?}");
        assert!(r2.validate().is_ok(), "run 2 invalid: {r2:?}");
        assert_eq!(r1.pass_count(), 2);
        assert_eq!(r2.pass_count(), 2);

        // Unique, isolated serial logs — never reusing the same file.
        let p1 = r1.log_path.clone().expect("log path recorded");
        let p2 = r2.log_path.clone().expect("log path recorded");
        assert_ne!(p1, p2, "serial logs must be unique per run");

        // No stub/vm processes left behind.
        let leaked = std::process::Command::new("pgrep")
            .args(["-f", "qemu-stub.sh"])
            .output();
        if let Ok(out) = leaked {
            assert!(
                out.stdout.is_empty(),
                "leaked qemu-stub processes: {}",
                String::from_utf8_lossy(&out.stdout)
            );
        }
    }

    #[test]
    #[ignore = "live: needs target/disk.img + OVMF; run with --ignored --test-threads=1"]
    fn interrupted_writer_without_sync_preserves_failure_report() {
        require_live_prerequisites();
        let _env = with_stub_qemu(&stub_qemu());
        let outdir = crate::build::project_root().join("target").join(format!(
            "interrupted-no-sync-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let report = crate::interrupted_write::live_interrupted_write(&outdir, 2).unwrap();
        assert!(report.writer_boot_ok);
        assert!(!report.interruption_point_reached);
        assert!(!report.verifier_booted_same_bytes);
        assert!(!report.experiment_succeeded());
        // The stub writer never shows the sync marker and the coordinator never
        // reads a volume, so the verdict is indeterminate: "missing" used to
        // claim an absent /SLOW.TXT that in this run nobody looked for.
        assert_eq!(report.outcome, "indeterminate");
        assert!(report.validate().is_ok(), "{:?}", report.validate());
        assert_eq!(
            std::fs::read_to_string(outdir.join("recovery-report.txt")).unwrap(),
            crate::interrupted_write::render_recovery_report(&report)
        );
        assert!(crate::interrupted_write::live_interrupted_write(&outdir, 2).is_err());
    }

    fn stub_qemu() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("tests/qemu-stub.sh")
    }

    fn stub_qemu_named(name: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("tests")
            .join(name)
    }

    /// Restore the QEMU-resolution variables a live test overrides.
    ///
    /// The live tests repoint `$QEMU` at a stub binary *in the same process
    /// that runs every other test*. A test that panics between `set_var` and
    /// `remove_var` would leave the stub installed, so every later test would
    /// resolve "QEMU" to a script that writes a canned passing log — turning
    /// a real failure into an inexplicable pass. The guard restores the
    /// previous values on drop, so even a panicking test cannot poison the
    /// rest of the suite.
    struct EnvGuard {
        saved: Vec<(String, Option<String>)>,
    }

    impl EnvGuard {
        fn swap(vars: &[&str]) -> Self {
            let saved = vars
                .iter()
                .map(|name| ((*name).to_string(), std::env::var(name).ok()))
                .collect();
            Self { saved }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (name, value) in &self.saved {
                match value {
                    Some(value) => std::env::set_var(name, value),
                    None => std::env::remove_var(name),
                }
            }
        }
    }

    /// Point the QEMU resolver at `stub` until the returned guard is dropped.
    fn with_stub_qemu(stub: &Path) -> EnvGuard {
        let guard = EnvGuard::swap(&["QEMU", "QEMU_FALLBACK"]);
        std::env::set_var("QEMU", stub);
        std::env::remove_var("QEMU_FALLBACK");
        guard
    }

    /// Assert the prerequisites, naming whichever one is missing.
    ///
    /// These tests are `#[ignore]`d precisely so they run *only* when an
    /// operator (or `make test-live`) explicitly asks for them. Once asked
    /// for, absent prerequisites are a failure rather than a skip: a test
    /// that returns early still reports `ok`, so four silently skipped live
    /// tests are indistinguishable from four that actually launched a guest.
    fn require_live_prerequisites() {
        let root = crate::build::project_root();
        let disk = crate::provenance::ArtifactPaths::resolve(&root).disk_image;
        assert!(
            disk.exists(),
            "requires {}; run `cargo xtask build` first",
            disk.display()
        );
        assert!(
            qemu::find_ovmf_available().is_some(),
            "requires OVMF firmware (code.fd + vars.fd); set OVMF_DIR or unpack an \
             edk2 release under $AIOS_TOOLS"
        );
    }

    /// Configuration for a live run driven by `stub`.
    ///
    /// The budget is pinned: a stub test needs a number small enough to keep
    /// the suite fast, and the whole point of the pin is that the harness
    /// honours it exactly. The two stubs that demonstrate the budget model
    /// (silent vs progressing) use [`live_config_unpinned`] instead.
    fn live_config(timeout_secs: u64) -> qemu::QemuConfig {
        qemu::QemuConfig {
            timeout_secs: Some(timeout_secs),
            ..live_config_unpinned()
        }
    }

    /// A live configuration with no pinned budget, so the derived model
    /// applies exactly as it does for a real suite run.
    fn live_config_unpinned() -> qemu::QemuConfig {
        qemu::QemuConfig {
            cpus: 1,
            memory_mb: 512,
            machine: "pc".to_string(),
            display: qemu::DisplayMode::Headless,
            virtio_block: false,
            virtio_net: false,
            virtio_fatfs: false,
            virtio_fatfs_rw: false,
            virtio_exfat: false,
            virtio_exfat_rw: false,
            edu: false,
            pci_testdev: false,
            amd_gfx_standin: false,
            nv_gsp_standin: false,
            iommu: false,
            amd_iommu: false,
            vfio_bdf: None,
            accel: qemu::Accel::Tcg,
            cpu_model: None,
            scratch_mb: 1,
            serial_log: None,
            timeout_secs: None,
            expected_tests: Some(2),
            boot_desktop: false,
        }
    }

    /// Gate D, end to end: a log that claims `passed=2 failed=0` but was not
    /// written by this run must fail the run, not pass it.
    ///
    /// The stub writes a perfect passing log and backdates it to 2020, so the
    /// only way to catch it is the artifact freshness check.
    #[test]
    #[ignore = "live: needs target/disk.img + OVMF; run with --ignored --test-threads=1"]
    fn test_stale_log_cannot_pass_end_to_end() {
        require_live_prerequisites();
        let stub = stub_qemu_named("qemu-stub-stale.sh");
        assert!(stub.is_file(), "stub missing at {}", stub.display());
        let _env = with_stub_qemu(&stub);

        let report = run_tests(&live_config(8), None, false).expect("run should complete");

        assert!(
            report.has_failures(),
            "a stale log passed the run: {report:?}"
        );
        let err = report.validate().unwrap_err();
        assert!(
            err.contains("serial log unusable") || err.contains("predates this run"),
            "unexpected failure reason: {err}"
        );
        // The stale log's PASS markers must not have been counted.
        assert_eq!(
            report.pass_count(),
            0,
            "stale results were parsed: {report:?}"
        );
    }

    /// Gate D, end to end: a log cut off mid-line with the suite unfinished
    /// must fail, even though every marker it contains says PASS.
    #[test]
    #[ignore = "live: needs target/disk.img + OVMF; run with --ignored --test-threads=1"]
    fn test_incomplete_log_cannot_pass_end_to_end() {
        require_live_prerequisites();
        let stub = stub_qemu_named("qemu-stub-incomplete.sh");
        assert!(stub.is_file(), "stub missing at {}", stub.display());
        let _env = with_stub_qemu(&stub);

        let report = run_tests(&live_config(3), None, false).expect("run should complete");

        assert!(
            report.has_failures(),
            "an incomplete log passed the run: {report:?}"
        );
        let err = report.validate().unwrap_err();
        assert!(
            err.contains("timed out") || err.contains("truncated"),
            "unexpected failure reason: {err}"
        );
        assert!(
            !report.suite_complete,
            "suite-complete was reported for an incomplete log"
        );
    }

    /// Gate D, end to end: a log from *outside* the run directory cannot
    /// certify a run, even though it is brand new, complete, and claims
    /// `passed=2 failed=0`.
    ///
    /// The stub redirects the run's own serial path onto a foreign file,
    /// which is the shape of a shared or reused serial path. Nothing about
    /// the content is wrong, so only the provenance check can catch it.
    #[test]
    #[ignore = "live: needs target/disk.img + OVMF; run with --ignored --test-threads=1"]
    fn test_foreign_log_cannot_pass_end_to_end() {
        require_live_prerequisites();
        let stub = stub_qemu_named("qemu-stub-foreign.sh");
        assert!(stub.is_file(), "stub missing at {}", stub.display());
        let _env = with_stub_qemu(&stub);

        // Start from no foreign log, so a rejection cannot be a leftover.
        let foreign = crate::run::temp_base().join("aios-foreign-serial.log");
        let _ = fs::remove_file(&foreign);

        let report = run_tests(&live_config(8), None, false).expect("run should complete");

        assert!(
            report.has_failures(),
            "a foreign log passed the run: {report:?}"
        );
        let err = report.validate().unwrap_err();
        assert!(
            err.contains("does not belong to run"),
            "unexpected failure reason: {err}"
        );
        // The foreign log's PASS markers must not have been counted.
        assert_eq!(
            report.pass_count(),
            0,
            "foreign results were parsed: {report:?}"
        );

        let _ = fs::remove_file(&foreign);
    }

    /// A log cut off on a *success* cannot certify a run.
    ///
    /// The stub writes a perfect passing log whose final line — the
    /// suite-complete marker — has no newline, so the guest was killed while
    /// reporting success. Nothing in the log says FAIL; the only thing wrong
    /// with it is that it ends mid-line. The harness must still refuse it.
    #[test]
    #[ignore = "live: needs target/disk.img + OVMF; run with --ignored --test-threads=1"]
    fn test_a_truncated_success_cannot_pass_end_to_end() {
        require_live_prerequisites();
        let stub = stub_qemu_named("qemu-stub-truncated-complete.sh");
        assert!(stub.is_file(), "stub missing at {}", stub.display());
        let _env = with_stub_qemu(&stub);

        let report = run_tests(&live_config(8), None, false).expect("run should complete");

        assert!(
            report.has_failures(),
            "a truncated log passed the run: {report:?}"
        );
        assert!(
            report.truncated_log,
            "truncation was not recorded: {report:?}"
        );
        let err = report.validate().unwrap_err();
        assert!(
            err.contains("truncated"),
            "unexpected failure reason: {err}"
        );
        // ...even though the guest said it had finished and passed everything.
        assert!(
            report.suite_complete,
            "the stub's marker should be parsed: {report:?}"
        );
        assert_eq!(report.pass_count(), 2);
    }

    /// A guest that stops talking is a hang, and must be failed — and
    /// diagnosed — by the inactivity clock rather than by the total budget.
    ///
    /// The stub prints a boot banner and then nothing at all, so there is no
    /// marker, no progress and no ambiguity: it is the case a flat timeout gets
    /// right, and the progress-aware model must keep getting right.
    #[test]
    #[ignore = "live: needs target/disk.img + OVMF; run with --ignored --test-threads=1"]
    fn test_a_hung_guest_fails_and_is_diagnosed() {
        require_live_prerequisites();
        let stub = stub_qemu_named("qemu-stub-hung.sh");
        assert!(stub.is_file(), "stub missing at {}", stub.display());
        let _env = with_stub_qemu(&stub);

        // The inactivity clock has to be strictly the shorter of the two, or
        // the test cannot tell the two apart: a 10s silence inside a 25s total
        // budget is unambiguously a hang, not an exhausted budget.
        let _env_inactivity = EnvGuard::swap(&["AIOS_INACTIVITY_SECS"]);
        std::env::set_var("AIOS_INACTIVITY_SECS", "10");
        let config = live_config(25);
        assert_eq!(config.budget().total.as_secs(), 25);
        assert_eq!(config.budget().inactivity.as_secs(), 10);

        let report = run_tests(&config, None, false).expect("run should complete");

        assert!(
            report.has_failures(),
            "a hung guest passed the run: {report:?}"
        );
        let diagnosis = report.timeout.clone().expect("a timeout must be diagnosed");
        assert_eq!(
            diagnosis.reason,
            TimeoutReason::Inactivity,
            "a silent guest must be killed by the inactivity clock, not the total: {diagnosis:?}"
        );
        // Nothing was ever emitted, so there is no test to name — and the
        // report has to say so rather than inventing one.
        assert_eq!(diagnosis.running, None, "{diagnosis:?}");
        assert_eq!(diagnosis.completed, 0);
        assert!(
            diagnosis.since_progress >= Duration::from_secs(9),
            "the guest should have been silent for the whole budget: {diagnosis:?}"
        );
        // Killed for being silent well before the total was exhausted: that is
        // the difference between a diagnosis and a backstop.
        assert!(
            diagnosis.elapsed < Duration::from_secs(20),
            "the guest should have been killed long before the 25s total: {diagnosis:?}"
        );

        let err = report.validate().unwrap_err();
        assert!(
            err.contains("timed out"),
            "unexpected failure reason: {err}"
        );
        // The fatal error, the console and the sidecar must all carry the
        // diagnosis: a timeout that only says "timed out" is not diagnosable
        // after the run is over.
        let text = diagnosis.describe();
        assert!(
            text.contains("no serial progress for"),
            "unexpected diagnosis: {text}"
        );
        assert!(
            report
                .fatal_error
                .as_deref()
                .unwrap_or_default()
                .contains(&text),
            "the fatal error must carry the diagnosis: {report:?}"
        );
    }

    /// A guest that is slow but keeps talking must not be killed.
    ///
    /// The stub emits a marker every `$AIOS_STUB_DELAY` seconds and finishes in
    /// about `delay * tests` seconds — deliberately longer than the 30s flat
    /// timeout the harness used to apply, which failed a healthy 47-test suite
    /// at test 21. Every marker it emits is a PASS, so the only thing that can
    /// fail this run is the clock.
    #[test]
    #[ignore = "live: needs target/disk.img + OVMF; run with --ignored --test-threads=1"]
    fn test_a_slow_but_progressing_guest_passes() {
        require_live_prerequisites();
        let stub = stub_qemu_named("qemu-stub-slow.sh");
        assert!(stub.is_file(), "stub missing at {}", stub.display());
        let _env = with_stub_qemu(&stub);

        // 12s per test is the default pace: slow enough that the run outlives
        // the old flat 30s constant, fast enough for a test suite. Set
        // AIOS_STUB_DELAY to model a slower host (e.g. 36 for a host ~3x
        // slower than this one) and the same assertions still have to hold.
        let _delay_guard = EnvGuard::swap(&["AIOS_STUB_DELAY", "AIOS_STUB_TESTS"]);
        let delay = match std::env::var("AIOS_STUB_DELAY")
            .ok()
            .and_then(|value| value.trim().parse::<u64>().ok())
            .filter(|delay| *delay > 0)
        {
            Some(delay) => delay,
            None => {
                std::env::set_var("AIOS_STUB_DELAY", "12");
                12
            }
        };
        let tests = 4u64;
        std::env::set_var("AIOS_STUB_TESTS", tests.to_string());

        // Unpinned, so the derived budget and the derived inactivity clock are
        // the ones in force — exactly as for a real suite run.
        let config = qemu::QemuConfig {
            cpus: 1,
            memory_mb: 512,
            machine: "pc".to_string(),
            display: qemu::DisplayMode::Headless,
            virtio_block: false,
            virtio_net: false,
            virtio_fatfs: false,
            virtio_fatfs_rw: false,
            virtio_exfat: false,
            virtio_exfat_rw: false,
            edu: false,
            pci_testdev: false,
            amd_gfx_standin: false,
            nv_gsp_standin: false,
            iommu: false,
            amd_iommu: false,
            vfio_bdf: None,
            accel: qemu::Accel::Tcg,
            cpu_model: None,
            scratch_mb: 1,
            serial_log: None,
            timeout_secs: None,
            expected_tests: Some(tests as u32),
            boot_desktop: false,
        };
        let started = Instant::now();
        let report = run_tests(&config, None, false).expect("run should complete");
        let elapsed = started.elapsed();

        assert!(
            report.timeout.is_none(),
            "a progressing guest was killed by the clock: {report:?}"
        );
        assert!(
            report.validate().is_ok(),
            "a slow-but-progressing guest failed: {report:?}"
        );
        assert_eq!(report.pass_count(), tests as usize);
        // The whole point: it outlives the old flat 30s constant and is still
        // certified.
        assert!(
            elapsed > Duration::from_secs(30),
            "the guest must actually be slower than the old 30s constant (took {elapsed:?})"
        );
        // ...and it is timed, not merely counted.
        assert_eq!(report.timings.len(), tests as usize);
        let slowest = progress::slowest(&report.timings, 1);
        assert!(
            slowest[0].duration >= Duration::from_secs(delay),
            "a {delay}s test was timed at {:?}",
            slowest[0].duration
        );
    }

    /// A passing stub run preserves its log and its provenance sidecar, and
    /// the sidecar names the commit and the run id.
    #[test]
    #[ignore = "live: needs target/disk.img + OVMF; run with --ignored --test-threads=1"]
    fn test_keep_artifacts_writes_log_and_provenance_sidecar() {
        require_live_prerequisites();
        let stub = stub_qemu_named("qemu-stub.sh");
        assert!(stub.is_file(), "stub missing at {}", stub.display());
        let _env = with_stub_qemu(&stub);

        let report = run_tests(&live_config(10), None, true).expect("run should complete");
        assert!(report.validate().is_ok(), "stub run failed: {report:?}");

        // The artifact directory now holds a log and a .log.meta for this run.
        let dir = artifact_dir();
        let entries: Vec<_> = std::fs::read_dir(&dir)
            .expect("artifact dir")
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("meta"))
            .collect();
        assert!(!entries.is_empty(), "no provenance sidecar written");

        let newest = entries
            .into_iter()
            .max_by_key(|p| {
                p.metadata()
                    .and_then(|m| m.modified())
                    .unwrap_or(std::time::UNIX_EPOCH)
            })
            .expect("newest sidecar");
        let meta = std::fs::read_to_string(&newest).expect("read sidecar");
        let run_id = report.run_id.clone().expect("run id");
        assert!(meta.contains(&run_id), "sidecar lacks the run id: {meta}");
        assert!(
            meta.contains("git_commit="),
            "sidecar lacks the commit: {meta}"
        );
        assert!(
            meta.contains("git_dirty="),
            "sidecar lacks dirty state: {meta}"
        );
    }
}
