//! Endurance / failure soak (Checkpoint 5, hardened).
//!
//! A **bounded** repeated-run soak: each iteration boots the full suite in an
//! isolated run, and the run is only green when every iteration
//!
//! * passes the runner's own validation (boot marker, no unfinished/failed
//!   tests, suite-complete marker, reported totals reconcile with observed —
//!   an incomplete test marker therefore fails the run), and
//! * reports a **guest resource summary** that does not *unexplainedly grow*.
//!
//! ## Exactly what a soak measures (inventory)
//!
//! Per iteration, the soak samples, from *that iteration's own serial log*:
//!
//! * halting test accounting — `passed`, `failed`, `skipped`, `timeout`
//!   (distinct categories, never conflated);
//! * the guest IPC suite-end summary (`IPC: N port(s), M pending message(s)`
//!   ...), the established leak signal. `N` is ports *open* at that moment, not
//!   ids ever issued; the retained-slot and issued-id counts the kernel also
//!   prints trail `pending message(s)`, where this parser stops.
//!   `source_guards::the_ipc_summary_line_still_feeds_the_soak_parser` keeps
//!   the two sides from drifting apart;
//! * the storage probe's block counters, where the profile reports them
//!   (`[BLK] devN: sector_size=... sectors=... read_only=... buffers=...`,
//!   `kernel/src/storage/probe.rs`): total sectors and buffer frames across the
//!   profile's virtio-blk devices — a fresh boot must identically re-attach
//!   the same devices, so these are growth-checked like the IPC counters;
//! * the filesystem fixture gate, where the profile carries it (`[FS] devN:
//!   fixture marker ok ...`, `kernel/src/storage/fsprobe.rs`): how many fixture
//!   devices verified their marker this boot. A soak on the merged `fatfs_rw`
//!   profile therefore exercises the read-only and writable fixture gates on
//!   every iteration.
//!
//! All of this streams through pure, unit-tested parsers rooted at the actual
//! serial text; no soak verdict ever depends on I/O outside the QEMU loop.
//!
//! ## Bounded and configurable
//!
//! `--iterations N` bounds the loop (default [`DEFAULT_ITERATIONS`]);
//! `--machine`/`--smp`/`--memory`/`--timeout` configure the run (`--machine
//! fatfs_rw` turns the soak into a filesystem endurance run). A soak writes a
//! machine-readable report (`command: --write-baseline <file>`) and can be run
//! against an earlier one (`--compare <file>`).
//!
//! ## Comparison rules
//!
//! A baseline and candidate agree when the iteration count, every iteration's
//! totals, and every guest resource metric match **and** the workloads are
//! compatible — same machine, same CPU count, same memory. Wall-clock
//! duration and the git revision are explicitly *not* compared (they vary
//! legitimately), and an iteration whose guest never reported a metric is
//! simply not compared on that metric. Incompatible workloads are a reported
//! difference, not a mismatch of numbers that cannot mean the same thing.
//!
//! Every failure an iteration produced is preserved in the report's `failures`
//! list; the verdict uses the first, the manifest keeps all.

use crate::metadata::GitState;
use crate::qemu::QemuConfig;
use crate::run;
use crate::runner;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Default soak length: a bounded, CI-sized run. Operator-extendable.
pub const DEFAULT_ITERATIONS: usize = 3;

/// A guest resource metric may never exceed this multiple of the first
/// iteration's value without the run failing for unexplained growth.
pub const GROWTH_MULTIPLIER: u64 = 2;

/// The guest resource summary an iteration must not drift across fresh boots.
///
/// `None` means the guest did not report the value on that iteration (e.g. the
/// fixture counters on a profile that attaches no fixture): such values are
/// recorded, never growth-checked, and never compared against a value from a
/// different profile.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GuestMetrics {
    /// IPC capability ports in use at suite end.
    ///
    /// This reads the first field of the guest's line. Until the port registry
    /// became bounded that field carried `next_port_id - 1` -- ids ever issued,
    /// not ports in use -- so the name was accurate and the value was not. Both
    /// `p5-default-soak-report.txt`'s `ipc_ports=50` and the `bp5` baseline's 33
    /// are issued-id counts; a soak re-run against either with `--compare` must
    /// be re-baselined with `--write-baseline` rather than read as growth.
    pub ipc_ports: Option<u64>,
    /// Pending IPC messages queued at suite end.
    pub ipc_messages: Option<u64>,
    /// Total sectors across the profile's virtio-blk devices (`[BLK] devN:
    /// ... sectors=N ...`), the storage probe's block counter.
    pub blk_sectors: Option<u64>,
    /// Total DMA buffer frames across the profile's virtio-blk devices
    /// (`[BLK] devN: ... buffers=N ...`).
    pub blk_buffers: Option<u64>,
    /// How many fixture devices verified their FS marker this boot (`[FS]
    /// devN: fixture marker ok ...`). Present only on a fixture-carrying
    /// profile.
    pub fs_fixture_gates: Option<u64>,
}

impl GuestMetrics {
    #[cfg(test)]
    fn is_present(&self) -> bool {
        self.ipc_ports.is_some()
            || self.ipc_messages.is_some()
            || self.blk_sectors.is_some()
            || self.blk_buffers.is_some()
            || self.fs_fixture_gates.is_some()
    }

    /// Numeric fields a fresh boot must re-derive identically; these are the
    /// growth-checkable, comparable counters.
    fn counter_fields(&self) -> [(&'static str, Option<u64>); 5] {
        [
            ("ipc_ports", self.ipc_ports),
            ("ipc_messages", self.ipc_messages),
            ("blk_sectors", self.blk_sectors),
            ("blk_buffers", self.blk_buffers),
            ("fs_fixture_gates", self.fs_fixture_gates),
        ]
    }
}

/// Parse the guest's resource summary from a serial log.
///
/// The kernel emits `IPC: N port(s), M pending message(s) (...)` (from the
/// `ipc.status_output` test); the last occurrence is the suite-end snapshot.
/// Only `N` and `M` are read -- `N` counts ports open now, and anything the
/// kernel appends after `pending message(s)` is diagnostics, not a field.
/// Block counters come from the storage probe's `[BLK] devN: ...` lines
/// (totalled across the probe's devices), and the filesystem fixture gate from
/// the fixture's `[FS] devN: fixture marker ok ...` lines.
pub fn parse_resource_summary(log: &str) -> GuestMetrics {
    let mut metrics = GuestMetrics::default();
    for line in log.lines() {
        let mut ports = None;
        let mut messages = None;
        if let Some(rest) = line.find(" port(s), ") {
            let before = &line[..rest];
            if let Some(idx) = before.rfind("IPC: ") {
                ports = before[idx + "IPC: ".len()..].trim().parse().ok();
                let after = &line[rest + " port(s), ".len()..];
                let end = after.find(" pending message(s)").unwrap_or(after.len());
                messages = after[..end].trim().parse().ok();
            }
        }
        if ports.is_some() || messages.is_some() {
            metrics.ipc_ports = ports;
            metrics.ipc_messages = messages;
        }
    }

    let mut blk_sectors = 0u64;
    let mut blk_buffers = 0u64;
    let mut blk_seen = false;
    let mut fs_gates = 0u64;
    let mut fs_seen = false;
    for line in log.lines() {
        if let Some(idx) = line.find("[BLK] dev") {
            let dev_line = &line[idx..];
            let sectors = value_after(dev_line, " sectors=");
            if sectors.is_some() {
                blk_seen = true;
            }
            blk_sectors += sectors.unwrap_or(0);
            let buffers = value_after(dev_line, " buffers=");
            if buffers.is_some() {
                blk_seen = true;
            }
            blk_buffers += buffers.unwrap_or(0);
        }
        if line.contains("[FS] dev") && line.contains("fixture marker ok") {
            fs_gates += 1;
            fs_seen = true;
        }
    }
    metrics.blk_sectors = if blk_seen { Some(blk_sectors) } else { None };
    metrics.blk_buffers = if blk_seen { Some(blk_buffers) } else { None };
    metrics.fs_fixture_gates = if fs_seen { Some(fs_gates) } else { None };
    metrics
}

/// The integer right after `key` inside a serial diagnostic line, if present.
fn value_after(line: &str, key: &str) -> Option<u64> {
    line.find(key).and_then(|idx| {
        let rest = &line[idx + key.len()..];
        let end = rest
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(rest.len());
        rest[..end].trim().parse().ok()
    })
}

/// Detect unexplained growth across a soak's per-iteration resource samples.
///
/// Every iteration is a fresh boot, so the guest's suite-end resources must
/// reset to the same profile. Two independent guards:
///
/// * **multiplier** — any iteration exceeding [`GROWTH_MULTIPLIER`]× the first
///   iteration's value, and
/// * **sustained monotonic rise** — an unbroken upward series across at least
///   three sampled iterations.
pub fn unexplained_growth(samples: &[GuestMetrics]) -> Option<String> {
    if samples.len() < 2 {
        return None;
    }
    let fields = samples[0].counter_fields();
    for (field, _) in fields {
        let value = |s: &GuestMetrics| match field {
            "ipc_ports" => s.ipc_ports,
            "ipc_messages" => s.ipc_messages,
            "blk_sectors" => s.blk_sectors,
            "blk_buffers" => s.blk_buffers,
            _ => s.fs_fixture_gates,
        };
        let base = value(&samples[0]);
        if let Some(base) = base {
            for (i, sample) in samples.iter().enumerate().skip(1) {
                if let Some(v) = value(sample) {
                    if v > base * GROWTH_MULTIPLIER {
                        return Some(format!(
                            "unexplained growth: {field} rose from {base} (iteration 0) to {v} \
                             (iteration {i}), over {GROWTH_MULTIPLIER}x the first iteration"
                        ));
                    }
                }
            }
        }
        let series: Vec<u64> = samples.iter().filter_map(value).collect();
        if series.len() >= 3 && series.windows(2).all(|w| w[1] > w[0]) {
            return Some(format!(
                "unexplained growth: {field} increased every iteration ({})",
                series
                    .iter()
                    .map(|v| v.to_string())
                    .collect::<Vec<_>>()
                    .join(" -> ")
            ));
        }
    }
    None
}

/// Halting totals of one soak iteration, i.e. the honest accounting of a
/// suite that reached its summary marker.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IterationTotals {
    pub passed: usize,
    pub failed: usize,
    pub skipped: usize,
    pub timeout: usize,
}

/// One run of the suite inside a bounded soak.
#[derive(Debug, Clone)]
pub struct IterationRecord {
    pub index: usize,
    pub run_id: Option<String>,
    pub totals: IterationTotals,
    /// False when the runner's validation refused this log (incomplete test
    /// markers, skipped-unaccounted totals, truncated log, ...); the reason is
    /// kept as `validation_reason`.
    pub validated: bool,
    pub validation_reason: Option<String>,
    pub metrics: GuestMetrics,
    /// Does this iteration show 124/0/15/0-style green accounting? Convenience
    /// only: `validated` is the authoritative gate.
    pub green: bool,
}

/// The report a bounded soak produces and later baselines are compared to.
#[derive(Debug, Clone)]
pub struct SoakReport {
    pub git: GitState,
    pub cpus: u32,
    pub memory_mb: u32,
    pub machine: String,
    pub iterations: usize,
    pub records: Vec<IterationRecord>,
    /// Filled when an iteration failed validation or the soak was interrupted.
    pub failures: Vec<String>,
    /// Unexplained guest resource growth, when detected.
    pub growth: Option<String>,
    /// Baseline comparison result, when `--compare` ran.
    pub comparison: Option<Comparison>,
    /// Wall-clock soak duration.
    pub elapsed_secs: f64,
    pub started_unix: u64,
}

impl SoakReport {
    /// A soak is green when no iteration failed validation, no growth was
    /// detected, and the run (when compared) matched its baseline.
    pub fn verdict(&self) -> (&'static str, String) {
        if !self.failures.is_empty() {
            let first = self.failures[0].clone();
            return ("FAIL", first);
        }
        if let Some(growth) = &self.growth {
            return ("FAIL", growth.clone());
        }
        if let Some(comparison) = &self.comparison {
            if !comparison.diffs.is_empty() {
                return ("FAIL", comparison.describe());
            }
        }
        ("PASS", "bounded soak green".to_string())
    }

    /// `key=value` rendering — the soak report artifact and baseline format.
    pub fn to_text(&self) -> String {
        let mut out = String::from("label=soak-report\n");
        out.push_str(&self.git.to_text());
        out.push_str(&format!(
            "machine={}\ncpus={}\nmemory_mb={}\n",
            self.machine, self.cpus, self.memory_mb
        ));
        out.push_str(&format!("iterations={}\n", self.iterations));
        out.push_str(&format!("started_unix={}\n", self.started_unix));
        out.push_str(&format!("elapsed_secs={:.3}\n", self.elapsed_secs));
        for record in &self.records {
            out.push_str(&format!(
                "iteration-{}=pass:{},fail:{},skip:{},timeout:{};ipc_ports={};ipc_messages={};blk_sectors={};blk_buffers={};fs_fixture_gates={};validated={}\n",
                record.index,
                record.totals.passed,
                record.totals.failed,
                record.totals.skipped,
                record.totals.timeout,
                record.metrics.ipc_ports.map(|v| v.to_string()).unwrap_or_default(),
                record.metrics.ipc_messages.map(|v| v.to_string()).unwrap_or_default(),
                record.metrics.blk_sectors.map(|v| v.to_string()).unwrap_or_default(),
                record.metrics.blk_buffers.map(|v| v.to_string()).unwrap_or_default(),
                record.metrics.fs_fixture_gates.map(|v| v.to_string()).unwrap_or_default(),
                if record.validated { 1 } else { 0 },
            ));
        }
        out.push_str(&format!("failures={}\n", self.failures.len()));
        for failure in &self.failures {
            out.push_str(&format!("failure={}\n", failure.replace('\n', " ")));
        }
        out.push_str(&format!(
            "growth={}\n",
            self.growth.as_ref().unwrap_or(&"ok".to_string())
        ));
        match &self.comparison {
            Some(comparison) => {
                out.push_str(&format!(
                    "comparison_baseline={}\n",
                    comparison.baseline_label
                ));
                out.push_str(&format!("comparison_diffs={}\n", comparison.diffs.len()));
                for diff in &comparison.diffs {
                    out.push_str(&format!("comparison_diff={diff}\n"));
                }
            }
            None => out.push_str("comparison=none\n"),
        }
        let (verdict, reason) = self.verdict();
        out.push_str(&format!("verdict={verdict}\nverdict_reason={reason}\n"));
        out
    }
}

/// Result of comparing a candidate soak to an earlier baseline.
#[derive(Debug, Clone)]
pub struct Comparison {
    pub baseline_label: String,
    /// Empty means baseline and candidate agree.
    pub diffs: Vec<String>,
}

impl Comparison {
    fn describe(&self) -> String {
        if self.diffs.is_empty() {
            format!("matches baseline {}", self.baseline_label)
        } else {
            format!(
                "baseline {} disagrees: {}",
                self.baseline_label,
                self.diffs.join("; ")
            )
        }
    }
}

/// Compare a candidate soak against a baseline report.
///
/// Agreement requires the same iteration count, the same per-iteration
/// accounting and the same guest resource metrics — and a *compatible
/// workload*: same machine, same CPU count, same memory. A genuinely
/// different workload is reported as such rather than compared number against
/// number. The git revision and wall-clock duration are explicitly not
/// compared (they vary legitimately), and metrics a run never reported
/// (None) are never compared.
pub fn compare_baselines(candidate: &SoakReport, baseline: &SoakReport) -> Vec<String> {
    let mut diffs = Vec::new();
    // Workload compatibility is checked first, on its own terms: per-slot
    // numbers only mean something inside one workload, so when the workloads
    // differ no per-iteration totals/metrics are compared. Iteration count and
    // growth state remain comparable (they are properties of the run, not of
    // the machine).
    let incompatible = candidate.machine != baseline.machine
        || candidate.cpus != baseline.cpus
        || candidate.memory_mb != baseline.memory_mb;
    if incompatible {
        diffs.push(format!(
            "incompatible workloads: candidate machine={} cpus={} memory_mb={} vs \
             baseline machine={} cpus={} memory_mb={} (per-slot numbers are only \
             comparable within one workload)",
            candidate.machine,
            candidate.cpus,
            candidate.memory_mb,
            baseline.machine,
            baseline.cpus,
            baseline.memory_mb,
        ));
    }
    if candidate.iterations != baseline.iterations {
        diffs.push(format!(
            "iteration count: candidate {} vs baseline {}",
            candidate.iterations, baseline.iterations
        ));
    }
    if candidate.growth.is_some() != baseline.growth.is_some() {
        diffs.push(format!(
            "growth state: candidate {:?} vs baseline {:?}",
            candidate.growth, baseline.growth
        ));
    }
    if incompatible {
        return diffs;
    }
    let same_totals = |a: &IterationTotals, b: &IterationTotals| a == b;
    let same_metrics = |a: &GuestMetrics, b: &GuestMetrics| a == b;
    for (a, b) in candidate.records.iter().zip(baseline.records.iter()) {
        if !same_totals(&a.totals, &b.totals) {
            diffs.push(format!(
                "iteration {} totals: candidate pass:{} fail:{} skip:{} timeout:{} vs \
                 baseline pass:{} fail:{} skip:{} timeout:{}",
                a.index,
                a.totals.passed,
                a.totals.failed,
                a.totals.skipped,
                a.totals.timeout,
                b.totals.passed,
                b.totals.failed,
                b.totals.skipped,
                b.totals.timeout
            ));
        }
        if !same_metrics(&a.metrics, &b.metrics) {
            let opt = |v: Option<u64>| v.map(|n| n.to_string()).unwrap_or_else(|| "-".to_string());
            diffs.push(format!(
                "iteration {} guest resources: candidate ipc_ports:{} ipc_messages:{} blk_sectors:{} \
                 blk_buffers:{} fs_fixture_gates:{} vs baseline ipc_ports:{} ipc_messages:{} \
                 blk_sectors:{} blk_buffers:{} fs_fixture_gates:{}",
                a.index,
                opt(a.metrics.ipc_ports),
                opt(a.metrics.ipc_messages),
                opt(a.metrics.blk_sectors),
                opt(a.metrics.blk_buffers),
                opt(a.metrics.fs_fixture_gates),
                opt(b.metrics.ipc_ports),
                opt(b.metrics.ipc_messages),
                opt(b.metrics.blk_sectors),
                opt(b.metrics.blk_buffers),
                opt(b.metrics.fs_fixture_gates),
            ));
        }
    }
    diffs
}

/// Parse a soak report / baseline back from its [`SoakReport::to_text`] form.
pub fn parse_report(text: &str) -> Result<SoakReport, String> {
    let mut git_lines = String::new();
    let mut iterations = 0usize;
    let mut cpus = 0;
    let mut memory_mb = 0;
    let mut machine = String::new();
    let mut started_unix = 0;
    let mut elapsed_secs = 0.0;
    let mut baseline_label = None;
    let mut comparison_diffs = Vec::new();
    let mut growth = None;
    let mut records: Vec<IterationRecord> = Vec::new();
    let mut failures = Vec::new();

    for line in text.lines() {
        if line.starts_with("git_") {
            git_lines.push_str(line);
            git_lines.push('\n');
            continue;
        }
        if line.starts_with("iteration-") {
            let body = line.split_once('=').map(|(_, v)| v).unwrap_or("");
            let mut fields = body.split(';');
            let totals_src: Vec<(&str, &str)> = fields
                .next()
                .unwrap_or("")
                .split(',')
                .filter_map(|part| part.split_once(':'))
                .collect();
            let totals = IterationTotals {
                passed: num(&totals_src, "pass"),
                failed: num(&totals_src, "fail"),
                skipped: num(&totals_src, "skip"),
                timeout: num(&totals_src, "timeout"),
            };
            let ipc_ports = fields
                .next()
                .and_then(|v| v.split_once('='))
                .and_then(|(_, v)| v.parse().ok());
            let ipc_messages = fields
                .next()
                .and_then(|v| v.split_once('='))
                .and_then(|(_, v)| v.parse().ok());
            let blk_sectors = fields
                .next()
                .and_then(|v| v.split_once('='))
                .and_then(|(_, v)| v.parse().ok());
            let blk_buffers = fields
                .next()
                .and_then(|v| v.split_once('='))
                .and_then(|(_, v)| v.parse().ok());
            let fs_fixture_gates = fields
                .next()
                .and_then(|v| v.split_once('='))
                .and_then(|(_, v)| v.parse().ok());
            let validated = fields
                .next()
                .and_then(|v| v.split_once('='))
                .map(|(_, v)| v == "1")
                .unwrap_or(false);
            let index = line
                .strip_prefix("iteration-")
                .and_then(|v| v.split_once('='))
                .and_then(|(i, _)| i.parse().ok())
                .unwrap_or(0);
            records.push(IterationRecord {
                index,
                run_id: None,
                totals,
                validated,
                validation_reason: None,
                metrics: GuestMetrics {
                    ipc_ports,
                    ipc_messages,
                    blk_sectors,
                    blk_buffers,
                    fs_fixture_gates,
                },
                green: validated,
            });
            continue;
        }
        let (key, value) = line.split_once('=').unwrap_or((line, ""));
        match key {
            "iterations" => iterations = value.trim().parse().map_err(|_| line.to_string())?,
            "cpus" => cpus = value.trim().parse().unwrap_or(0),
            "memory_mb" => memory_mb = value.trim().parse().unwrap_or(0),
            "machine" => machine = value.trim().to_string(),
            "started_unix" => started_unix = value.trim().parse().unwrap_or(0),
            "elapsed_secs" => elapsed_secs = value.trim().parse().unwrap_or(0.0),
            "failures" => {}
            "failure" => failures.push(value.trim().to_string()),
            "growth" => {
                if value.trim() != "ok" {
                    growth = Some(value.trim().to_string());
                }
            }
            "comparison_baseline" => baseline_label = Some(value.trim().to_string()),
            "comparison_diff" => comparison_diffs.push(value.trim().to_string()),
            _ => {}
        }
    }

    Ok(SoakReport {
        git: GitState::from_text(&git_lines).unwrap_or_default(),
        cpus,
        memory_mb,
        machine,
        iterations,
        records,
        failures,
        growth,
        comparison: baseline_label.map(|baseline_label| Comparison {
            baseline_label,
            diffs: comparison_diffs,
        }),
        elapsed_secs,
        started_unix,
    })
}

fn num(pairs: &[(&str, &str)], key: &str) -> usize {
    pairs
        .iter()
        .find(|(k, _)| *k == key)
        .and_then(|(_, v)| v.parse().ok())
        .unwrap_or(0)
}

/// Default path the soak report artifact is written to.
pub fn report_path() -> PathBuf {
    crate::build::project_root()
        .join("target")
        .join("soak-report.txt")
}

/// Summarize a finished run into [[`IterationTotals`]] while its artifacts
/// still exist, and parse the guest's resource summary from its serial log.
fn finalize_iteration(index: usize, report: &runner::TestReport) -> (IterationRecord, bool) {
    let validated = report.validate();
    let (validated, reason) = match validated {
        Ok(()) => (true, None),
        Err(e) => (false, Some(e)),
    };
    let metrics = report
        .log_path
        .as_deref()
        .and_then(|log| fs::read_to_string(log).ok())
        .map(|text| parse_resource_summary(&text))
        .unwrap_or_default();
    let totals = IterationTotals {
        passed: report.pass_count(),
        failed: report.fail_count(),
        skipped: report.skip_count(),
        timeout: report.timeout_count(),
    };
    let green = report.boot_ok
        && report.suite_complete
        && report.fail_count() == 0
        && report.timeout_count() == 0;
    (
        IterationRecord {
            index,
            run_id: report.run_id.clone(),
            totals,
            validated,
            validation_reason: reason,
            metrics,
            green,
        },
        report.has_failures() || !validated,
    )
}

/// Run a bounded soak: `iterations` full isolated suite runs.
///
/// Keeps per-iteration run dirs only long enough to read the serial log, then
/// removes them unless `keep_artifacts`. Failures (validation refusals, QEMU
/// failures) are preserved through the regular harness artifact path.
pub fn run_soak(
    config: &QemuConfig,
    iterations: usize,
    keep_artifacts: bool,
) -> Result<SoakReport, Box<dyn std::error::Error>> {
    run_soak_loop(config, Some(iterations), None, keep_artifacts)
}

/// Run a time-bounded soak: repeat the full isolated suite until at least
/// `minutes` of wall clock have elapsed (always at least one iteration).
///
/// This is the M3-7 `--soak <minutes>` mode. It uses the same per-iteration
/// validation and guest-resource growth checks as [`run_soak`]; only the stop
/// condition differs. A physical 10-minute soak is a *single* guest run and is
/// graded from the capture's `m3: soak_minutes=` marker, not by this loop.
pub fn run_soak_for(
    config: &QemuConfig,
    minutes: u64,
    keep_artifacts: bool,
) -> Result<SoakReport, Box<dyn std::error::Error>> {
    run_soak_loop(
        config,
        None,
        Some(Duration::from_secs(minutes.saturating_mul(60))),
        keep_artifacts,
    )
}

fn run_soak_loop(
    config: &QemuConfig,
    iterations: Option<usize>,
    duration: Option<Duration>,
    keep_artifacts: bool,
) -> Result<SoakReport, Box<dyn std::error::Error>> {
    debug_assert!(
        iterations.is_some() ^ duration.is_some(),
        "a soak stops on an iteration count or a wall-clock duration, not both"
    );
    let started = Instant::now();
    let mut sofar = 0usize;
    let mut failures = Vec::new();
    let mut records = Vec::new();
    let mut kept: Vec<String> = Vec::new();

    let mut index = 0usize;
    loop {
        if let Some(limit) = iterations {
            if index >= limit {
                break;
            }
        }
        if let Some(limit) = duration {
            if index > 0 && started.elapsed() >= limit {
                break;
            }
        }
        match iterations {
            Some(limit) => print!("Soak {}/{}... ", index + 1, limit),
            None => print!(
                "Soak {} ({}s elapsed)... ",
                index + 1,
                started.elapsed().as_secs()
            ),
        }
        std::io::Write::flush(&mut std::io::stdout()).ok();
        let run_report = match runner::run_tests(config, None, true) {
            Ok(report) => report,
            Err(e) => {
                sofar = index;
                failures.push(format!("iteration {index} error: {e}"));
                break;
            }
        };
        if let Some(id) = &run_report.run_id {
            kept.push(id.clone());
        }
        let (record, failed_iteration) = finalize_iteration(index, &run_report);
        records.push(record.clone());
        println!(
            "pass:{} fail:{} skip:{}{}",
            run_report.pass_count(),
            run_report.fail_count(),
            run_report.skip_count(),
            if failed_iteration { " (FAIL)" } else { "" }
        );
        if failed_iteration {
            failures.push(format!(
                "iteration {index} failed validation: {}",
                record
                    .validation_reason
                    .unwrap_or_else(|| "suite failure".to_string())
            ));
        }
        sofar = index + 1;
        index += 1;
    }

    let growth = unexplained_growth(&records.iter().map(|r| r.metrics).collect::<Vec<_>>());

    let report = SoakReport {
        git: crate::metadata::git_state().clone(),
        cpus: config.cpus,
        memory_mb: config.memory_mb,
        machine: config.machine.clone(),
        iterations: sofar,
        records,
        failures,
        growth,
        comparison: None,
        elapsed_secs: started.elapsed().as_secs_f64(),
        started_unix: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
    };

    if !keep_artifacts {
        for id in &kept {
            let dir = run::artifacts_root().join(id);
            let _ = fs::remove_dir_all(&dir);
        }
    }
    Ok(report)
}

/// Load a baseline from file; called by `--compare`.
pub fn load_baseline(path: &Path) -> Result<SoakReport, String> {
    let text = fs::read_to_string(path)
        .map_err(|e| format!("cannot read baseline {}: {e}", path.display()))?;
    parse_report(&text).map_err(|e| format!("malformed baseline {}: {e}", path.display()))
}

/// Render + write the soak report artifact.
pub fn write_report(report: &SoakReport) -> Result<(), Box<dyn std::error::Error>> {
    let path = report_path();
    fs::create_dir_all(path.parent().unwrap())?;
    fs::write(&path, report.to_text())?;
    println!("Soak report: {}", path.display());
    Ok(())
}

/// Print the soak report summary and per-iteration guest resources.
pub fn print_report(report: &SoakReport) {
    let (verdict, reason) = report.verdict();
    println!();
    println!("=== AIOS Bound Soak Report ===");
    println!("Iterations:       {}", report.iterations);
    println!(
        "Configuration:    machine={}, {} CPU(s), {} MB",
        report.machine, report.cpus, report.memory_mb
    );
    println!("Elapsed:          {:.1}s", report.elapsed_secs);
    println!("Provenance:       {}", report.git.describe());
    println!();
    for record in &report.records {
        println!(
            "  iteration {}: pass:{} fail:{} skip:{} timeout:{} ipc_ports:{} ipc_messages:{} validated:{} green:{} run_id:{}",
            record.index + 1,
            record.totals.passed,
            record.totals.failed,
            record.totals.skipped,
            record.totals.timeout,
            record.metrics.ipc_ports.map(|v| v.to_string()).unwrap_or_else(|| "-".to_string()),
            record.metrics.ipc_messages.map(|v| v.to_string()).unwrap_or_else(|| "-".to_string()),
            if record.validated { "yes" } else { "no" },
            if record.green { "yes" } else { "no" },
            record.run_id.as_deref().unwrap_or("-"),
        );
    }
    println!();
    if let Some(growth) = &report.growth {
        println!("  GROWTH: {growth}");
    }
    if let Some(comparison) = &report.comparison {
        println!("  Baseline: {}", comparison.describe());
        for diff in &comparison.diffs {
            println!("    diff: {diff}");
        }
    }
    if !report.failures.is_empty() {
        for failure in &report.failures {
            println!("  FAILURE: {failure}");
        }
    }
    println!("Verdict: {verdict} — {reason}");
}

/// `cargo xtask soak ...` entry point.
pub fn cmd_soak(
    config: &QemuConfig,
    iterations: usize,
    keep_artifacts: bool,
    compare_with: Option<&Path>,
    write_baseline: Option<&Path>,
) -> Result<(), Box<dyn std::error::Error>> {
    let _lock = crate::guest_slot_for_command(1)?;
    crate::build::build_all()?;
    let mut report = run_soak(config, iterations, keep_artifacts)?;

    if let Some(baseline_path) = compare_with {
        let baseline =
            load_baseline(baseline_path).map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
        let diffs = compare_baselines(&report, &baseline);
        report.comparison = Some(Comparison {
            baseline_label: baseline_path.display().to_string(),
            diffs,
        });
    }

    write_report(&report)?;

    if let Some(path) = write_baseline {
        fs::create_dir_all(path.parent().unwrap_or_else(|| std::path::Path::new(".")))?;
        fs::write(path, report.to_text())?;
        println!("Baseline written: {}", path.display());
    }

    print_report(&report);
    let (verdict, reason) = report.verdict();
    if verdict == "PASS" {
        Ok(())
    } else {
        Err(format!("soak failed: {reason}").into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn metrics(ports: Option<u64>, msgs: Option<u64>) -> GuestMetrics {
        GuestMetrics {
            ipc_ports: ports,
            ipc_messages: msgs,
            blk_sectors: None,
            blk_buffers: None,
            fs_fixture_gates: None,
        }
    }

    fn fsm(cluster: Option<u64>) -> GuestMetrics {
        GuestMetrics {
            ipc_ports: Some(33),
            ipc_messages: Some(0),
            blk_sectors: Some(cluster.unwrap_or(0x40_000)),
            blk_buffers: Some(64),
            fs_fixture_gates: Some(2),
        }
    }

    #[test]
    fn parses_the_guest_resource_summary_from_a_serial_log() {
        let log = "Boot shell ready.\n[TEST:PASS] ipc.status_output\nIPC: 33 port(s), 0 pending message(s)\n\
                   [TEST:SUITE_COMPLETE] passed=124 failed=0 skipped=15\n"
            .to_string();
        let metrics = parse_resource_summary(&log);
        assert_eq!(metrics.ipc_ports, Some(33));
        assert_eq!(metrics.ipc_messages, Some(0));

        // Last occurrence wins (suite end).
        let log = "IPC: 5 port(s), 2 pending message(s)\n... more tests ...\n\
                   IPC: 33 port(s), 0 pending message(s)\n"
            .to_string();
        let metrics = parse_resource_summary(&log);
        assert_eq!(metrics.ipc_ports, Some(33));
        assert_eq!(metrics.ipc_messages, Some(0));
    }

    #[test]
    fn parses_to_nothing_when_the_guest_never_reports() {
        let metrics = parse_resource_summary("boot\n[TEST:PASS] minimal\n");
        assert_eq!(metrics, GuestMetrics::default());
        assert!(!metrics.is_present());
    }

    #[test]
    fn parses_block_and_fs_fixture_counters() {
        let log = "\
            [BLK] dev0: sector_size=512 sectors=131072 read_only=false buffers=32\n\
            [BLK] dev1: sector_size=512 sectors=65536 read_only=true buffers=32\n\
            [BLK] dev2: sector_size=512 sectors=8192 read_only=true buffers=64\n\
            [FS] dev2: fixture marker ok at LBA0 (bytes 90..98)\n\
            [FS:FAIL] dev3: not attached\n\
            [FS] dev2: fixture marker ok at LBA0 (bytes 90..98)\n\
            IPC: 33 port(s), 0 pending message(s)\n";
        let metrics = parse_resource_summary(log);
        // Sectors total across the three healthy devices; only the FS *gate*
        // ("fixture marker ok") lines count as fixture-gate witnesses.
        assert_eq!(metrics.blk_sectors, Some(131072 + 65536 + 8192));
        assert_eq!(metrics.blk_buffers, Some(32 + 32 + 64));
        assert_eq!(metrics.fs_fixture_gates, Some(2));
    }

    #[test]
    fn growth_is_detected_only_when_unexplained() {
        // Flat, healthy reset across fresh boots.
        assert_eq!(
            unexplained_growth(&[
                metrics(Some(33), Some(0)),
                metrics(Some(33), Some(0)),
                metrics(Some(33), Some(0)),
            ]),
            None
        );

        // Multiplier breach.
        let growth = unexplained_growth(&[
            metrics(Some(33), Some(0)),
            metrics(Some(33), Some(0)),
            metrics(Some(70), Some(0)),
        ])
        .expect("growth");
        assert!(growth.contains("ipc_ports"), "{growth}");

        // Sustained monotonic rise (fresh boots leaked one port each time).
        let growth = unexplained_growth(&[
            metrics(Some(33), Some(0)),
            metrics(Some(34), Some(0)),
            metrics(Some(35), Some(0)),
            metrics(Some(36), Some(0)),
        ])
        .expect("growth");
        assert!(growth.contains("increased every iteration"), "{growth}");

        // A block counter that doubles across fresh boots is also growth:
        // the same profile must attach identically-sized devices each boot.
        let growth =
            unexplained_growth(&[fsm(Some(262_144)), fsm(Some(262_144)), fsm(Some(1_048_576))])
                .expect("growth");
        assert!(growth.contains("blk_sectors"), "{growth}");
    }

    #[test]
    fn missing_or_short_samples_never_grow() {
        assert_eq!(unexplained_growth(&[]), None);
        assert_eq!(unexplained_growth(&[metrics(Some(33), Some(0))]), None);
        assert_eq!(
            unexplained_growth(&[metrics(None, None), metrics(Some(33), Some(0))]),
            None,
            "a single present sample cannot form a series"
        );
    }

    fn sample_record(
        index: usize,
        totals: IterationTotals,
        metrics: GuestMetrics,
    ) -> IterationRecord {
        IterationRecord {
            index,
            run_id: None,
            totals,
            validated: true,
            validation_reason: None,
            metrics,
            green: true,
        }
    }

    fn base_report(n: usize) -> SoakReport {
        SoakReport {
            git: GitState::default(),
            cpus: 1,
            memory_mb: 2048,
            machine: "pc".to_string(),
            iterations: n,
            records: (0..n)
                .map(|i| {
                    sample_record(
                        i,
                        IterationTotals {
                            passed: 124,
                            failed: 0,
                            skipped: 15,
                            timeout: 0,
                        },
                        metrics(Some(33), Some(0)),
                    )
                })
                .collect(),
            failures: Vec::new(),
            growth: None,
            comparison: None,
            elapsed_secs: 90.0,
            started_unix: 1_750_000_000,
        }
    }

    #[test]
    fn candidate_matching_baseline_has_no_diffs() {
        let candidate = base_report(3);
        let baseline = base_report(3);
        let diffs = compare_baselines(&candidate, &baseline);
        assert!(diffs.is_empty(), "{diffs:?}");
    }

    #[test]
    fn candidate_mismatches_are_reported_per_field() {
        let mut candidate = base_report(3);
        candidate.records[1].totals.passed = 123;
        candidate.records[1].metrics = metrics(Some(34), Some(0));
        let diffs = compare_baselines(&candidate, &base_report(3));
        assert_eq!(diffs.len(), 2, "{diffs:?}");
        assert!(diffs[0].contains("iteration 1 totals"), "{}", diffs[0]);
        assert!(diffs[1].contains("guest resources"), "{}", diffs[1]);
    }

    #[test]
    fn incompatible_workloads_are_a_diff_not_a_number_mismatch() {
        let mut candidate = base_report(3);
        candidate.machine = "fatfs_rw".to_string();
        candidate.cpus = 2;
        candidate.records[1].metrics = fsm(Some(1));
        let mut baseline = base_report(3);
        baseline.records[1].metrics = fsm(Some(2));
        let diffs = compare_baselines(&candidate, &baseline);
        // The workload mismatch must be reported on its own terms; the
        // per-slot resource numbers (which cannot mean the same thing across
        // workloads) must NOT be reported as a separate diff.
        assert!(
            diffs.iter().any(|d| d.contains("incompatible workloads")),
            "{diffs:?}"
        );
        assert!(
            !diffs.iter().any(|d| d.contains("guest resources")),
            "must not compare metrics across incompatible workloads: {diffs:?}"
        );
    }

    #[test]
    fn identical_compatible_workloads_with_fs_counters_have_no_diffs() {
        let mut candidate = base_report(3);
        candidate.machine = "fatfs_rw".to_string();
        candidate.cpus = 2;
        candidate.memory_mb = 1024;
        let mut baseline = candidate.clone();
        candidate.records[1].metrics = fsm(Some(1));
        baseline.records[1].metrics = fsm(Some(1));
        baseline.records[2].metrics = fsm(None);
        candidate.records[2].metrics = fsm(None);
        let diffs = compare_baselines(&candidate, &baseline);
        assert!(diffs.is_empty(), "{diffs:?}");

        // Wall-clock and provenance must not count as diffs even if they vary.
        candidate.elapsed_secs = 999.0;
        assert!(compare_baselines(&candidate, &baseline).is_empty());
    }

    #[test]
    fn iteration_count_mismatch_is_a_diff() {
        let candidate = base_report(2);
        let baseline = base_report(3);
        let diffs = compare_baselines(&candidate, &baseline);
        assert!(
            diffs.iter().any(|d| d.contains("iteration count")),
            "{diffs:?}"
        );
    }

    #[test]
    fn report_round_trips_through_its_text_form() {
        let mut report = base_report(3);
        report.growth = Some("stale".to_string());
        report.records[1].metrics = fsm(Some(2));
        let text = report.to_text();
        let parsed = parse_report(&text).expect("parse");
        assert_eq!(parsed.iterations, 3);
        assert_eq!(parsed.records.len(), 3);
        assert_eq!(parsed.records[0].totals.passed, 124);
        assert_eq!(parsed.records[0].metrics.ipc_ports, Some(33));
        assert_eq!(parsed.records[1].metrics.blk_sectors, Some(2));
        assert_eq!(parsed.records[1].metrics.fs_fixture_gates, Some(2));
        assert_eq!(parsed.git, report.git);
    }

    #[test]
    fn iteration_with_incomplete_markers_fails_validation() {
        // A fabricated report that never reached suite-complete after a BEGIN
        // must be caught by the runner contract the soak inherits.
        let text =
            "Boot shell ready.\n[TEST:BEGIN] memory_alloc\n[TEST:SUITE_COMPLETE] passed=0 failed=0";
        let report = crate::runner::parse_serial_log_text(text, None);
        let (record, failed) = finalize_iteration(0, &report);
        assert!(failed);
        assert!(!record.validated);
        assert!(crate::runner::TestReport::validate(&report).is_err());
    }
}
