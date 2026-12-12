//! The one reproducible acceptance entry point (C2).
//!
//! `cargo xtask acceptance` is the single gate that folds every Checkpoint 6
//! stage into one unique per-run directory with machine-readable verdicts:
//!
//! 1. `build` — build all artifacts from the current tree (fresh, never stale)
//!    and record the git state the artifacts were built from;
//! 2. `host` — the host test suite (`cargo test -p xtask`), with the reported
//!    passed/failed/skipped counts parsed from its own summary line (never
//!    assumed, never from a stale file);
//! 3. `profile` — the CPU/device matrix, one isolated suite run per profile,
//!    kept run dirs recorded as evidence;
//! 4. `persistence` — the real writer→verifier two-boot persistence handoff on
//!    the writable FAT volume, certifying ESTABLISHED→VERIFIED from the
//!    guest's own content-bearing markers. The captured volume is sealed with
//!    a born-in-harness identity marker ([`crate::fatfs_shelf`]) recording its
//!    sha + writer run, the handoff reuses those exact bytes, both fixture
//!    images are hashed *independently* from their own run dirs, and the
//!    certified equality is the *booted-bytes* identity (the verifier boots
//!    the writer's capture), never a pre/post mutation comparison —
//!    regeneration and wrong-volume substitution are refused;
//! 5. `soak` — a bounded repeat-boot soak with a guest-resource summary;
//! 6. `coverage` — required-coverage gate ([`crate::coverage`]): an otherwise
//!    passing aggregate must still FAIL when a required capability was never
//!    exercised (no suitable profile selected, or the witness tests
//!    skipped/failed on every suitable context). Totals are never the
//!    coverage signal;
//! 7. fold — one `acceptance.txt` manifest with every stage verdict, skips
//!    distinct from passes, timeouts distinct from passing totals, and an
//!    aggregate verdict that fails the run (rc=1) on any stage failure or any
//!    missing required stage (a manifest can never pass because a stage was
//!    absent).
//!
//! Ownership: on a tree without the merged RW-FAT harness (the
//! `tests/machines/fatfs_rw.toml` profile) the persistence stage refuses with
//! an explicit reason rather than silently degrading — the final acceptance
//! runs on the merged candidate, which has it.
//!
//! No stage output is ever read from a file this run did not write: stage
//! logs are created fresh inside the unique acceptance run directory and the
//! per-profile/per-boot artifacts are the kept run dirs this run launched.

use crate::metadata::GitState;
use crate::persist;
use crate::qemu::QemuConfig;
use crate::runner;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

/// Profiles exercised by the CPU/device matrix stage, in run order.
pub const DEFAULT_PROFILES: &[&str] = &["smp1", "smp2", "smp4", "smp8", "virtio", "fatfs", "exfat"];

/// The RW-FAT profile the persistence stage requires.
pub const RW_PROFILE: &str = "fatfs_rw";

/// Every acceptance run must record these stages; a manifest missing any of
/// them must fail the aggregate (absent stages must never read as a pass).
pub const REQUIRED_STAGES: &[&str] = &["build", "host", "persistence", "soak", "coverage"];

/// A stage either ran to a clean completion or the acceptance fails.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StageVerdict {
    /// The stage completed with zero stage-local failures. Guest tests may
    /// still have been skipped (`skipped > 0`): skips are recorded, not
    /// confused with passes.
    Pass,
    /// Hard failure, with the reason.
    Fail(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct StageRecord {
    pub name: String,
    pub verdict: StageVerdict,
    /// Guest/host tests that passed.
    pub passed: usize,
    /// Guest/host tests that failed.
    pub failed: usize,
    /// Tests skipped (distinct from passes, reported separately).
    pub skipped: usize,
    /// Tests that timed out (unfinished tests), distinct from passed/failed.
    pub timeout: usize,
    pub detail: String,
    pub started_unix: u64,
    /// Wall-clock seconds this stage took, start to verdict (CP3 evidence).
    pub elapsed_secs: Option<f64>,
    /// Host resource context observed when this stage ended (CP3 evidence).
    pub host: Option<String>,
    /// Evidence artifact path relative to the acceptance run directory.
    pub artifact: Option<String>,
}

impl StageRecord {
    pub(crate) fn new(name: &str) -> Self {
        Self {
            name: name.to_string(),
            verdict: StageVerdict::Pass,
            passed: 0,
            failed: 0,
            skipped: 0,
            timeout: 0,
            detail: String::new(),
            started_unix: now_unix(),
            elapsed_secs: None,
            host: None,
            artifact: None,
        }
    }

    /// Record the evidence gathered when this stage reached its verdict:
    /// wall-clock elapsed seconds and the host snapshot at that moment.
    pub fn finish(&mut self, elapsed_secs: f64, host: &HostSnapshot) {
        self.elapsed_secs = Some(elapsed_secs);
        self.host = Some(format!(
            "cpus={} load1={} mem_available_kb={} at_unix={}",
            host.cpus, host.load_1, host.mem_available_kb, host.unix
        ));
    }

    fn fail(&mut self, why: impl Into<String>) {
        self.verdict = StageVerdict::Fail(why.into());
    }

    /// Fail for an additional, independent reason without erasing the first one.
    ///
    /// A stage can be broken twice over — its boots failed *and* its required
    /// evidence never landed. The aggregate prints this record's reason, so a
    /// second `fail` that replaced the first would certify a run as failing only
    /// for the last thing noticed, hiding the missing evidence entirely.
    fn fold_fail(&mut self, why: impl Into<String>) {
        let why = why.into();
        self.verdict = match &self.verdict {
            StageVerdict::Fail(already) => StageVerdict::Fail(format!("{already}; also {why}")),
            StageVerdict::Pass => StageVerdict::Fail(why),
        };
    }

    fn is_pass(&self) -> bool {
        matches!(self.verdict, StageVerdict::Pass)
    }
}

/// Host resource context captured at one point in the run (CP3 evidence).
///
/// Read-only `/proc` probing; failures leave zeroed fields rather than failing
/// an acceptance run that is otherwise working.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HostSnapshot {
    /// Logical CPUs visible to the harness.
    pub cpus: u32,
    /// 1-minute load average when the snapshot was taken.
    pub load_1: f64,
    /// `MemAvailable` from `/proc/meminfo`, in KiB.
    pub mem_available_kb: u64,
    /// Unix seconds when the snapshot was taken.
    pub unix: u64,
}

impl HostSnapshot {
    /// Capture the current host resource context.
    pub fn collect() -> Self {
        let cpus = std::thread::available_parallelism()
            .map(|n| n.get() as u32)
            .unwrap_or(0);
        let load_1 = fs::read_to_string("/proc/loadavg")
            .ok()
            .and_then(|t| t.split_whitespace().next().and_then(|s| s.parse().ok()))
            .unwrap_or(0.0);
        let mem_available_kb = fs::read_to_string("/proc/meminfo")
            .ok()
            .and_then(|t| {
                t.lines()
                    .find(|l| l.starts_with("MemAvailable:"))
                    .and_then(|l| l.split_whitespace().nth(1).and_then(|s| s.parse().ok()))
            })
            .unwrap_or(0);
        Self {
            cpus,
            load_1,
            mem_available_kb,
            unix: now_unix(),
        }
    }
}

/// Create a unique acceptance run directory (atomic mkdir, never reused).
pub fn create_acceptance_run_dir() -> Result<PathBuf, Box<dyn std::error::Error>> {
    let root = crate::run::artifacts_root();
    fs::create_dir_all(&root)?;
    for _ in 0..64 {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = root.join(format!("acceptance-{nanos:x}-{}", std::process::id()));
        match fs::create_dir(&dir) {
            Ok(()) => {
                fs::create_dir(dir.join("stages"))?;
                return Ok(dir);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Err("could not create a unique acceptance run directory".into())
}

/// Parse the `test result:` summary lines of `cargo test -p xtask`.
///
/// Returns `(passed, failed, ignored)` **summed over every complete summary
/// line**. Cargo prints one line per test binary and no aggregate line, so
/// reading only the last would report the final binary's totals as the whole
/// run's — a fail-open the moment the crate gains a second test target, because
/// a failure in an earlier binary would be counted nowhere. Absent any complete
/// summary the run produced no test output and is refused (a stalled or broken
/// run must never read as a pass).
///
/// Summing is only honest when every printed line is attributable, so the three
/// ways a printed count can be untrustworthy are refused instead of skipped:
///
/// * a line that starts like a summary but does not carry all three counts — the
///   torn tail of a run that died while writing. Baseline dropped such a line
///   silently and summed the rest, so a second binary's failure could vanish from
///   the totals while the stage still reported numbers;
/// * a line whose outcome marker disagrees with its own failure count, or whose
///   marker is neither `ok.` nor `FAILED.`;
/// * two lines attributed to the same test binary, which would count that
///   binary's tests twice.
///
/// A summary line belongs to the most recent `Running …` / `Doc-tests …` heading,
/// whose build-artifact hash is dropped so one binary still matches itself across
/// a rebuild. A summary printed before any heading is attributed to its own text:
/// a byte-identical repeat then collides, while two genuinely different binaries
/// — which cargo always separates with a heading — are still summed.
pub fn parse_cargo_test_summary(text: &str) -> Result<(usize, usize, usize), String> {
    let mut total = (0usize, 0usize, 0usize);
    let mut binary: Option<String> = None;
    let mut claimed: Vec<(String, usize)> = Vec::new();
    for (idx, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if let Some(head) = line
            .strip_prefix("Running ")
            .or_else(|| line.strip_prefix("Doc-tests "))
        {
            binary = Some(head.split('(').next().unwrap_or(head).trim().to_string());
            continue;
        }
        let Some(body) = line.strip_prefix("test result:") else {
            continue;
        };
        let marker = body.trim_start().split_whitespace().next().unwrap_or("");
        let mut passed = None;
        let mut failed = None;
        let mut ignored = None;
        for segment in body.split(';') {
            let segment = segment.trim();
            if segment.ends_with(" passed") {
                passed = seg_count(segment, " passed");
            } else if segment.ends_with(" failed") {
                failed = seg_count(segment, " failed");
            } else if segment.ends_with(" ignored") {
                ignored = seg_count(segment, " ignored");
            }
        }
        let (p, f, i) = match (passed, failed, ignored) {
            (Some(p), Some(f), Some(i)) => (p, f, i),
            _ => {
                return Err(format!(
                    "`test result:` line {} does not carry all three counts ({}) — a summary \
                     whose counts cannot be read contributes nothing, so the run has no totals",
                    idx + 1,
                    clip_line(line)
                ));
            }
        };
        if !matches!(marker, "ok." | "FAILED.") {
            return Err(format!(
                "`test result:` line {} has unknown outcome marker {marker:?} (expected `ok.` \
                 or `FAILED.`) — an outcome this parser does not know is never read as a pass",
                idx + 1
            ));
        }
        let contradicts = (marker == "ok." && f > 0) || (marker == "FAILED." && f == 0);
        if contradicts {
            return Err(format!(
                "`test result:` line {} says {marker:?} beside failed={f} — an outcome marker and \
                 its own failure count contradict each other, so neither can be counted",
                idx + 1
            ));
        }
        let key = binary
            .clone()
            .unwrap_or_else(|| format!("unattributed: {line}"));
        if let Some((_, first)) = claimed.iter().find(|(k, _)| *k == key) {
            return Err(format!(
                "test binary {key} printed its `test result:` summary on lines {} and {} — \
                 counting both would report one binary's tests twice",
                first + 1,
                idx + 1
            ));
        }
        claimed.push((key, idx));
        total = (total.0 + p, total.1 + f, total.2 + i);
    }
    if claimed.is_empty() {
        return Err("no complete `test result:` summary in host test output".to_string());
    }
    Ok(total)
}

/// A summary line quoted into a refusal reason, short enough that the reason
/// stays on one line. The counts it carries are reported separately and exactly.
fn clip_line(line: &str) -> String {
    let mut clipped: String = line.chars().take(72).collect();
    if line.chars().count() > 72 {
        clipped.push_str("...");
    }
    clipped
}

/// The integer immediately preceding `suffix` inside one `;`-separated
/// summary segment (counts are always `N passed` / `N failed` / `N ignored`).
fn seg_count(segment: &str, suffix: &str) -> Option<usize> {
    segment
        .strip_suffix(suffix)?
        .split_whitespace()
        .last()?
        .parse()
        .ok()
}

/// Decide what a completed host run may report, from the only two things it
/// actually produced: its exit status and the `test result:` summaries it printed.
///
/// Pure — no `Command`, no files, no logging — so the production decision is
/// unit-priced instead of reachable only by running cargo, which is what kept the
/// nonzero-exit refusal untested at the previous head.
///
/// The exit status is judged first and is never subordinate to the parse. A
/// nonzero `cargo test` is a broken run whatever it printed — a failing test, a
/// compile error, an aborted test binary, a signal — and its summaries can read
/// `failed=0` for a suite that never finished, so on a nonzero exit the stage
/// reports no counts at all. The refusal then names the process failure with the
/// exit code the OS actually reported, so a broken run cannot be reported as a
/// parser complaint about unrelated output. `code` is `None` when the process was
/// killed by a signal, and that is said plainly: no exit code is invented for a
/// status the OS did not report.
pub fn host_result_decision(
    success: bool,
    code: Option<i32>,
    summaries: Result<(usize, usize, usize), String>,
) -> Result<(usize, usize, usize), String> {
    if !success {
        let process = match code {
            Some(c) => {
                format!("`cargo test -p xtask` exited with a process failure (exit_code={c})")
            }
            None => "`cargo test -p xtask` was terminated by a signal and reported no exit code \
                     (none is assumed)"
                .to_string(),
        };
        return Err(match summaries {
            Ok(t) => format!(
                "host suite refused: {process}; its printed summaries reported passed={} \
                 failed={} ignored={}, and those counts are not accepted — a nonzero exit beside \
                 a clean-looking summary means the run broke rather than passed, so the stage \
                 reports no numbers",
                t.0, t.1, t.2
            ),
            Err(parse) => format!(
                "host suite refused: {process}; its output also failed to parse ({parse}), which \
                 is a second reason and not the first — counts are never accepted from a failed \
                 process"
            ),
        });
    }
    summaries.map_err(|parse| match code {
        Some(c) => format!(
            "host suite refused: {parse}; the process exited cleanly (exit_code={c}), so its \
             summaries were all there was to judge and they cannot be judged — the stage reports \
             no numbers"
        ),
        None => format!(
            "host suite refused: {parse}; the process reported no exit code, so nothing besides \
             these unreadable summaries could have certified it — the stage reports no numbers"
        ),
    })
}

/// Run the host suite and capture its totals. The subprocess's combined output
/// is written to `log`; the manifest's numbers are that actual output's own
/// `test result:` summaries (never assumed, never read from a stale file).
///
/// Only the mechanics live here: build the command, run it, keep its bytes.
/// Whether the run may report any numbers is `host_result_decision`'s, so the
/// path the CLI takes is the same one the focused tests price.
pub fn run_host_stage(
    log: &Path,
    extra_args: &[&str],
) -> Result<(usize, usize, usize), Box<dyn std::error::Error>> {
    let mut cmd = Command::new("cargo");
    cmd.arg("test").arg("-p").arg("xtask");
    for extra in extra_args {
        cmd.arg(extra);
    }
    cmd.current_dir(crate::build::project_root());
    let out = cmd.output()?;
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    let combined = format!("{text}\n--- stderr ---\n{err}\n");
    fs::write(log, &combined)?;
    host_result_decision(
        out.status.success(),
        out.status.code(),
        parse_cargo_test_summary(&combined),
    )
    .map_err(|reason| -> Box<dyn std::error::Error> { reason.into() })
}

/// Decide, from a completed host stage's own numbers, whether it must fail.
///
/// `filtered` records only that the operator supplied `--host-filter`; it
/// changes the *reason*, never whether zero tests is a failure. A filter that
/// matches nothing prints `0 passed; 0 failed` and exits 0, which is exactly as
/// little evidence of a working suite as the unfiltered equivalent — so the
/// gate cannot be conditioned on the filter's absence, or a stale or misspelled
/// filter name would carry an entire acceptance run on zero tests.
pub fn host_stage_refusal(failed: usize, passed: usize, filtered: bool) -> Option<String> {
    if failed > 0 {
        return Some(format!("{failed} host tests failed"));
    }
    if passed == 0 {
        return Some(if filtered {
            "host suite ran no tests: a filtered `cargo test -p xtask` reported a complete \
             summary with 0 passed, so its filter selected nothing"
                .to_string()
        } else {
            "host suite ran no tests: an unfiltered `cargo test -p xtask` reported a complete \
             summary with 0 passed"
                .to_string()
        });
    }
    None
}

/// What the host stage actually certifies, in the manifest's own words.
///
/// A filtered selection is useful and stays a pass when it ran tests, but it is
/// not the full host suite: without this label a `stage_host=pass` line carrying
/// a hand-picked count reads identically to a whole-suite run, and the required
/// coverage gate downstream cannot tell the two apart from the manifest alone.
pub fn host_stage_detail(filters: &[&str]) -> String {
    if filters.is_empty() {
        return "scope=full-host-suite".to_string();
    }
    format!(
        "scope=filtered-host-selection filters={} certifies only the selected tests, not a full \
         host suite",
        filters.join(",")
    )
}

/// Write evidence a required stage's verdict depends on and return the artifact
/// path to claim for it.
///
/// The write is part of the verdict, not a courtesy. When a stage that the
/// aggregate requires cannot record its own evidence, the only honest reading is
/// a failed stage — and it must claim no artifact, because a manifest that names
/// a file this run did not write certifies a file that does not exist.
pub fn write_required_evidence(path: &Path, text: &str, artifact: &str) -> Result<String, String> {
    match fs::write(path, text) {
        Ok(()) => Ok(artifact.to_string()),
        Err(e) => Err(format!(
            "required evidence {artifact} was not written to {}: {e} — the stage claims no \
             artifact it did not create",
            path.display()
        )),
    }
}

/// The persistence stage's required evidence file, and the artifact it claims
/// relative to the acceptance run directory (the same shape as
/// `stages/host.log` and `stages/coverage.txt`).
const PERSISTENCE_EVIDENCE_FILE: &str = "persistence.txt";
const PERSISTENCE_ARTIFACT: &str = "stages/persistence.txt";

/// Land the persistence stage's required evidence and record what it may claim.
///
/// Both IO steps are part of the verdict. Baseline wrapped them in
/// `if let Ok(()) = fs::create_dir_all(…)` with no else arm and
/// `let _ = fs::write(…)`, discarding the two `Result`s, so a certified handoff
/// whose evidence never landed returned `persistence=pass` having claimed no
/// artifact at all — the manifest then reported a two-boot persistence proof
/// with no `persistence.txt` behind it, and the required aggregate passed on it.
///
/// A directory or write failure fails the stage with an explicit
/// persistence-evidence reason and claims nothing, folded onto any reason the
/// record already carries (see [`StageRecord::fold_fail`]). Everything else the
/// stage observed — its two boot contexts, counts, hashes, detail and timing —
/// is left untouched, so a refused record still shows what actually ran.
fn record_persistence_evidence(rec: &mut StageRecord, evidence_dir: &Path, text: &str) {
    let outcome = match fs::create_dir_all(evidence_dir) {
        Ok(()) => write_required_evidence(
            &evidence_dir.join(PERSISTENCE_EVIDENCE_FILE),
            text,
            PERSISTENCE_ARTIFACT,
        ),
        Err(e) => Err(format!(
            "required evidence {PERSISTENCE_ARTIFACT} could not be recorded: its directory {} was \
             not created: {e} — the stage claims no artifact it did not create",
            evidence_dir.display()
        )),
    };
    match outcome {
        Ok(artifact) => rec.artifact = Some(artifact),
        Err(reason) => rec.fold_fail(reason),
    }
}

/// Fold an uncovered required capability into a coverage stage's verdict.
///
/// A stage that already failed because it could not record its evidence must
/// keep saying so: the second reason is appended, never substituted, or the
/// manifest would report only the last thing noticed.
pub fn add_unmet_capability(verdict: &StageVerdict, unmet_reason: &str) -> StageVerdict {
    match verdict {
        StageVerdict::Fail(already) => {
            StageVerdict::Fail(format!("{already}; also unmet {unmet_reason}"))
        }
        StageVerdict::Pass => StageVerdict::Fail(unmet_reason.to_string()),
    }
}

/// Turn a `runner::TestReport` into a stage record verdict.
fn report_verdict(report: &runner::TestReport) -> StageVerdict {
    if report.fail_count() > 0 || report.timeout_count() > 0 {
        return StageVerdict::Fail(format!(
            "{} failed, {} timed out",
            report.fail_count(),
            report.timeout_count()
        ));
    }
    if !report.boot_ok {
        return StageVerdict::Fail("guest boot did not hand off to the kernel".into());
    }
    if !report.suite_complete {
        return StageVerdict::Fail("suite did not reach [TEST:SUITE_COMPLETE]".into());
    }
    if let Err(e) = report.validate() {
        return StageVerdict::Fail(format!("report failed validation: {e}"));
    }
    StageVerdict::Pass
}

/// One profile's suite run inside the matrix stage: the stage record plus the
/// raw report and profile facts the required-coverage gate draws evidence from.
#[derive(Debug)]
pub struct ProfileRun {
    pub stage: StageRecord,
    /// Present when the guest run produced a usable suite report (hard launch
    /// failures leave this `None`; the stage record then carries the failure).
    pub context: Option<crate::coverage::Context>,
}

/// Run one machine profile's full guest suite. The run directory is kept and
/// recorded as evidence.
pub fn run_profile_stage(name: &str) -> ProfileRun {
    let mut rec = StageRecord::new(&format!("profile[{name}]"));
    let profile = match crate::machine::load_profile(name) {
        Ok(p) => p,
        Err(e) => {
            rec.fail(format!("machine profile not available: {e}"));
            return ProfileRun {
                stage: rec,
                context: None,
            };
        }
    };
    let mut config = QemuConfig::default();
    config.apply_profile(&profile);
    match runner::run_tests(&config, None, true) {
        Ok(report) => {
            rec.passed = report.pass_count();
            rec.failed = report.fail_count();
            rec.skipped = report.skip_count();
            rec.timeout = report.timeout_count();
            rec.detail = format!(
                "run={} complete={} boot_ok={}",
                report.run_id.as_deref().unwrap_or("n/a"),
                report.suite_complete,
                report.boot_ok
            );
            rec.verdict = report_verdict(&report);
            let context = if matches!(rec.verdict, StageVerdict::Pass) {
                Some(crate::coverage::Context {
                    label: format!("profile[{name}]"),
                    kind: crate::coverage::ContextKind::Profile,
                    cpus: profile.cpus,
                    machine: profile.machine.clone(),
                    has_ro_fs: profile.devices.virtio_fatfs,
                    has_rw_fs: profile.devices.virtio_fatfs_rw,
                    report,
                })
            } else {
                None
            };
            ProfileRun {
                stage: rec,
                context,
            }
        }
        Err(e) => {
            let e = e.to_string();
            if e.contains("unfinished") || e.to_lowercase().contains("timeout") {
                rec.timeout = 1;
            }
            rec.fail(e);
            ProfileRun {
                stage: rec,
                context: None,
            }
        }
    }
}

/// The persistence stage record plus the suite contexts its writer and
/// verifier boots produced, for the required-coverage gate.
#[derive(Debug)]
pub struct PersistenceRuns {
    pub stage: StageRecord,
    /// Writer/verifier contexts; empty when the handoff could not be run.
    pub contexts: Vec<crate::coverage::Context>,
}

/// The real writer→verifier persistence handoff on the writable FAT volume.
///
/// Writer boot establishes `/wdata/PERSIST.TXT` on a fresh volume; the writer
/// run directory then becomes a certified **writable-volume shelf** — the
/// harness writes a `fatfs-shelf-identity.txt` marker recording the captured
/// bytes' sha and the same-run binding (born-in-harness identity, G3). The
/// verifier boot reuses exactly those bytes via `AIOS_FATFS_RW_REUSE` and must
/// VERIFY, never re-establish. Regeneration (ignoring reuse → fresh empty
/// volume) and wrong-volume substitution are refused by the shelf seal and by
/// the guest's own VERIFIED marker. Both fixture images are hashed from *their
/// own run directories*, independently (G3b). The certified equality is the
/// *booted-bytes* identity (writer capture == what the verifier booted), never
/// a pre/post-mutation comparison (C3, clause 5): the verifier's runtime
/// writes legitimately change its own volume. On a tree without the RW-FAT
/// profile the stage refuses with an explicit reason instead of silently
/// degrading.
pub fn run_persistence_stage(evidence_dir: &Path) -> PersistenceRuns {
    let mut rec = StageRecord::new("persistence");
    let fail = |rec: StageRecord| PersistenceRuns {
        stage: rec,
        contexts: Vec::new(),
    };
    let profile = match crate::machine::load_profile(RW_PROFILE) {
        Ok(p) => p,
        Err(e) => {
            rec.fail(format!(
                "persistence requires the merged RW-FAT harness ({RW_PROFILE} profile): {e}"
            ));
            return fail(rec);
        }
    };
    let mut config = QemuConfig::default();
    config.apply_profile(&profile);
    let ro = profile.devices.virtio_fatfs;
    let rw = profile.devices.virtio_fatfs_rw;
    let cpus = profile.cpus;
    let machine = profile.machine.clone();

    let writer = match runner::run_tests(&config, None, true) {
        Ok(w) => w,
        Err(e) => {
            rec.fail(format!("writer run failed: {e}"));
            return fail(rec);
        }
    };
    let writer_run_id = match writer.run_id.as_deref().map(str::to_string) {
        Some(id) => id,
        None => {
            rec.fail("writer report carries no run id");
            return fail(rec);
        }
    };
    let writer_dir = crate::run::artifacts_root().join(&writer_run_id);
    let writer_img = writer_dir.join(crate::fatfs_shelf::SCRATCH_IMAGE);
    if !writer_img.is_file() {
        rec.fail(format!(
            "writer produced no wdata volume: {}",
            writer_img.display()
        ));
        return fail(rec);
    }

    // The writer run directory becomes the certified writable-volume shelf:
    // born-in-harness identity sealing the captured bytes + same-run binding.
    let shelf = match crate::fatfs_shelf::preserve_fatfs_shelf(&writer_dir) {
        Ok(info) => info,
        Err(e) => {
            rec.fail(format!("cannot seal the writable-volume shelf: {e}"));
            return fail(rec);
        }
    };
    let writer_sha = shelf.preserved_sha256.clone();

    // Verifier boots the writer's captured bytes (REUSE), so the booted-bytes
    // identity is the writer capture. Unset REUSE means the mer harness would
    // regenerate an empty volume — the cert's VerifierEstablishedInstead and
    // the shelf seal both refuse that silently.
    const REUSE: &str = "AIOS_FATFS_RW_REUSE";
    let prior = std::env::var_os(REUSE);
    std::env::set_var(REUSE, &writer_img);
    let result = runner::run_tests(&config, None, true);
    match &prior {
        Some(v) => std::env::set_var(REUSE, v),
        None => std::env::remove_var(REUSE),
    }
    let verifier = match result {
        Ok(v) => v,
        Err(e) => {
            rec.fail(format!("verifier run failed: {e}"));
            return fail(rec);
        }
    };
    let verifier_run_id = match verifier.run_id.as_deref().map(str::to_string) {
        Some(id) => id,
        None => {
            rec.fail("verifier report carries no run id");
            return fail(rec);
        }
    };
    let verifier_dir = crate::run::artifacts_root().join(&verifier_run_id);
    let verifier_img = verifier_dir.join(crate::fatfs_shelf::SCRATCH_IMAGE);
    if !verifier_img.is_file() {
        rec.fail(format!(
            "verifier produced no wdata volume: {}",
            verifier_img.display()
        ));
        return fail(rec);
    }
    // Independent hash from the verifier's own run directory (G3b). Post-run
    // mutations are expected; this value is evidence, never compared for
    // equality with the writer capture.
    let verifier_sha = match crate::provenance::sha256_file(&verifier_img) {
        Ok(s) => s,
        Err(e) => {
            rec.fail(format!("cannot hash verifier fixture: {e}"));
            return fail(rec);
        }
    };
    // Belt: the shelf must still verify after both boots (writer file was not
    // swapped while the stage ran).
    let shelf_ok = if writer_sha == shelf.preserved_sha256 {
        crate::fatfs_shelf::verify_fatfs_shelf(&writer_dir).is_ok()
    } else {
        false
    };
    if !shelf_ok {
        rec.fail("writable-volume shelf failed verification after the handoff");
        return fail(rec);
    }

    let writer_log = match fs::read_to_string(writer_dir.join("serial.log")) {
        Ok(t) => t,
        Err(e) => {
            rec.fail(format!("cannot read writer serial log: {e}"));
            return fail(rec);
        }
    };
    let verifier_log = match fs::read_to_string(verifier_dir.join("serial.log")) {
        Ok(t) => t,
        Err(e) => {
            rec.fail(format!("cannot read verifier serial log: {e}"));
            return fail(rec);
        }
    };

    // The certification's fixture equality is the booted-bytes identity: both
    // sides are the writer capture (the verifier booted exactly these bytes).
    // The verifier's *post-run* independent hash is recorded but not compared.
    let cert = persist::certify_persistent_handoff(
        &writer_log,
        &verifier_log,
        &writer_sha,
        &writer_sha,
        true,
        true,
    );

    match cert {
        Ok(cert) => {
            rec.detail = format!(
                "verified_bytes={} writer_run={} verifier_run={} shelf=sealed",
                cert.verified_bytes, writer_run_id, verifier_run_id
            );
            // The five evidence columns the failure-evidence contract demands
            // (operation / synchronization / reboot-mount / content / outcome),
            // stated separately and never conflated. A certified handoff is the
            // strongest form of all five: the verifier booted the writer's
            // exact bytes and the guest itself VERIFIED the protected content.
            let operation_completed = "writer SUITE_COMPLETE + persist.marker ESTABLISHED";
            let synchronization_succeeded = format!(
                "ESTABLISHED content byte-identical on the verifier boot ({})",
                cert.verified_bytes
            );
            let rebooted_image_mounted =
                "verifier booted the writer's captured bytes (AIOS_FATFS_RW_REUSE) and mounted /wdata (persist.marker VERIFIED)";
            let content_verified = format!(
                "protected file content matches a prior boot's write exactly ({} bytes)",
                cert.verified_bytes
            );
            let recovery_outcome = "complete";
            // Landing this text is a step whose failure is a verdict, not a
            // detail: see [`record_persistence_evidence`].
            let evidence = format!(
                "report=persistence-stage\nwriter_run={writer_run_id}\n\
                 verifier_run={verifier_run_id}\n\
                 writer_fixture_sha256={writer_sha}\n\
                 verifier_fixture_sha256={verifier_sha}\n\
                 shelf_identity={}\n\
                 verified_bytes={}\n\
                 equality=writer_capture_(booted-bytes identity)\n\
                 operation_completed={operation_completed}\n\
                 synchronization_succeeded={synchronization_succeeded}\n\
                 rebooted_image_mounted={rebooted_image_mounted}\n\
                 content_verified={content_verified}\n\
                 recovery_outcome={recovery_outcome}\n",
                crate::fatfs_shelf::FATFS_SHELF_IDENTITY,
                cert.verified_bytes
            );
            record_persistence_evidence(&mut rec, evidence_dir, &evidence);
            rec.detail.push_str(&format!(
                " writer_sha256={writer_sha} verifier_sha256={verifier_sha}"
            ));
            let contexts = vec![
                crate::coverage::Context {
                    label: "persistence[writer]".to_string(),
                    kind: crate::coverage::ContextKind::PersistenceWriter,
                    cpus,
                    machine: machine.clone(),
                    has_ro_fs: ro,
                    has_rw_fs: rw,
                    report: writer,
                },
                crate::coverage::Context {
                    label: "persistence[verifier]".to_string(),
                    kind: crate::coverage::ContextKind::PersistenceVerifier,
                    cpus,
                    machine,
                    has_ro_fs: ro,
                    has_rw_fs: rw,
                    report: verifier,
                },
            ];
            // The row's own counts, taken from the two boots it just ran.
            //
            // They used to print `passed=0:failed=0:skipped=0:timeout=0` for a
            // stage that had booted the entire guest battery twice, and because the
            // writable profile is booted *only* by this stage those zeros were the
            // manifest's sole account of it. Summed across both boots, the way the
            // soak stage sums across its iterations, with `boots=2` named below.
            for ctx in &contexts {
                rec.passed = rec.passed.saturating_add(ctx.report.pass_count());
                rec.failed = rec.failed.saturating_add(ctx.report.fail_count());
                rec.skipped = rec.skipped.saturating_add(ctx.report.skip_count());
                rec.timeout = rec.timeout.saturating_add(ctx.report.timeout_count());
            }
            // A certified handoff is not a clean suite.
            //
            // `report_verdict` is the identical predicate the profile matrix applies
            // to a boot, so a writable-volume boot that failed tests cannot fold into
            // `persistence=pass` here while the same report would fail a profile row
            // there. The verdict is applied after the counts and the evidence file, so
            // a refused stage still reports what it observed.
            if let Some(why) = contexts
                .iter()
                .find_map(|ctx| match report_verdict(&ctx.report) {
                    StageVerdict::Fail(why) => Some(format!("{} boot: {why}", ctx.label)),
                    _ => None,
                })
            {
                // Folded, not assigned: when the evidence also refused, the
                // boot reason must not erase the missing `persistence.txt`.
                rec.fold_fail(why);
            } else {
                rec.detail = format!("boots=2 {}", rec.detail);
            }
            PersistenceRuns {
                stage: rec,
                contexts,
            }
        }
        Err(why) => {
            rec.fail(format!("persistence refused: {why}"));
            fail(rec)
        }
    }
}

/// Run the bounded soak stage and fold its verdict.
///
/// `machine` optionally selects the endurance profile (e.g. `fatfs_rw` so the
/// soak also exercises the filesystem/block fixture gates); `None` keeps the
/// default single-CPU base machine described by [`soak::run_soak`].
pub fn run_soak_stage(machine: Option<&str>, iterations: usize) -> StageRecord {
    let mut rec = StageRecord::new("soak");
    let mut config = QemuConfig::default();
    if let Some(name) = machine {
        match crate::machine::load_profile(name) {
            Ok(profile) => {
                config.apply_profile(&profile);
                rec.detail = format!("machine={name}");
            }
            Err(e) => {
                rec.fail(format!("soak machine profile not available: {e}"));
                return rec;
            }
        }
    }
    match crate::soak::run_soak(&config, iterations, true) {
        Ok(report) => {
            let (verdict, reason) = report.verdict();
            for r in &report.records {
                rec.passed += r.totals.passed;
                rec.failed += r.totals.failed;
                rec.skipped += r.totals.skipped;
                rec.timeout += r.totals.timeout;
            }
            rec.detail = format!(
                "{}iterations={iterations} verdict={verdict} reason={reason}",
                if rec.detail.is_empty() {
                    String::new()
                } else {
                    format!("{} ", rec.detail)
                }
            );
            if verdict != "PASS" {
                rec.fail(format!("soak {verdict}: {reason}"));
            }
        }
        Err(e) => rec.fail(format!("soak run failed: {e}")),
    }
    rec
}

/// Aggregate a run: every required stage must be present, every recorded stage
/// must have run and passed. Absent required stages are a hard failure — a
/// manifest can never pass because a stage did not run.
pub fn aggregate(stages: &[StageRecord], required: &[&str]) -> (&'static str, String) {
    if stages.is_empty() {
        return ("FAIL", "no stages were recorded".to_string());
    }
    for name in required {
        if !stages.iter().any(|s| s.name == *name) {
            return (
                "FAIL",
                format!("required stage missing: {name} (cannot pass on absent evidence)"),
            );
        }
    }
    let failed: Vec<&StageRecord> = stages.iter().filter(|s| !s.is_pass()).collect();
    if !failed.is_empty() {
        return (
            "FAIL",
            failed
                .iter()
                .map(|s| format!("{}: {}", s.name, describe_verdict(&s.verdict)))
                .collect::<Vec<_>>()
                .join("; "),
        );
    }
    ("PASS", "every stage passed".to_string())
}

fn describe_verdict(verdict: &StageVerdict) -> String {
    match verdict {
        StageVerdict::Pass => "PASS".to_string(),
        StageVerdict::Fail(why) => format!("FAIL ({why})"),
    }
}

fn stage_line(rec: &StageRecord, rev: Option<&str>) -> String {
    let (verdict, why) = match &rec.verdict {
        StageVerdict::Pass => ("pass", "".to_string()),
        StageVerdict::Fail(reason) => ("fail", format!(" reason=\"{reason}\"")),
    };
    let artifact = rec
        .artifact
        .as_deref()
        .map(|a| format!(" artifact=\"{a}\""))
        .unwrap_or_default();
    let rev = rev
        .map(|r| format!(" rev=\"{r}\""))
        .unwrap_or_else(|| " rev=\"none\"".to_string());
    let elapsed = rec
        .elapsed_secs
        .map(|s| format!(" elapsed_secs=\"{s:.3}\""))
        .unwrap_or_default();
    let host = rec
        .host
        .as_deref()
        .map(|h| format!(" host=\"{h}\""))
        .unwrap_or_default();
    format!(
        "stage_{}={}:passed={}:failed={}:skipped={}:timeout={}{}{}{}{}{}{}\n",
        rec.name,
        verdict,
        rec.passed,
        rec.failed,
        rec.skipped,
        rec.timeout,
        rev,
        artifact,
        elapsed,
        host,
        why,
        if rec.detail.is_empty() {
            String::new()
        } else {
            format!(" detail=\"{}\"", rec.detail)
        }
    )
}

/// The machine-readable acceptance manifest: git state, every stage with its
/// own skips/timeouts + the exact source revision that stage executed, and the
/// aggregate verdict.
pub fn render_manifest(git: &GitState, stages: &[StageRecord]) -> String {
    let mut out = String::from("report=acceptance\n");
    let (verdict, reason) = aggregate(stages, REQUIRED_STAGES);
    out.push_str(&git.to_text());
    let rev = git.short_commit.as_deref();
    for rec in stages {
        out.push_str(&stage_line(rec, rev));
    }
    out.push_str(&format!("verdict={verdict}\nverdict_reason={reason}\n"));
    out
}

/// [`render_manifest`] plus the host resource context captured when the run
/// started, so an acceptance record carries per-stage elapsed/budget/progress
/// evidence (stages) next to the host it ran on (CP3).
pub fn render_manifest_with_host_snapshot(
    git: &GitState,
    stages: &[StageRecord],
    host: &HostSnapshot,
) -> String {
    let mut text = render_manifest(git, stages);
    let host_text = format!(
        "host_cpus={}\nhost_load1={}\nhost_mem_available_kb={}\nhost_started_unix={}\n",
        host.cpus, host.load_1, host.mem_available_kb, host.unix
    );
    // Keep `report=acceptance` first; insert the start-of-run host context
    // right after it.
    if let Some(rest) = text.strip_prefix("report=acceptance\n") {
        text = format!("report=acceptance\n{host_text}{rest}");
    }
    text
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(text: &str) -> StageRecord {
        StageRecord::new(text)
    }

    fn fail(text: &str, why: &str) -> StageRecord {
        let mut rec = StageRecord::new(text);
        rec.verdict = StageVerdict::Fail(why.to_string());
        rec
    }

    /// A stage list that satisfies `REQUIRED_STAGES` (used by tests that only
    /// exercise a specific stage or the renderer).
    fn full_stage_set() -> [StageRecord; 6] {
        [
            ok("build"),
            ok("host"),
            ok("profile[smp2]"),
            ok("persistence"),
            ok("soak"),
            ok("coverage"),
        ]
    }

    #[test]
    fn host_summary_parses_pass_ignored_and_failed() {
        let ok_line = "test result: ok. 502 passed; 0 failed; 8 ignored; 0 measured; 0 filtered out; finished in 2.03s\n";
        assert_eq!(parse_cargo_test_summary(ok_line).unwrap(), (502, 0, 8));

        let failed_line =
            "test result: FAILED. 3 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out\n";
        assert_eq!(parse_cargo_test_summary(failed_line).unwrap(), (3, 2, 0));

        // Cargo prints one summary line per test binary and no aggregate line, so
        // the run's totals are the sum of every complete line. Taking only the last
        // — the previous behaviour — made a failure in an earlier binary invisible:
        // a last-line parser returns (502, 0, 8) here and reports a clean suite for
        // a run that failed two tests.
        let multi = format!("test result: FAILED. 3 passed; 2 failed; 0 ignored;\n{ok_line}");
        assert_eq!(parse_cargo_test_summary(&multi).unwrap(), (505, 2, 8));
    }

    #[test]
    fn host_summary_requires_test_output() {
        let empty = "Building...\nCompiling xtask...\nno summary anywhere\n";
        assert!(parse_cargo_test_summary(empty).is_err());
    }

    #[test]
    fn guest_skips_are_recorded_but_stage_can_still_pass() {
        let mut rec = ok("profile[fatfs]");
        rec.skipped = 1;
        rec.passed = 185;
        assert!(rec.is_pass());
        let mut stages = full_stage_set();
        stages[2] = rec;
        let text = render_manifest(&GitState::default(), &stages);
        assert!(text.contains("stage_profile[fatfs]=pass:passed=185:failed=0:skipped=1:timeout=0"));
    }

    #[test]
    fn guest_timeout_fails_the_stage_even_with_zero_failures() {
        let mut rec = ok("profile[smp2]");
        rec.passed = 160;
        rec.timeout = 1;
        // The report_verdict path is what flags it; emulate its decision here.
        rec.verdict = StageVerdict::Fail("1 timed out".to_string());
        assert!(!rec.is_pass());
        let mut stages = full_stage_set();
        stages[2] = rec;
        assert_eq!(aggregate(&stages, REQUIRED_STAGES).0, "FAIL");
    }

    #[test]
    fn aggregate_fails_on_any_single_stage_failure() {
        let mut stages = full_stage_set();
        stages[2] = fail("profile[smp8]", "2 failed");
        assert_eq!(aggregate(&stages, REQUIRED_STAGES).0, "FAIL");
    }

    #[test]
    fn aggregate_fails_when_a_required_stage_is_absent() {
        // A manifest that lost its persistence & coverage stages entirely must
        // not pass; absence is a failure, not a silent pass.
        let stages = [ok("build"), ok("host"), ok("profile[smp2]")];
        let (verdict, reason) = aggregate(&stages, REQUIRED_STAGES);
        assert_eq!(verdict, "FAIL");
        assert!(reason.contains("required stage missing"), "{reason}");
    }

    #[test]
    fn manifest_renders_stage_verdicts_and_git_state() {
        let git = GitState {
            dirty: false,
            ..GitState::default()
        };

        let mut stages = full_stage_set();
        let mut build = ok("build");
        build.detail = "disk.img sha256=e3b0c44298fc1c149afbf4c8996fb92".to_string();
        let mut host = ok("host");
        host.passed = 502;
        host.skipped = 8;
        stages[0] = build;
        stages[1] = host;
        let text = render_manifest(&git, &stages);

        assert!(text.contains("report=acceptance"), "{text}");
        assert!(text.contains("verdict=PASS"), "{text}");
        assert!(text.contains("git_dirty=0"), "{text}");
        assert!(
            text.contains("stage_host=pass:passed=502:failed=0:skipped=8:timeout=0"),
            "{text}"
        );
    }

    #[test]
    fn a_failed_guest_assertion_fails_the_aggregate() {
        // [TEST:FAIL] from the guest (a failed assertion, e.g. a content
        // mismatch in a file test) must surface as an aggregate failure, and a
        // passing boot/totals can never mask it.
        let mut report = runner::TestReport {
            boot_ok: true,
            suite_complete: true,
            ..runner::TestReport::default()
        };
        report.results.push(crate::protocol::TestResult::Pass {
            name: "ipc.echo".to_string(),
            details: None,
        });
        report.results.push(crate::protocol::TestResult::Fail {
            name: "file.read_small".to_string(),
            reason: "content mismatch".to_string(),
        });
        let verdict = report_verdict(&report);
        assert!(matches!(verdict, StageVerdict::Fail(_)));
        let mut stages = full_stage_set();
        let mut rec = ok("profile[fatfs]");
        rec.verdict = verdict;
        stages[2] = rec;
        assert_eq!(aggregate(&stages, REQUIRED_STAGES).0, "FAIL");
    }

    #[test]
    fn failed_manifest_renders_fail_verdict_with_reason() {
        let mut stages = full_stage_set();
        stages[4] = fail("soak", "growth");
        let text = render_manifest(&GitState::default(), &stages);
        assert!(text.contains("verdict=FAIL"), "{text}");
        assert!(text.contains("soak"), "{text}");
    }

    #[test]
    fn empty_stage_list_never_passes() {
        assert_eq!(aggregate(&[], REQUIRED_STAGES).0, "FAIL");
    }

    #[test]
    fn finish_records_elapsed_and_host_evidence() {
        // CP3: a stage's verdict carries its own wall-clock elapsed time and
        // the host resource context observed at that moment.
        let mut rec = ok("host");
        let snapshot = HostSnapshot {
            cpus: 8,
            load_1: 1.5,
            mem_available_kb: 4_000_000,
            unix: 1_700_000_000,
        };
        rec.finish(12.75, &snapshot);
        assert_eq!(rec.elapsed_secs, Some(12.75));
        let host = rec.host.expect("host context recorded");
        assert!(host.contains("cpus=8"), "{host}");
        assert!(host.contains("load1=1.5"), "{host}");
        assert!(host.contains("mem_available_kb=4000000"), "{host}");
    }

    #[test]
    fn manifest_with_host_snapshot_keeps_report_first_and_adds_context() {
        let snapshot = HostSnapshot {
            cpus: 8,
            load_1: 0.5,
            mem_available_kb: 4_000_000,
            unix: 1_700_000_000,
        };
        let text =
            render_manifest_with_host_snapshot(&GitState::default(), &full_stage_set(), &snapshot);
        assert!(
            text.starts_with("report=acceptance\n"),
            "report line must stay first"
        );
        assert!(text.contains("host_cpus=8"), "{text}");
        assert!(text.contains("host_load1=0.5"), "{text}");
        assert!(text.contains("host_mem_available_kb=4000000"), "{text}");
        assert!(text.contains("verdict=PASS"), "{text}");
    }

    #[test]
    fn stage_line_appends_elapsed_and_host_after_verdict_fields() {
        // The `:passed=...:timeout=N` prefix must stay a contiguous prefix so
        // parsers that keyed on it keep working.
        let mut rec = ok("profile[smp2]");
        rec.passed = 160;
        rec.host = Some("cpus=8 load1=0.3 mem_available_kb=1 at_unix=2".to_string());
        rec.elapsed_secs = Some(42.5);
        let line = stage_line(&rec, Some("abc1234"));
        assert!(
            line.starts_with("stage_profile[smp2]=pass:passed=160:failed=0:skipped=0:timeout=0"),
            "{line}"
        );
        assert!(line.contains("elapsed_secs=\"42.500\""), "{line}");
        assert!(line.contains("host=\"cpus=8 load1=0.3"), "{line}");
    }

    #[test]
    fn host_snapshot_collect_reads_the_proc_context() {
        // The snapshot must be usable on the real host without failing it.
        let snap = HostSnapshot::collect();
        assert!(snap.cpus > 0, "expected logical CPUs: {snap:?}");
        assert!(snap.unix > 0, "expected a timestamp: {snap:?}");
    }

    /// The fail-open closed here: `passed == 0` was refused only when no
    /// `--host-filter` was supplied, so a filter matching nothing — which prints
    /// a complete `0 passed; 0 failed` summary and exits 0 — passed the host
    /// stage and let the aggregate certify a run that tested nothing.
    #[test]
    fn zero_pass_host_stage_refuses_whether_filtered_or_not() {
        let unfiltered = host_stage_refusal(0, 0, false).expect("unfiltered zero-pass must fail");
        assert!(unfiltered.contains("ran no tests"), "{unfiltered}");

        let filtered = host_stage_refusal(0, 0, true).expect("filtered zero-pass must fail");
        assert!(filtered.contains("ran no tests"), "{filtered}");
        assert!(
            filtered.contains("filter selected nothing"),
            "the reason must say the filter, not the suite, is what found nothing: {filtered}"
        );
    }

    /// The other half of the gate: a filtered run that actually ran tests stays
    /// useful, and a real failure still outranks the zero-pass wording.
    #[test]
    fn positive_host_counts_pass_while_any_failure_still_refuses() {
        assert_eq!(host_stage_refusal(0, 12, true), None);
        assert_eq!(host_stage_refusal(0, 502, false), None);
        assert_eq!(
            host_stage_refusal(2, 500, true),
            Some("2 host tests failed".to_string())
        );
        assert_eq!(
            host_stage_refusal(3, 0, false),
            Some("3 host tests failed".to_string())
        );
    }

    #[test]
    fn filtered_host_stage_declares_its_own_scope() {
        assert_eq!(host_stage_detail(&[]), "scope=full-host-suite");
        let detail = host_stage_detail(&["coverage::", "host_test"]);
        assert!(
            detail.starts_with("scope=filtered-host-selection"),
            "{detail}"
        );
        assert!(detail.contains("filters=coverage::,host_test"), "{detail}");
        assert!(detail.contains("not a full"), "{detail}");
    }

    #[test]
    fn zero_pass_filtered_host_stage_fails_the_aggregate() {
        let mut stages = full_stage_set();
        let mut host = ok("host");
        host.detail = host_stage_detail(&["typo_test_name"]);
        host.verdict = StageVerdict::Fail(
            host_stage_refusal(host.failed, host.passed, true).expect("zero-pass must fail"),
        );
        stages[1] = host;
        let (verdict, reason) = aggregate(&stages, REQUIRED_STAGES);
        assert_eq!(verdict, "FAIL");
        assert!(reason.contains("host: FAIL ("), "{reason}");
        assert!(reason.contains("ran no tests"), "{reason}");
        let text = render_manifest(&GitState::default(), &stages);
        assert!(text.contains("verdict=FAIL"), "{text}");
        assert!(text.contains("scope=filtered-host-selection"), "{text}");
    }

    #[test]
    fn positive_filtered_host_stage_keeps_the_aggregate_passing() {
        // Negative control for the test above: the same wiring with a positive
        // count must stay PASS, or the repair would refuse every filtered run
        // and the zero-pass assertion would prove nothing.
        let mut stages = full_stage_set();
        let mut host = ok("host");
        host.passed = 12;
        host.detail = host_stage_detail(&["coverage::"]);
        if let Some(reason) = host_stage_refusal(host.failed, host.passed, true) {
            host.verdict = StageVerdict::Fail(reason);
        }
        stages[1] = host;
        assert_eq!(aggregate(&stages, REQUIRED_STAGES).0, "PASS");
    }

    #[test]
    fn required_evidence_write_returns_the_artifact_and_lands_the_bytes() {
        let dir = tempfile::TempDir::new().expect("disposable evidence dir");
        let path = dir.path().join("coverage.txt");
        let artifact =
            write_required_evidence(&path, "capabilities exercised 6/6\n", "stages/coverage.txt")
                .expect("a writable path must succeed");
        assert_eq!(artifact, "stages/coverage.txt");
        assert_eq!(
            fs::read_to_string(&path).expect("read the evidence back"),
            "capabilities exercised 6/6\n"
        );
    }

    #[test]
    fn required_evidence_write_failure_refuses_with_a_reason() {
        let dir = tempfile::TempDir::new().expect("disposable evidence dir");
        // A directory holding the evidence's name is a real write error, not a
        // simulated one — the same `create`/`truncate` any full or read-only or
        // racing run would hit.
        let path = dir.path().join("coverage.txt");
        fs::create_dir(&path).expect("occupy the evidence name");
        let reason =
            write_required_evidence(&path, "capabilities exercised 6/6\n", "stages/coverage.txt")
                .expect_err("the write must fail");
        assert!(reason.contains("stages/coverage.txt"), "{reason}");
        assert!(reason.contains("claims no artifact"), "{reason}");
    }

    #[test]
    fn unwritten_coverage_evidence_fails_the_stage_and_claims_nothing() {
        let dir = tempfile::TempDir::new().expect("disposable evidence dir");
        let path = dir.path().join("missing").join("coverage.txt");
        fs::create_dir_all(&path).expect("occupy the evidence name with a directory");

        let mut cov = ok("coverage");
        cov.passed = 6;
        match write_required_evidence(&path, "capabilities exercised 6/6\n", "stages/coverage.txt")
        {
            Ok(artifact) => cov.artifact = Some(artifact),
            Err(reason) => cov.verdict = StageVerdict::Fail(reason),
        }
        assert!(
            !cov.is_pass(),
            "a stage that lost its evidence must not pass"
        );
        assert_eq!(cov.artifact, None, "no artifact may be claimed unwritten");

        let mut stages = full_stage_set();
        stages[5] = cov;
        let (verdict, reason) = aggregate(&stages, REQUIRED_STAGES);
        assert_eq!(verdict, "FAIL");
        assert!(
            reason.contains("coverage: FAIL (required evidence"),
            "{reason}"
        );
        let text = render_manifest(&GitState::default(), &stages);
        let cov_line = text
            .lines()
            .find(|line| line.starts_with("stage_coverage="))
            .expect("coverage stage rendered");
        assert!(
            !cov_line.contains("artifact="),
            "the manifest named evidence this run never wrote: {cov_line}"
        );
    }

    #[test]
    fn written_coverage_evidence_keeps_its_artifact_row() {
        // Negative control for the test above: the renderer does emit an
        // `artifact=` field when one is claimed, so the absence asserted there
        // measures the repair and not a renderer that never prints the field.
        let mut cov = ok("coverage");
        cov.passed = 6;
        cov.artifact = Some("stages/coverage.txt".to_string());
        let mut stages = full_stage_set();
        stages[5] = cov;
        assert_eq!(aggregate(&stages, REQUIRED_STAGES).0, "PASS");
        let text = render_manifest(&GitState::default(), &stages);
        let cov_line = text
            .lines()
            .find(|line| line.starts_with("stage_coverage="))
            .expect("coverage stage rendered");
        assert!(
            cov_line.contains("artifact=\"stages/coverage.txt\""),
            "{cov_line}"
        );
    }

    #[test]
    fn unmet_capability_is_folded_into_an_existing_evidence_failure() {
        // Losing the report and leaving a required capability uncovered are two
        // separate facts; the second must not replace the first, or the run
        // would read as a plain coverage miss with its evidence fault hidden.
        let dir = tempfile::TempDir::new().expect("disposable evidence dir");
        let path = dir.path().join("missing").join("coverage.txt");
        fs::create_dir_all(&path).expect("occupy the evidence name with a directory");
        let written = write_required_evidence(&path, "text", "stages/coverage.txt");
        let mut verdict = StageVerdict::Pass;
        if let Err(reason) = written {
            verdict = StageVerdict::Fail(reason);
        }
        verdict = add_unmet_capability(&verdict, "disk_full: never exercised");
        let text = describe_verdict(&verdict);
        assert!(text.starts_with("FAIL (required evidence"), "{text}");
        assert!(text.contains("also unmet disk_full"), "{text}");

        // And the standalone unmet case still reads as its own reason, with no
        // leftover evidence wording from the branch above.
        let only_unmet =
            describe_verdict(&add_unmet_capability(&StageVerdict::Pass, "smp: no run"));
        assert_eq!(only_unmet, "FAIL (smp: no run)");
    }

    /// Header, compile and summary lines in the shape `cargo test -p xtask`
    /// actually printed at head 57703e3 (retained focused log), so the attribution
    /// rules below are priced against real output, not invented text.
    const CARGO_RUN_OUTPUT: &str = concat!(
        "   Compiling xtask v0.1.0\n",
        "    Finished `test` profile [unoptimized + debuginfo] target(s) in 0.12s\n",
        "     Running unittests src/main.rs (target/debug/deps/xtask-1a1a51f56bdd1679)\n",
        "test result: ok. 24 passed; 0 failed; 0 ignored; 0 measured; 811 filtered out; \
         finished in 0.01s\n",
    );

    /// The refusal whose nonzero-exit path had no unit row: cargo exited 101 while
    /// printing a summary that looks clean. The stage must report no numbers, and
    /// the reason must be the process failure with the real exit code — not a parser
    /// complaint, which would misdescribe a broken run as unreadable output.
    #[test]
    fn nonzero_exit_with_a_clean_summary_refuses_and_names_the_exit_code() {
        let reason = host_result_decision(false, Some(101), Ok((502, 0, 8)))
            .expect_err("a nonzero exit cannot report counts");
        assert!(reason.contains("process failure"), "{reason}");
        assert!(reason.contains("exit_code=101"), "{reason}");
        assert!(reason.contains("not accepted"), "{reason}");
        assert!(
            !reason.contains("does not carry all three counts"),
            "the reason must not be a parse refusal: {reason}"
        );
        assert!(
            !reason.contains("no complete `test result:` summary"),
            "the reason must not be a parse refusal: {reason}"
        );
    }

    #[test]
    fn nonzero_exit_with_a_failing_summary_still_names_the_process_failure() {
        let reason = host_result_decision(false, Some(101), Ok((3, 2, 0)))
            .expect_err("a failing suite that also broke cannot report counts");
        assert!(reason.contains("exit_code=101"), "{reason}");
        assert!(reason.contains("process failure"), "{reason}");
        // What it printed is quoted, as evidence of what was refused, and those
        // counts are still not accepted.
        assert!(reason.contains("failed=2"), "{reason}");
        assert!(reason.contains("not accepted"), "{reason}");
    }

    /// A run that died can also print nothing readable. Then the parse problem is
    /// the second fact, never the headline: a compile error must not be recorded as
    /// "the summaries did not parse", which reads like a harness bug and hides which
    /// command failed.
    #[test]
    fn a_broken_run_that_also_failed_to_parse_is_refused_on_its_status() {
        let parsed = parse_cargo_test_summary("   Compiling xtask v0.1.0\nno summary at all\n");
        assert!(parsed.is_err(), "fixture must be unreadable");
        let reason = host_result_decision(false, Some(101), parsed)
            .expect_err("a nonzero exit cannot report counts");
        assert!(
            reason.starts_with(
                "host suite refused: `cargo test -p xtask` exited with a process failure \
                 (exit_code=101)"
            ),
            "the exit status must lead the reason: {reason}"
        );
        assert!(
            reason.contains("second reason and not the first"),
            "{reason}"
        );
    }

    /// The fabricated default this closes: the baseline wrote `code.unwrap_or(-1)`
    /// into both refusal strings, so a signal-killed run reported a cargo exit code
    /// it never had.
    #[test]
    fn a_signal_terminated_run_reports_the_signal_and_invents_no_exit_code() {
        let reason = host_result_decision(false, None, Ok((24, 0, 0)))
            .expect_err("a killed run cannot report counts");
        assert!(reason.contains("terminated by a signal"), "{reason}");
        assert!(reason.contains("none is assumed"), "{reason}");
        assert!(!reason.contains("exit_code="), "{reason}");
    }

    /// The other direction of the same distinction: a zero exit whose output cannot
    /// be read is refused on its summaries alone and must not borrow the process
    /// failure wording — otherwise "process failure" would name a command that
    /// exited 0.
    #[test]
    fn a_clean_exit_with_no_summary_refuses_without_borrowing_a_process_reason() {
        let parsed = parse_cargo_test_summary(
            "    Finished `test` profile [unoptimized + debuginfo] target(s) in 0.12s\n",
        );
        let reason = host_result_decision(true, Some(0), parsed)
            .expect_err("an unreadable run cannot report counts");
        assert!(
            reason.contains("no complete `test result:` summary"),
            "{reason}"
        );
        assert!(reason.contains("exit_code=0"), "{reason}");
        assert!(
            !reason.contains("process failure"),
            "a clean exit must not be described as a process failure: {reason}"
        );
    }

    #[test]
    fn a_complete_valid_summary_keeps_the_numbers_cargo_printed() {
        let totals =
            parse_cargo_test_summary(CARGO_RUN_OUTPUT).expect("real cargo bytes must parse");
        assert_eq!(totals, (24, 0, 0));
        assert_eq!(
            host_result_decision(true, Some(0), Ok(totals)).ok(),
            Some((24, 0, 0)),
            "a clean exit with a readable summary reports exactly its own numbers"
        );
    }

    /// Two layers in series, so neither swallows the other: this helper decides
    /// whether the stage gets numbers at all, and the numbers it hands over are
    /// still refused by the zero-pass gate added at the previous head.
    #[test]
    fn a_run_that_tested_nothing_still_reaches_the_stage_gate() {
        let zero = "test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; \
                    811 filtered out; finished in 0.00s\n";
        let totals = parse_cargo_test_summary(zero).expect("a complete zero summary still parses");
        assert_eq!(
            host_result_decision(true, Some(0), Ok(totals)).ok(),
            Some((0, 0, 0)),
            "the status layer accepts the counts; the stage layer is what refuses them"
        );
        let reason = host_stage_refusal(0, 0, false).expect("zero-pass must still fail closed");
        assert!(reason.contains("ran no tests"), "{reason}");
    }

    /// A truncated tail used to be skipped silently and the rest summed, so a run
    /// whose second binary tore reported the first binary's totals as the whole
    /// suite's. An unreadable line is now a refusal, because the honest reading of
    /// "part of the output cannot be read" is "this run has no totals".
    #[test]
    fn a_torn_summary_line_refuses_instead_of_being_dropped() {
        let torn = concat!(
            "test result: FAILED. 500 passed; 2 failed; 8 ignored; 0 measured; \
             0 filtered out; finished in 2.03s\n",
            "test result: ok. 3 passed; 0 f\n",
        );
        let reason = parse_cargo_test_summary(torn).expect_err("a torn tail cannot be summed");
        assert!(
            reason.contains("does not carry all three counts"),
            "{reason}"
        );
        assert!(
            reason.contains("line 2"),
            "it must say which line: {reason}"
        );
        assert!(
            host_result_decision(true, Some(0), Err(reason)).is_err(),
            "a clean exit beside an unreadable summary still reports no counts"
        );
    }

    #[test]
    fn a_summary_whose_marker_and_counts_disagree_refuses() {
        let claims_pass = "test result: ok. 24 passed; 2 failed; 0 ignored; 0 measured; \
                           0 filtered out; finished in 0.01s\n";
        let reason = parse_cargo_test_summary(claims_pass)
            .expect_err("ok. beside failed=2 is contradictory");
        assert!(reason.contains("contradict each other"), "{reason}");
        assert!(reason.contains("failed=2"), "{reason}");

        // The mirror case: a run saying FAILED while reporting no failures at all is
        // just as unjudgeable, and must not be summed into a pass.
        let claims_fail = "test result: FAILED. 24 passed; 0 failed; 0 ignored; 0 measured; \
                           0 filtered out; finished in 0.01s\n";
        let reason = parse_cargo_test_summary(claims_fail).expect_err("FAILED. beside failed=0");
        assert!(reason.contains("contradict each other"), "{reason}");
    }

    /// An outcome marker this parser does not know is refused rather than defaulted
    /// — never "treat it as ok because the counts look fine".
    #[test]
    fn an_unknown_outcome_marker_refuses_instead_of_defaulting() {
        let text = "test result: aborted. 24 passed; 0 failed; 0 ignored; 0 measured; \
                    0 filtered out; finished in 0.01s\n";
        let reason = parse_cargo_test_summary(text).expect_err("an unknown marker is unreadable");
        assert!(reason.contains("unknown outcome marker"), "{reason}");
        assert!(reason.contains("aborted"), "{reason}");
    }

    /// The duplicate class: cargo names each binary on a heading before its summary,
    /// and that heading's artifact hash changes per rebuild. Two summaries under one
    /// binary therefore mean the output was repeated, and summing them would report
    /// one binary's tests twice — 48 passed for a suite of 24.
    #[test]
    fn one_binary_printing_two_summaries_refuses_instead_of_doubling() {
        let repeated = concat!(
            "     Running unittests src/main.rs (target/debug/deps/xtask-1a1a51f56bdd1679)\n",
            "test result: ok. 24 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; \
             finished in 0.01s\n",
            "     Running unittests src/main.rs (target/debug/deps/xtask-9f8e7d6c5b4a3928)\n",
            "test result: ok. 24 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; \
             finished in 0.02s\n",
        );
        let reason = parse_cargo_test_summary(repeated)
            .expect_err("one binary cannot be counted into the totals twice");
        assert!(reason.contains("unittests src/main.rs"), "{reason}");
        assert!(reason.contains("lines 2 and 4"), "{reason}");
        assert!(reason.contains("twice"), "{reason}");

        // Same rule with no heading at all: a byte-identical repeat of one summary
        // is the same double count.
        let solo = "test result: ok. 12 passed; 0 failed; 0 ignored; 0 measured; \
                    0 filtered out; finished in 0.01s\n";
        let doubled = format!("{solo}{solo}");
        assert!(
            parse_cargo_test_summary(&doubled).is_err(),
            "an unattributed identical repeat must also refuse"
        );
    }

    /// The control that keeps the row above honest: cargo really does print one
    /// summary per test binary, and distinct binaries must still be summed — if this
    /// refused too, the duplicate rule would be indistinguishable from a blanket
    /// refusal of any multi-binary run.
    #[test]
    fn separate_binaries_under_their_own_headings_sum_their_real_counts() {
        let multi = concat!(
            "     Running unittests src/main.rs (target/debug/deps/xtask-1a1a51f56bdd1679)\n",
            "test result: ok. 24 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; \
             finished in 0.01s\n",
            "   Doc-tests xtask\n",
            "test result: FAILED. 3 passed; 1 failed; 2 ignored; 0 measured; 0 filtered out; \
             finished in 0.02s\n",
        );
        assert_eq!(
            parse_cargo_test_summary(multi).expect("distinct binaries must still be summed"),
            (27, 1, 2)
        );
    }

    /// The reason a failing record carries, for the evidence rows below that read
    /// it in more than one place.
    fn fail_reason(rec: &StageRecord) -> String {
        match &rec.verdict {
            StageVerdict::Fail(why) => why.clone(),
            StageVerdict::Pass => panic!("expected a failing verdict, got PASS"),
        }
    }

    /// A report satisfying every clause `report_verdict` applies, so the rows
    /// below price the evidence contract instead of failing on a boot they never
    /// ran.
    fn clean_boot_report(passed: usize) -> runner::TestReport {
        let mut report = runner::TestReport {
            boot_ok: true,
            suite_complete: true,
            reported_passed: passed,
            reported_failed: 0,
            ..runner::TestReport::default()
        };
        report
            .results
            .extend((0..passed).map(|idx| crate::protocol::TestResult::Pass {
                name: format!("fs.persist_cycle_{idx}"),
                details: None,
            }));
        report
    }

    /// The two boot contexts a certified handoff produces, with the real
    /// writer/verifier kinds and labels, so coverage in these fixtures is handed
    /// what the stage hands it.
    fn certified_boot_contexts(passed: usize) -> Vec<crate::coverage::Context> {
        [
            (
                "persistence[writer]",
                crate::coverage::ContextKind::PersistenceWriter,
            ),
            (
                "persistence[verifier]",
                crate::coverage::ContextKind::PersistenceVerifier,
            ),
        ]
        .into_iter()
        .map(|(label, kind)| crate::coverage::Context {
            label: label.to_string(),
            kind,
            cpus: 2,
            machine: "fatfs_rw".to_string(),
            has_ro_fs: true,
            has_rw_fs: true,
            report: clean_boot_report(passed),
        })
        .collect()
    }

    const PERSISTENCE_EVIDENCE_TEXT: &str = concat!(
        "report=persistence-stage\n",
        "writer_run=offline-writer-1\n",
        "verifier_run=offline-verifier-1\n",
        "verified_bytes=2048\n",
        "recovery_outcome=complete\n",
    );

    /// One writer boot whose suite failed, through the same report shape the stage
    /// folds at `persistence[writer]`.
    fn boot_with_a_failed_case(contexts: &mut [crate::coverage::Context]) {
        let writer = &mut contexts[0];
        writer.report.reported_failed = 1;
        writer
            .report
            .results
            .push(crate::protocol::TestResult::Fail {
                name: "fs.persist_cycle_20".to_string(),
                reason: "content mismatch".to_string(),
            });
    }

    /// The fail-open closed here: the certified branch wrapped its two IO steps in
    /// `if let Ok(()) = fs::create_dir_all(…)` with no else arm and
    /// `let _ = fs::write(…)`, discarded both `Result`s and never set `artifact`,
    /// so a persistence stage could report `pass` with no `persistence.txt` behind
    /// it and the required aggregate passed on that.
    #[test]
    fn persistence_evidence_lands_its_bytes_and_claims_the_relative_artifact() {
        let dir = tempfile::TempDir::new().expect("disposable evidence dir");
        let mut rec = ok("persistence");
        rec.passed = 40;

        record_persistence_evidence(&mut rec, dir.path(), PERSISTENCE_EVIDENCE_TEXT);

        assert!(
            rec.is_pass(),
            "evidence that landed must not fail the stage: {:?}",
            rec.verdict
        );
        assert_eq!(
            rec.artifact.as_deref(),
            Some("stages/persistence.txt"),
            "the artifact is relative to the acceptance run directory"
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("persistence.txt")).expect("read the evidence back"),
            PERSISTENCE_EVIDENCE_TEXT,
            "the bytes claimed must be the bytes written"
        );

        let mut stages = full_stage_set();
        stages[3] = rec;
        assert_eq!(aggregate(&stages, REQUIRED_STAGES).0, "PASS");
        let manifest = render_manifest(&GitState::default(), &stages);
        let line = manifest
            .lines()
            .find(|line| line.starts_with("stage_persistence="))
            .expect("persistence stage rendered");
        assert!(
            line.contains("artifact=\"stages/persistence.txt\""),
            "{line}"
        );
    }

    /// A directory holding the evidence file's name is a real write error — the
    /// same one a full, read-only or racing run hits — and it now belongs to the
    /// verdict instead of being discarded.
    #[test]
    fn persistence_evidence_write_refusal_fails_the_stage_and_claims_no_artifact() {
        let dir = tempfile::TempDir::new().expect("disposable evidence dir");
        fs::create_dir(dir.path().join("persistence.txt")).expect("occupy the evidence name");

        let mut rec = ok("persistence");
        rec.passed = 40;
        record_persistence_evidence(&mut rec, dir.path(), PERSISTENCE_EVIDENCE_TEXT);

        let reason = fail_reason(&rec);
        assert!(
            reason.contains("required evidence stages/persistence.txt was not written"),
            "{reason}"
        );
        assert!(reason.contains("claims no artifact"), "{reason}");
        assert_eq!(rec.artifact, None, "no artifact may be claimed unwritten");

        let mut stages = full_stage_set();
        stages[3] = rec;
        let (verdict, aggregate_text) = aggregate(&stages, REQUIRED_STAGES);
        assert_eq!(verdict, "FAIL");
        assert!(
            aggregate_text.contains("persistence: FAIL (required evidence stages/persistence.txt"),
            "{aggregate_text}"
        );
        let manifest = render_manifest(&GitState::default(), &stages);
        let line = manifest
            .lines()
            .find(|line| line.starts_with("stage_persistence="))
            .expect("persistence stage rendered");
        assert!(
            !line.contains("artifact="),
            "the manifest named evidence this run never wrote: {line}"
        );
    }

    /// The other discarded `Result`: when the directory itself cannot be created
    /// the baseline skipped the write and still returned a passing record. The
    /// refusal must also leave the file that blocked it exactly as it found it.
    #[test]
    fn persistence_evidence_directory_refusal_fails_the_stage_without_touching_the_foreign_file() {
        let dir = tempfile::TempDir::new().expect("disposable evidence dir");
        let occupied = dir.path().join("stages");
        let foreign = "a file this lane does not own, in the way of the evidence directory\n";
        fs::write(&occupied, foreign).expect("occupy the parent name with a regular file");

        let mut rec = ok("persistence");
        rec.passed = 40;
        record_persistence_evidence(&mut rec, &occupied, PERSISTENCE_EVIDENCE_TEXT);

        let reason = fail_reason(&rec);
        assert!(
            reason.contains("required evidence stages/persistence.txt could not be recorded"),
            "{reason}"
        );
        assert!(reason.contains("was not created"), "{reason}");
        assert!(reason.contains("claims no artifact"), "{reason}");
        assert_eq!(rec.artifact, None);
        assert!(!rec.is_pass());
        assert_eq!(
            fs::read_to_string(&occupied).expect("the foreign file must still be readable"),
            foreign,
            "a refused adapter must not alter or delete a file it does not own"
        );
    }

    /// Losing the evidence file is a verdict, not a memory hole: the aggregate
    /// needs the reason and the coverage gate needs the two boots that actually
    /// ran, so counts, hashes, timing and contexts all survive the refusal.
    #[test]
    fn refused_persistence_evidence_keeps_the_certified_boots_and_their_counts() {
        let dir = tempfile::TempDir::new().expect("disposable evidence dir");
        fs::create_dir(dir.path().join("persistence.txt")).expect("occupy the evidence name");

        let mut rec = ok("persistence");
        rec.passed = 40;
        rec.skipped = 2;
        rec.detail = "verified_bytes=2048 writer_sha256=aaaa verifier_sha256=bbbb".to_string();
        rec.finish(
            12.5,
            &HostSnapshot {
                cpus: 2,
                load_1: 1.5,
                mem_available_kb: 4_000_000,
                unix: 1_700_000_000,
            },
        );
        let contexts = certified_boot_contexts(20);

        record_persistence_evidence(&mut rec, dir.path(), PERSISTENCE_EVIDENCE_TEXT);

        assert!(!rec.is_pass());
        assert_eq!(rec.artifact, None);
        assert_eq!(rec.passed, 40, "the row must still account for both boots");
        assert_eq!(rec.skipped, 2);
        assert!(rec.detail.contains("verified_bytes=2048"), "{}", rec.detail);
        assert!(rec.detail.contains("writer_sha256=aaaa"), "{}", rec.detail);
        assert_eq!(rec.elapsed_secs, Some(12.5));
        assert!(
            rec.host.as_deref().is_some_and(|h| h.contains("cpus=2")),
            "{:?}",
            rec.host
        );

        // The contexts belong to the boots, not to the evidence file: coverage
        // still sees two real, clean runs of the writable profile.
        assert_eq!(contexts.len(), 2);
        for ctx in &contexts {
            assert!(
                matches!(report_verdict(&ctx.report), StageVerdict::Pass),
                "{}: {:?}",
                ctx.label,
                ctx.report
            );
        }
        assert_eq!(
            contexts[0].report.pass_count() + contexts[1].report.pass_count(),
            rec.passed,
            "the counts the record carries are the ones the boots produced"
        );
    }

    /// The adapter folds rather than assigns, so a record that already carried a
    /// certification refusal keeps naming it when the evidence then also fails.
    #[test]
    fn a_prior_persistence_refusal_survives_the_evidence_failure() {
        let dir = tempfile::TempDir::new().expect("disposable evidence dir");
        fs::create_dir(dir.path().join("persistence.txt")).expect("occupy the evidence name");

        let mut rec = ok("persistence");
        rec.fail("persistence refused: two-boot certification unavailable");
        record_persistence_evidence(&mut rec, dir.path(), PERSISTENCE_EVIDENCE_TEXT);

        let reason = fail_reason(&rec);
        assert!(
            reason.starts_with("persistence refused: two-boot certification unavailable"),
            "the first reason must lead: {reason}"
        );
        assert!(
            reason.contains("also required evidence stages/persistence.txt"),
            "{reason}"
        );
        assert_eq!(rec.artifact, None);
    }

    /// Both halves of the stage can break at once, and the aggregate prints only
    /// this record's reason: the boot fold used to `rec.fail(why)` and let a
    /// failing boot overwrite the missing-evidence reason, so the run read as a
    /// plain boot failure with its absent `persistence.txt` hidden. Priced through
    /// the real predicate (`report_verdict`) and the real fold (`fold_fail`); the
    /// `find_map` that names the boot is the production one inside
    /// `run_persistence_stage`, which these fixtures never call.
    #[test]
    fn a_failing_boot_does_not_erase_the_missing_persistence_evidence() {
        let dir = tempfile::TempDir::new().expect("disposable evidence dir");
        fs::create_dir(dir.path().join("persistence.txt")).expect("occupy the evidence name");

        let mut rec = ok("persistence");
        rec.passed = 40;
        record_persistence_evidence(&mut rec, dir.path(), PERSISTENCE_EVIDENCE_TEXT);

        let mut contexts = certified_boot_contexts(20);
        boot_with_a_failed_case(&mut contexts);
        let why = contexts
            .iter()
            .find_map(|ctx| match report_verdict(&ctx.report) {
                StageVerdict::Fail(why) => Some(format!("{} boot: {why}", ctx.label)),
                _ => None,
            })
            .expect("the failing writer boot must be named");
        rec.fold_fail(why);

        let reason = fail_reason(&rec);
        assert!(
            reason.contains("required evidence stages/persistence.txt was not written"),
            "the missing evidence must survive the boot failure: {reason}"
        );
        assert!(
            reason.contains("also persistence[writer] boot: 1 failed, 0 timed out"),
            "{reason}"
        );
        let described = describe_verdict(&rec.verdict);
        assert!(described.contains("required evidence"), "{described}");
        assert!(
            described.contains("persistence[writer] boot"),
            "{described}"
        );

        let mut stages = full_stage_set();
        let artifact_free = rec.artifact.is_none();
        stages[3] = rec;
        let (verdict, aggregate_text) = aggregate(&stages, REQUIRED_STAGES);
        assert_eq!(verdict, "FAIL");
        assert!(
            aggregate_text.contains("also persistence[writer] boot"),
            "{aggregate_text}"
        );
        let manifest = render_manifest(&GitState::default(), &stages);
        let line = manifest
            .lines()
            .find(|line| line.starts_with("stage_persistence="))
            .expect("persistence stage rendered");
        assert!(line.contains("reason=\"required evidence"), "{line}");
        assert!(line.contains("also persistence[writer] boot"), "{line}");
        assert!(artifact_free && !line.contains("artifact="), "{line}");
    }

    /// The control that keeps the row above honest: with the evidence landed, the
    /// same failing boot folds exactly one reason and the artifact written this
    /// run stays claimed. Without it, "both reasons" would be indistinguishable
    /// from a fold that always doubles.
    #[test]
    fn a_failing_boot_with_landed_evidence_reports_only_the_boot_and_keeps_its_artifact() {
        let dir = tempfile::TempDir::new().expect("disposable evidence dir");
        let mut rec = ok("persistence");
        record_persistence_evidence(&mut rec, dir.path(), PERSISTENCE_EVIDENCE_TEXT);
        assert!(rec.is_pass(), "fixture: the evidence must land first");

        let mut contexts = certified_boot_contexts(20);
        boot_with_a_failed_case(&mut contexts);
        let why = contexts
            .iter()
            .find_map(|ctx| match report_verdict(&ctx.report) {
                StageVerdict::Fail(why) => Some(format!("{} boot: {why}", ctx.label)),
                _ => None,
            })
            .expect("the failing writer boot must be named");
        rec.fold_fail(why);

        assert_eq!(
            fail_reason(&rec),
            "persistence[writer] boot: 1 failed, 0 timed out",
            "one failure must not read as two"
        );
        assert_eq!(
            rec.artifact.as_deref(),
            Some("stages/persistence.txt"),
            "evidence this run did write stays claimed"
        );
    }

    /// Folding onto a passing stage is a plain first reason: no leftover separator
    /// and no trace of the wording that only appears on a second failure.
    #[test]
    fn folding_a_reason_onto_a_passing_stage_is_a_plain_first_reason() {
        let mut rec = ok("persistence");
        rec.fold_fail("required evidence stages/persistence.txt was not written");
        assert_eq!(
            describe_verdict(&rec.verdict),
            "FAIL (required evidence stages/persistence.txt was not written)"
        );
    }
}
