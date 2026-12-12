//! Real guest persistence certification (Checkpoint 6).
//!
//! This module is the OpenCode side of the agreed **writer/verifier
//! persistence contract** — the guest-side half is Claude's
//! `docs/GUEST_PERSISTENCE_TEST_CONTRACT.md` (branch
//! `agent/claude-fs-resilience`). It certifies a persistence handoff from
//! the *content-bearing* serial markers the guest itself emits, never from
//! exit codes alone, and never from matching image hashes alone:
//!
//! * **Writer boot** (VM A) must log
//!   `persist.marker: ESTABLISHED -- wrote 31 bytes ...` bracketed by
//!   `[TEST:BEGIN] persist.marker` / `[TEST:PASS] persist.marker`, and the
//!   suite must reach the pass verdict (derived from zero-failure
//!   `[TEST:SUITE_COMPLETE]` totals, see [`validation_pass`]).
//! * **Verifier boot** (VM B) must log the load-bearing line
//!   `persist.marker: VERIFIED -- content matches a prior boot's write exactly (31 bytes)`.
//!   The writer and verifier fixture images must hash identically (the
//!   certified shelf is byte-locked from writer capture to verifier boot —
//!   the mechanism is `crate::twoboot`'s shelf, applied to
//!   `scratch-fatfs-rw.img`).
//!
//! Every check below is a pure function over log text + hashes, so the
//! identical code path certifies a live gate (`cargo xtask persist-contract`)
//! and is covered by host tests that fabricate each failure the contract
//! names: absent marker, failed writer/verifier, regenerated/wrong image,
//! stale artifact, truncated serial, interrupted/incomplete run.
//!
//! The screenshot rule from the contract is enforced structurally: a
//! verifier that logs `ESTABLISHED` (image regenerated, reuse not honored)
//! is a hard refusal, exactly as fatal as an explicit marker failure.
//!
//! Interrupted-write observations are a **distinct, weaker category**:
//! a clean verifier boot after an interrupted writer proves the mount path
//! is robust, never that the interrupted file's content is correct, unless
//! a direct read-back marker for that exact file exists in the verifier log.

use crate::metadata::GitState;

/// Fixed byte length the guest writes for the persistence marker
/// (`b"persisted-across-a-real-reboot\n"`, the writer and verifier both
/// print exactly this count).
pub const PERSIST_EXPECTED_BYTES: usize = 31;

// ── Writer/verifier marker evidence ─────────────────────────────────────────

/// The branch the guest's `persist.marker` self-test took ("which side of
/// the two-boot demo this run was").
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PersistBranch {
    /// `/wdata/PERSIST.TXT` was absent; the run created and flushed it.
    Established { bytes: usize },
    /// `/wdata/PERSIST.TXT` was present and matched byte-for-byte.
    Verified { bytes: usize },
    /// The test reported failure (or the marker line conflicts).
    Failed(String),
    /// No decisive marker line found in the log.
    Missing,
}

/// What the serial log says about `persist.marker` for one boot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersistenceEvidence {
    pub begin_seen: bool,
    pub pass_seen: bool,
    pub branch: PersistBranch,
    /// The most recent occurrence of `persist.marker: ...` if any.
    pub marker_line: Option<String>,
}

/// Parse one boot's persistence evidence from its serial log.
pub fn parse_persistence_evidence(log: &str) -> PersistenceEvidence {
    let mut begin = false;
    let mut pass = false;
    let mut branch = PersistBranch::Missing;
    let mut marker_line = None;
    for raw in log.lines() {
        let line = raw.trim().trim_end_matches('\r');
        if line.starts_with("[TEST:BEGIN] persist.marker") {
            begin = true;
        }
        if line.starts_with("[TEST:PASS] persist.marker") {
            pass = true;
        }
        if let Some(rest) = line.strip_prefix("[TEST:FAIL] persist.marker") {
            branch = PersistBranch::Failed(rest.trim().trim_start_matches(':').trim().to_string());
            marker_line = Some(line.to_string());
        }
        if let Some(rest) = line.strip_prefix("persist.marker: ") {
            marker_line = Some(line.to_string());
            if let Some(n) = established_bytes(rest) {
                branch = PersistBranch::Established { bytes: n };
            } else if let Some(n) = verified_bytes(rest) {
                branch = PersistBranch::Verified { bytes: n };
            } else {
                // A persistence line that matches neither known template is
                // still decisive — it contradicts the contract.
                branch = PersistBranch::Failed(format!("unrecognized persistence line: {rest}"));
            }
        }
    }
    PersistenceEvidence {
        begin_seen: begin,
        pass_seen: pass,
        branch,
        marker_line,
    }
}

/// `ESTABLISHED -- wrote N bytes for a future boot to verify`
fn established_bytes(rest: &str) -> Option<usize> {
    let rest = rest.strip_prefix("ESTABLISHED -- wrote ")?;
    let n = rest
        .split_once(" bytes for a future boot to verify")?
        .0
        .trim()
        .parse()
        .ok()?;
    Some(n)
}

/// `VERIFIED -- content matches a prior boot's write exactly (N bytes)`
fn verified_bytes(rest: &str) -> Option<usize> {
    let rest = rest.strip_prefix("VERIFIED -- content matches a prior boot's write exactly (")?;
    let n = rest.split_once(" bytes)")?.0.trim().parse().ok()?;
    Some(n)
}

// ── Whole-suite sanity helpers (over raw log text) ──────────────────────────

/// True when the suite reached its summary line at all.
pub fn suite_complete_present(log: &str) -> bool {
    log.lines().any(|l| {
        l.trim()
            .trim_end_matches('\r')
            .contains("[TEST:SUITE_COMPLETE]")
    })
}

/// True when the suite reached the pass state.
///
/// `VALIDATION: PASS` is a *harness-side* verdict computed from the guest's
/// serial output; a raw serial capture therefore does not contain it. It is
/// derived here conservatively from the same raw evidence the harness uses.
/// Either honest signal is accepted — clean zero-failure suite totals, or an
/// explicit `VALIDATION: PASS` — and any `[TEST:FAIL]` marker, any
/// `VALIDATION: FAIL`, any fatal line, or totals that report failures make
/// it a fail, the conservative proxy for "VALIDATION not PASS".
pub fn validation_pass(log: &str) -> bool {
    if fatal_present(log) {
        return false;
    }
    let lines: Vec<&str> = log
        .lines()
        .map(|l| l.trim().trim_end_matches('\r'))
        .collect();
    if lines.iter().any(|l| l.starts_with("[TEST:FAIL]")) {
        return false;
    }
    if lines.iter().any(|l| l.contains("VALIDATION: FAIL")) {
        return false;
    }
    let totals = reported_suite_totals(log);
    if let Some((_, failed, _)) = totals {
        if failed != 0 {
            return false;
        }
    }
    // A suite must give at least one honest pass signal: clean totals or an
    // explicit PASS verdict.
    totals.is_some() || lines.iter().any(|l| l.contains("VALIDATION: PASS"))
}

/// True when the log carries an obviously fatal kernel line.
pub fn fatal_present(log: &str) -> bool {
    log.lines().any(|l| {
        let l = l.trim().trim_end_matches('\r');
        l.contains("KERNEL PANIC") || l.contains("KERNEL PANIC:") || l.contains("PANIC:")
    })
}

/// The suite totals reported by `[TEST:SUITE_COMPLETE]`, if present.
pub fn reported_suite_totals(log: &str) -> Option<(usize, usize, usize)> {
    let line = log
        .lines()
        .map(|l| l.trim().trim_end_matches('\r'))
        .find(|l| l.contains("[TEST:SUITE_COMPLETE]"))?;
    let info = crate::protocol::parse_suite_complete(line)?;
    Some((info.passed, info.failed, info.skipped.unwrap_or(0)))
}

// ── Certification ───────────────────────────────────────────────────────────

/// Why a two-boot persistence handoff is refused. A refusal is a hard error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PersistRefusal {
    /// Writer did not establish the marker (or its markers disagree).
    WriterNotEstablished(String),
    /// Writer's persist.marker test failed explicitly.
    WriterTestFailed(String),
    /// Writer suite did not reach VALIDATION: PASS / SUITE_COMPLETE.
    WriterSuiteIncomplete(String),
    /// Verifier's marker was anything other than VERIFIED.
    VerifierNotVerified(String),
    /// Verifier *re-established* the marker — the image was regenerated or
    /// reuse was not honored. The contract's single most important failure.
    VerifierEstablishedInstead,
    /// Verifier's persist.marker test failed explicitly (content mismatch).
    VerifierTestFailed(String),
    /// Writer and verifier disagree on the marker's byte length.
    ByteCountMismatch { writer: usize, verifier: usize },
    /// The verifier fixture bytes differ from the certified writer shelf.
    FixtureHashMismatch {
        writer_sha256: String,
        verifier_sha256: String,
    },
    /// `write` succeeded but `[TEST:PASS] persist.marker` never appeared.
    MarkerPassMissing,
    /// Build/provenance gate did not certify the executed artifacts.
    ProvenanceStale(String),
    /// Either log is truncated (no suite-complete) or fatally panicked.
    TruncatedOrFatal(String),
    /// The verifier's fixtures were not byte-identical to the writer's.
    HashProvided(String),
}

impl std::fmt::Display for PersistRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PersistRefusal::WriterNotEstablished(why) => {
                write!(f, "writer did not establish the persistence marker: {why}")
            }
            PersistRefusal::WriterTestFailed(why) => {
                write!(f, "writer persist.marker test failed: {why}")
            }
            PersistRefusal::WriterSuiteIncomplete(why) => {
                write!(f, "writer suite incomplete: {why}")
            }
            PersistRefusal::VerifierNotVerified(why) => {
                write!(f, "verifier did not verify the prior write: {why}")
            }
            PersistRefusal::VerifierEstablishedInstead => write!(
                f,
                "verifier re-established the marker instead of verifying it — \
                 the image was regenerated or AIOS_FATFS_RW_REUSE was not honored"
            ),
            PersistRefusal::VerifierTestFailed(why) => {
                write!(
                    f,
                    "verifier persist.marker test failed (content mismatch?): {why}"
                )
            }
            PersistRefusal::ByteCountMismatch { writer, verifier } => write!(
                f,
                "writer/verifier disagree on the marker byte count: {writer} vs {verifier}"
            ),
            PersistRefusal::FixtureHashMismatch {
                writer_sha256,
                verifier_sha256,
            } => write!(
                f,
                "verifier fixture {verifier_sha256} differs from the certified writer shelf \
                 {writer_sha256} — the wrong or a regenerated image was booted"
            ),
            PersistRefusal::MarkerPassMissing => write!(
                f,
                "marker branch passed but [TEST:PASS] persist.marker was never logged"
            ),
            PersistRefusal::ProvenanceStale(why) => {
                write!(
                    f,
                    "stale kernel/user artifacts refused by the build gate: {why}"
                )
            }
            PersistRefusal::TruncatedOrFatal(why) => {
                write!(f, "truncated or fatally-interrupted run: {why}")
            }
            PersistRefusal::HashProvided(why) => write!(f, "hash input problem: {why}"),
        }
    }
}

/// A certified clean-shutdown persistence handoff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersistentHandoffCert {
    pub writer: PersistenceEvidence,
    pub verifier: PersistenceEvidence,
    /// Byte-for-byte identical across both boots (`== PERSIST_EXPECTED_BYTES`).
    pub verified_bytes: usize,
    /// `scratch-fatfs-rw.img` sha256 as captured from the writer run.
    pub writer_fixture_sha256: String,
}

/// The full two-boot persistence gate over raw logs + hashes.
///
/// Fatal on any contract condition: absent/broken markers, explicit test
/// failure, `ESTABLISHED` on the verifier (regenerated image), byte-count
/// disagreement, fixture hash mismatch, stale provenance, truncated serial
/// or an incomplete run.
pub fn certify_persistent_handoff(
    writer_log: &str,
    verifier_log: &str,
    writer_fixture_sha256: &str,
    verifier_fixture_sha256: &str,
    writer_provenance_ok: bool,
    verifier_provenance_ok: bool,
) -> Result<PersistentHandoffCert, PersistRefusal> {
    // General run health first: truncated logs and explicit panics are fatal
    // on either side regardless of the marker lines.
    for (side, log) in [("writer", writer_log), ("verifier", verifier_log)] {
        if fatal_present(log) {
            return Err(PersistRefusal::TruncatedOrFatal(format!(
                "{side} log carries a fatal line"
            )));
        }
        if !suite_complete_present(log) {
            return Err(PersistRefusal::TruncatedOrFatal(format!(
                "{side} log has no [TEST:SUITE_COMPLETE] — serial truncated or run incomplete"
            )));
        }
    }
    if !writer_provenance_ok {
        return Err(PersistRefusal::ProvenanceStale(
            "writer executed artifacts not certified".to_string(),
        ));
    }
    if !verifier_provenance_ok {
        return Err(PersistRefusal::ProvenanceStale(
            "verifier executed artifacts not certified".to_string(),
        ));
    }
    if writer_fixture_sha256.trim().is_empty() || verifier_fixture_sha256.trim().is_empty() {
        return Err(PersistRefusal::HashProvided(
            "fixture sha256 must be provided for both boots".to_string(),
        ));
    }
    if writer_fixture_sha256 != verifier_fixture_sha256 {
        return Err(PersistRefusal::FixtureHashMismatch {
            writer_sha256: writer_fixture_sha256.to_string(),
            verifier_sha256: verifier_fixture_sha256.to_string(),
        });
    }

    let writer_ev = parse_persistence_evidence(writer_log);
    let verifier_ev = parse_persistence_evidence(verifier_log);

    // Writer: must establish, and only establish.
    if !writer_ev.begin_seen {
        return Err(PersistRefusal::WriterNotEstablished(
            "no [TEST:BEGIN] persist.marker".to_string(),
        ));
    }
    match &writer_ev.branch {
        PersistBranch::Established { bytes } => {
            if *bytes != PERSIST_EXPECTED_BYTES {
                return Err(PersistRefusal::ByteCountMismatch {
                    writer: *bytes,
                    verifier: PERSIST_EXPECTED_BYTES,
                });
            }
        }
        PersistBranch::Failed(reason) => {
            return Err(PersistRefusal::WriterTestFailed(reason.clone()));
        }
        PersistBranch::Missing => {
            return Err(PersistRefusal::WriterNotEstablished(
                "no ESTABLISHED marker line".to_string(),
            ));
        }
        PersistBranch::Verified { .. } => {
            return Err(PersistRefusal::WriterNotEstablished(
                "writer boot should establish, not verify (was the image reused?)".to_string(),
            ));
        }
    }
    if !writer_ev.pass_seen {
        return Err(PersistRefusal::MarkerPassMissing);
    }

    // Verifier: must verify, and only verify.
    if !verifier_ev.begin_seen {
        return Err(PersistRefusal::VerifierNotVerified(
            "no [TEST:BEGIN] persist.marker".to_string(),
        ));
    }
    match &verifier_ev.branch {
        PersistBranch::Verified { bytes } => {
            if *bytes != PERSIST_EXPECTED_BYTES {
                return Err(PersistRefusal::ByteCountMismatch {
                    writer: *bytes,
                    verifier: PERSIST_EXPECTED_BYTES,
                });
            }
        }
        PersistBranch::Established { .. } => {
            return Err(PersistRefusal::VerifierEstablishedInstead);
        }
        PersistBranch::Failed(reason) => {
            return Err(PersistRefusal::VerifierTestFailed(reason.clone()));
        }
        PersistBranch::Missing => {
            return Err(PersistRefusal::VerifierNotVerified(
                "no VERIFIED marker line".to_string(),
            ));
        }
    }
    if !verifier_ev.pass_seen {
        return Err(PersistRefusal::MarkerPassMissing);
    }

    // Whole-suite verdicts, checked after the specific marker diagnoses so an
    // explicit marker failure is reported as such rather than as a generic
    // missing-validation refusal.
    if !validation_pass(writer_log) {
        return Err(PersistRefusal::WriterSuiteIncomplete(
            "VALIDATION: PASS missing".to_string(),
        ));
    }
    if !validation_pass(verifier_log) {
        return Err(PersistRefusal::VerifierNotVerified(
            "VALIDATION: PASS missing on the verifier boot".to_string(),
        ));
    }

    Ok(PersistentHandoffCert {
        writer: writer_ev,
        verifier: verifier_ev,
        verified_bytes: PERSIST_EXPECTED_BYTES,
        writer_fixture_sha256: writer_fixture_sha256.to_string(),
    })
}

// ── Interrupted-write observations (a weaker, distinct category) ────────────

/// What a verifier boot after an *interrupted* writer actually observed.
///
/// Only the mount/boot-path claim is ever made from the observation alone;
/// content correctness of the file being written at interruption time is
/// claimed only when a direct read-back marker for that exact file exists in
/// the verifier log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterruptedWriteObservation {
    /// True when the writer log shows a write in progress that never
    /// completed (no closing marker for that test, no suite-complete).
    pub interrupted_write_seen: bool,
    /// The verifier boot mounted the interrupted image and the whole suite
    /// still passed (`VALIDATION: PASS` present).
    pub verifier_mounted_clean: bool,
    /// Byte-checked content of the specific interrupted file: `Some(bytes)`
    /// only when a direct read-back marker for it appears in the verifier log.
    pub interrupted_file_bytes_verified: Option<usize>,
}

/// `write_slowly`/`write_until_full` progress-style lines that mark a
/// long-running write sequence (candidates for a real external interruption),
/// plus the harness's `TIMEOUT: write.*` verdict for the concrete tests
/// (`write.disk_full`, `write.slowly`) that the interruption experiments kill.
fn interruptible_write_line(line: &str) -> bool {
    line.contains("write_slowly")
        || line.contains("write_until_full")
        || line.contains("write.disk_full")
        || line.starts_with("TIMEOUT: write.")
}

/// Build an interrupted-write observation from writer+verifier logs.
///
/// `interrupted_file` is the path (e.g. `/wdata/SLOW.TXT`); a read-back
/// marker mentioning that path with an exact `ok len=N` is required before
/// content is claimed verified.
pub fn interrupted_write_observation(
    writer_log: &str,
    verifier_log: &str,
    interrupted_file: Option<&str>,
) -> InterruptedWriteObservation {
    let write_in_progress = writer_log.lines().any(|l| {
        let l = l.trim().trim_end_matches('\r');
        interruptible_write_line(l) && !l.contains("[TEST:PASS]") && !l.contains("[TEST:FAIL]")
    });
    let writer_completed = writer_log.lines().any(|l| {
        l.trim()
            .trim_end_matches('\r')
            .contains("[TEST:SUITE_COMPLETE]")
    });
    let interrupted_write_seen = write_in_progress && !writer_completed;

    let verifier_mounted_clean = validation_pass(verifier_log);

    let interrupted_file_bytes_verified = match interrupted_file {
        Some(path) => {
            let mut claimed = None;
            for raw in verifier_log.lines() {
                let line = raw.trim().trim_end_matches('\r');
                if line.contains(path) && line.contains("read_file ok len=") {
                    if let Some(n) = line
                        .split("read_file ok len=")
                        .nth(1)
                        .and_then(|tail| tail.split_whitespace().next())
                        .and_then(|n| n.parse().ok())
                    {
                        claimed = Some(n);
                    }
                }
            }
            claimed
        }
        None => None,
    };

    InterruptedWriteObservation {
        interrupted_write_seen,
        verifier_mounted_clean,
        interrupted_file_bytes_verified,
    }
}

// ── Checkpoint 6 gate report (distinct categories) ──────────────────────────

/// One category carries its own verdict so a report can never blur an
/// interrupted-write observation with a clean-shutdown persistence proof,
/// or an IPC snapshot with filesystem accounting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateCategory {
    CleanPersistence { verified_bytes: usize },
    PersistenceRefused(PersistRefusal),
    PersistenceNotRun,
    InterruptedWrite(InterruptedWriteObservation),
    InterruptNotRun,
    Soak { verdict: String, reason: String },
    SoakNotRun,
}

/// The machine-readable Checkpoint 6 manifest: host tests, exercised guest
/// tests, skips, persistence, interrupted-write and soak, each distinct.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateReport {
    pub git: GitState,
    /// Host test suite (xtask + block + fatfs host crates).
    pub host_passed: usize,
    pub host_failed: usize,
    pub host_skipped: usize,
    /// Exercised guest tests from the suite-total line of the run.
    pub guest_passed: usize,
    pub guest_failed: usize,
    pub guest_skipped: usize,
    pub guest_timeout: usize,
    /// The profile whose guest totals these are (`pc`, `smp4`, `fatfs_rw`, ...).
    pub guest_profile: String,
    pub persistence: GateCategory,
    pub interrupted_write: GateCategory,
    pub soak: GateCategory,
}

impl Default for GateReport {
    fn default() -> Self {
        Self {
            git: GitState::default(),
            host_passed: 0,
            host_failed: 0,
            host_skipped: 0,
            guest_passed: 0,
            guest_failed: 0,
            guest_skipped: 0,
            guest_timeout: 0,
            guest_profile: String::new(),
            persistence: GateCategory::PersistenceNotRun,
            interrupted_write: GateCategory::InterruptNotRun,
            soak: GateCategory::SoakNotRun,
        }
    }
}

impl GateReport {
    /// Machine-readable `key=value` rendering — the Checkpoint 6 manifest.
    pub fn to_text(&self) -> String {
        let mut out = String::from("report=checkpoint6-gate\n");
        out.push_str(&self.git.to_text());
        out.push_str(&format!(
            "host_tests: passed={} failed={} skipped={}\n",
            self.host_passed, self.host_failed, self.host_skipped
        ));
        out.push_str(&format!(
            "guest_tests[{}]: passed={} failed={} skipped={} timeout={}\n",
            self.guest_profile,
            self.guest_passed,
            self.guest_failed,
            self.guest_skipped,
            self.guest_timeout
        ));
        out.push_str(&format!(
            "persistence={}\n",
            category_line(&self.persistence)
        ));
        out.push_str(&format!(
            "interrupted_write={}\n",
            category_line(&self.interrupted_write)
        ));
        out.push_str(&format!("soak={}\n", category_line(&self.soak)));
        let (verdict, reason) = self.verdict();
        out.push_str(&format!("verdict={verdict}\nverdict_reason={reason}\n"));
        out
    }

    /// Green only when the guest exercised its real persistence and both the
    /// clean-shutdown persistence and soak categories are green; an
    /// interrupted-write category must never substitute for a clean one.
    pub fn verdict(&self) -> (&'static str, String) {
        match &self.persistence {
            GateCategory::CleanPersistence { verified_bytes } => {
                if *verified_bytes == 0 {
                    return ("FAIL", "clean persistence verified 0 bytes".to_string());
                }
            }
            GateCategory::PersistenceRefused(why) => {
                return ("FAIL", format!("persistence refused: {why}"));
            }
            GateCategory::PersistenceNotRun => {
                return (
                    "FAIL",
                    "clean-shutdown persistence was not exercised".to_string(),
                );
            }
            GateCategory::InterruptedWrite(_) => {
                return (
                    "FAIL",
                    "an interrupted-write observation cannot certify clean persistence; \
                     a clean writer/verifier handoff is required"
                        .to_string(),
                );
            }
            GateCategory::InterruptNotRun => {
                return (
                    "FAIL",
                    "interrupted-write category not exercised".to_string(),
                );
            }
            GateCategory::Soak { .. } | GateCategory::SoakNotRun => {
                return (
                    "FAIL",
                    "soak misplaced into the persistence slot".to_string(),
                );
            }
        }
        if self.guest_failed > 0 || self.guest_timeout > 0 {
            return (
                "FAIL",
                "exercised guest suite has failures/timeouts".to_string(),
            );
        }
        match &self.soak {
            GateCategory::Soak { verdict, reason } if verdict == "PASS" => {}
            GateCategory::SoakNotRun => {
                return ("FAIL", "bounded soak was not exercised".to_string());
            }
            GateCategory::Soak { verdict, reason } => {
                return ("FAIL", format!("soak {verdict}: {reason}"));
            }
            GateCategory::CleanPersistence { .. }
            | GateCategory::PersistenceRefused(_)
            | GateCategory::PersistenceNotRun
            | GateCategory::InterruptedWrite(_)
            | GateCategory::InterruptNotRun => {
                return (
                    "FAIL",
                    "non-soak category misplaced into the soak slot".to_string(),
                );
            }
        }
        (
            "PASS",
            "clean persistence proven, guest suite clean, soak green".to_string(),
        )
    }
}

fn category_line(category: &GateCategory) -> String {
    match category {
        GateCategory::CleanPersistence { verified_bytes } => {
            format!("clean_persistence:verified:{verified_bytes} bytes")
        }
        GateCategory::PersistenceRefused(why) => format!("persistence_refused:{why}"),
        GateCategory::PersistenceNotRun => "not_run".to_string(),
        GateCategory::InterruptedWrite(obs) => {
            let content = match obs.interrupted_file_bytes_verified {
                Some(n) => format!(";interrupted_file_bytes_verified={n}"),
                None => ";interrupted_file_bytes_verified=none".to_string(),
            };
            format!(
                "interrupted_write:seen={};verifier_mounted_clean={}{content}",
                obs.interrupted_write_seen, obs.verifier_mounted_clean
            )
        }
        GateCategory::InterruptNotRun => "not_run".to_string(),
        GateCategory::Soak { verdict, reason } => {
            format!("soak:{verdict}:{reason}")
        }
        GateCategory::SoakNotRun => "not_run".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ESTABLISHED: &str =
        "[TEST:BEGIN] persist.marker\npersist.marker: ESTABLISHED -- wrote 31 bytes for a \
         future boot to verify\n[TEST:PASS] persist.marker\n[TEST:SUITE_COMPLETE] \
         passed=186 failed=0 skipped=0\nVALIDATION: PASS\n";

    const VERIFIED: &str =
        "[TEST:BEGIN] persist.marker\npersist.marker: VERIFIED -- content matches a prior \
         boot's write exactly (31 bytes)\n[TEST:PASS] persist.marker\n[TEST:SUITE_COMPLETE] \
         passed=186 failed=0 skipped=0\nVALIDATION: PASS\n";

    const HASH: &str = "1111111111111111111111111111111111111111111111111111111111111111";

    fn certify(w: &str, v: &str) -> Result<PersistentHandoffCert, PersistRefusal> {
        certify_persistent_handoff(w, v, HASH, HASH, true, true)
    }

    #[test]
    fn clean_writer_verifier_handoff_certifies() {
        let cert = certify(ESTABLISHED, VERIFIED).expect("clean handoff");
        assert_eq!(cert.verified_bytes, PERSIST_EXPECTED_BYTES);
        assert_eq!(cert.writer.branch, PersistBranch::Established { bytes: 31 });
        assert_eq!(cert.verifier.branch, PersistBranch::Verified { bytes: 31 });
    }

    #[test]
    fn suite_totals_are_not_required_for_evidence_parse_but_mark_truncation() {
        let ev = parse_persistence_evidence(ESTABLISHED);
        assert_eq!(ev.branch, PersistBranch::Established { bytes: 31 });
        assert!(suite_complete_present(ESTABLISHED));
        assert!(validation_pass(ESTABLISHED));
    }

    #[test]
    fn missing_writer_success_marker_is_refused() {
        let log = "[TEST:BEGIN] persist.marker\n[TEST:PASS] persist.marker\n[TEST:SUITE_COMPLETE] \
                   passed=186 failed=0\nVALIDATION: PASS\n";
        match certify(log, VERIFIED) {
            Err(PersistRefusal::WriterNotEstablished(_)) => {}
            other => panic!("expected WriterNotEstablished, got {other:?}"),
        }
    }

    #[test]
    fn missing_verifier_marker_is_refused() {
        // The persistence self-test runs but no decision branch is ever
        // logged — not ESTABLISHED, not VERIFIED, not FAIL.
        let log = "[TEST:BEGIN] persist.marker\n[TEST:PASS] persist.marker\n[TEST:SUITE_COMPLETE] \
                   passed=186 failed=0\nVALIDATION: PASS\n";
        match certify(ESTABLISHED, log) {
            Err(PersistRefusal::VerifierNotVerified(_)) => {}
            other => panic!("expected VerifierNotVerified, got {other:?}"),
        }
    }

    #[test]
    fn failed_writer_or_verifier_is_refused() {
        let failed = "[TEST:BEGIN] persist.marker\n\
                      [TEST:FAIL] persist.marker reason=\"boom\"\n\
                      [TEST:SUITE_COMPLETE] passed=185 failed=1\nVALIDATION: FAIL\n";
        match certify(failed, VERIFIED) {
            Err(PersistRefusal::WriterTestFailed(_)) => {}
            other => panic!("expected WriterTestFailed, got {other:?}"),
        }
        match certify(ESTABLISHED, failed) {
            Err(PersistRefusal::VerifierTestFailed(_)) => {}
            other => panic!("expected VerifierTestFailed, got {other:?}"),
        }
    }

    #[test]
    fn verifier_reestablishing_marker_is_the_critical_refusal() {
        // The image was silently regenerated; the verifier boot ESTABLISHED
        // instead of VERIFIED. Must fail, even though its suite is clean.
        match certify(ESTABLISHED, ESTABLISHED) {
            Err(PersistRefusal::VerifierEstablishedInstead) => {}
            other => panic!("expected VerifierEstablishedInstead, got {other:?}"),
        }
    }

    #[test]
    fn wrong_or_regenerated_fixture_fails_on_hash_mismatch() {
        let other = "2222222222222222222222222222222222222222222222222222222222222222";
        match certify_persistent_handoff(ESTABLISHED, VERIFIED, HASH, other, true, true) {
            Err(PersistRefusal::FixtureHashMismatch { .. }) => {}
            other => panic!("expected FixtureHashMismatch, got {other:?}"),
        }
    }

    #[test]
    fn stale_artifacts_are_refused() {
        match certify_persistent_handoff(ESTABLISHED, VERIFIED, HASH, HASH, true, false) {
            Err(PersistRefusal::ProvenanceStale(_)) => {}
            other => panic!("expected ProvenanceStale, got {other:?}"),
        }
    }

    #[test]
    fn truncated_serial_output_is_refused() {
        // Verifier log is cut mid-run — no suite-complete, no validation.
        let truncated = "[TEST:BEGIN] persist.marker\npersist.marker: VERIFIED -- content \
                         matches a prior boot's write exactly (31 bytes)";
        match certify(ESTABLISHED, truncated) {
            Err(PersistRefusal::TruncatedOrFatal(_)) => {}
            other => panic!("expected TruncatedOrFatal, got {other:?}"),
        }
    }

    #[test]
    fn interrupted_or_incomplete_run_is_refused() {
        // Writer began but the log ends mid-suite.
        let interrupted_writer =
            "[TEST:BEGIN] persist.marker\npersist.marker: ESTABLISHED -- wrote 31 bytes for a \
             future boot to verify";
        match certify(interrupted_writer, VERIFIED) {
            Err(PersistRefusal::TruncatedOrFatal(_)) => {}
            other => panic!("expected TruncatedOrFatal, got {other:?}"),
        }
    }

    #[test]
    fn byte_count_disagreement_is_refused() {
        let weird = VERIFIED.replace("(31 bytes)", "(30 bytes)");
        match certify(ESTABLISHED, &weird) {
            Err(PersistRefusal::ByteCountMismatch { .. }) => {}
            other => panic!("expected ByteCountMismatch, got {other:?}"),
        }
    }

    #[test]
    fn interrupted_write_reporting_is_distinct_and_honest() {
        let writer = "write_slowly chunk=1\nwrite_slowly chunk=2\nwrite_slowly chunk=24\n"; // cut off
        let verifier = "[TEST:SUITE_COMPLETE] passed=186 failed=0\nVALIDATION: PASS\n";
        // No direct read-back of the interrupted file: content NOT claimed.
        let obs = interrupted_write_observation(writer, verifier, Some("/wdata/SLOW.TXT"));
        assert!(obs.interrupted_write_seen);
        assert!(obs.verifier_mounted_clean);
        assert_eq!(obs.interrupted_file_bytes_verified, None);

        // With a direct byte exactness marker, content IS claimed for that file.
        let verifier2 = "VALIDATION: PASS\n<tag>: read_file ok len=31\n";
        let obs2 = interrupted_write_observation(writer, verifier2, Some("/wdata/SLOW.TXT"));
        // the marker line must mention the path AND "read_file ok len="
        let obs3 = interrupted_write_observation(
            writer,
            "/wdata/SLOW.TXT: read_file ok len=31\nVALIDATION: PASS\n",
            Some("/wdata/SLOW.TXT"),
        );
        assert_eq!(obs3.interrupted_file_bytes_verified, Some(31));
        assert_eq!(obs2.interrupted_file_bytes_verified, None);
    }

    #[test]
    fn interrupted_write_never_counts_as_clean_persistence() {
        let report = GateReport {
            persistence: GateCategory::InterruptedWrite(InterruptedWriteObservation {
                interrupted_write_seen: true,
                verifier_mounted_clean: true,
                interrupted_file_bytes_verified: None,
            }),
            ..GateReport::default()
        };
        // The interrupted-write category is in the interrupted slot; verdict
        // still demands CleanPersistence for the persistence slot.
        assert_eq!(report.verdict().0, "FAIL");
    }

    #[test]
    fn gate_report_totals_and_manifest_shape() {
        let report = GateReport {
            git: GitState::default(),
            host_passed: 487,
            host_failed: 0,
            host_skipped: 8,
            guest_passed: 122,
            guest_failed: 0,
            guest_skipped: 17,
            guest_timeout: 0,
            guest_profile: "fatfs_rw".to_string(),
            persistence: GateCategory::CleanPersistence { verified_bytes: 31 },
            interrupted_write: GateCategory::InterruptNotRun,
            soak: GateCategory::Soak {
                verdict: "PASS".to_string(),
                reason: "bounded soak green".to_string(),
            },
        };
        assert_eq!(report.verdict().0, "PASS");
        let text = report.to_text();
        assert!(text.contains("report=checkpoint6-gate"), "{text}");
        assert!(text.contains("guest_tests[fatfs_rw]: passed=122"), "{text}");
        assert!(
            text.contains("persistence=clean_persistence:verified:31 bytes"),
            "{text}"
        );
        assert!(text.contains("verdict=PASS"), "{text}");
    }

    #[test]
    fn reported_suite_totals_parse_both_forms() {
        let (p, f, s) =
            reported_suite_totals("[TEST:SUITE_COMPLETE] passed=186 failed=0 skipped=0\n").unwrap();
        assert_eq!((p, f, s), (186, 0, 0));
        let (p, f, s) =
            reported_suite_totals("[TEST:SUITE_COMPLETE] passed=124 failed=0 skipped=15\n")
                .unwrap();
        assert_eq!((p, f, s), (124, 0, 15));
    }
}
