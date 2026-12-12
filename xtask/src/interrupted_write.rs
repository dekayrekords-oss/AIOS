//! Automated interrupted-write experiments and honest recovery reporting (C4).
//!
//! The guest already runs `interrupt.slow_write_probe` (`test_interrupt_slow_write_probe`
//! in `kernel/src/ipctest.rs`): it opens `/wdata/SLOW.TXT` and writes 40
//! deterministic 512-byte chunks, printing a serial progress line after each
//! flushed chunk — an explicit, externally observable synchronization window
//! (no arbitrary sleep).
//!
//! This module drives the experiment on a harness with the RW-FAT device
//! (the merged candidate):
//!
//! 1. **Writer** — boot on a fresh writable volume, watch the serial log for
//!    the sync line, then kill *this run's own QEMU process* mid-loop. The
//!    synchronous corruption-window is a guest-visible barrier: progress
//!    printed after the write reached the block layer.
//! 2. **Preserve** — the interrupted volume is copied to evidence (frozen) and
//!    content-inspected **host-side** with [`crate::fatfs_inspect`].
//! 3. **Recovery verifier** — a separate boot reuses the interrupted bytes via
//!    `AIOS_FATFS_RW_REUSE`, proving the volume still mounts and serves the
//!    filesystem (its own serial verdict), independent of the host-side read.
//! 4. **Recovery report** — machine-readable fields + an honest outcome
//!    (missing / complete / partial / corrupt / indeterminate). Missing
//!    evidence is never converted into success, and the report refuses
//!    internally contradictory records.
//!
//! Ownership split (agreed): the guest owns the write/recovery semantics; this
//! harness owns the orchestration, the disposable-image retention and the
//! serial/reporting. The content extent always comes from the host-side read
//! of the preserved bytes, explicitly scoped as such.

use std::fs;
use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Serial progress marker the guest prints after each flushed slow-write chunk.
pub const SYNC_MARKER: &str = ": write_slowly iter=";
/// Serial line printed when a slow write fully closes and flushes.
pub const DONE_MARKER: &str = ": write_slowly done and closed (flushed)";
/// Serial line printed when a slow write fails mid-loop.
pub const FAILED_MARKER: &str = ": write_slowly failed at iter=";
/// Environment knob the merged harness reads to reuse an existing volume.
pub const REUSE_ENV: &str = "AIOS_FATFS_RW_REUSE";
/// The RW-FAT machine profile this experiment requires.
pub const RW_PROFILE: &str = "fatfs_rw";

/// What the writer serial log says about whether an interruption happened.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct InterruptionEvidence {
    /// The sync progress line was observed (write reached the block layer).
    pub reached: bool,
    /// Chunks whose progress line was observed by the harness.
    pub iterations_seen: usize,
    /// The write fully completed and closed before we stopped it (too late —
    /// the run was *not* genuinely interrupted).
    pub completed_cleanly: bool,
    /// The write reported a real mid-loop failure on the writer boot.
    pub failed_early: bool,
}

/// Parse the interruption evidence out of a writer serial log.
pub fn parse_interruption_evidence(serial: &str) -> InterruptionEvidence {
    let iterations_seen = serial.matches(SYNC_MARKER).count();
    InterruptionEvidence {
        reached: iterations_seen > 0,
        iterations_seen,
        completed_cleanly: serial.contains(DONE_MARKER),
        failed_early: serial.contains(FAILED_MARKER),
    }
}

/// The mission's recovery outcome taxonomy, ranked from `Partial` as the least
/// we can honestly say about an interrupted write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InterruptedOutcome {
    /// No verification evidence: interruption not reached, no entry, or no
    /// bytes at all. **Never treated as success.**
    Missing,
    /// The preserved volume could not be read host-side (BPB/FAT damage):
    /// content evidence does not exist.
    Indeterminate,
    /// The observed file has all expected bytes but they are wrong somewhere
    /// (content corruption survived the interruption).
    Corrupt,
    /// Some bytes survived and match the pattern, but not the full file.
    Partial,
    /// The full uninterrupted span is present and pattern-correct.
    Complete,
}

/// Classify the honest outcome of an interrupted write from the writer's serial
/// evidence and the host-side read of the preserved volume.
///
/// Rules (all enforced):
/// * an interruption that never happened (`!reached`, or the write cleanly
///   completed before the stop) invalidates *any* content evidence — the
///   outcome is `Missing`, whatever the bytes show;
/// * a volume the host reader cannot mount is `Indeterminate`, never "missing"
///   and never success;
/// * a volume the host reader never opened is `Indeterminate` for the same
///   reason: "no entry" is a statement about bytes nobody looked at;
/// * a data span that breaks the pattern is `Corrupt` even if the length
///   looks right;
/// * `Partial` requires at least one verified byte.
pub fn classify_interruption(
    evidence: &InterruptionEvidence,
    inspected: &crate::fatfs_inspect::InspectOutcome,
) -> (InterruptedOutcome, Vec<String>) {
    let mut notes = Vec::new();
    if evidence.failed_early {
        notes.push("writer reported a real mid-loop write failure".to_string());
    }
    // Only a genuine interruption makes content evidence mean anything: without
    // one, nothing above `Missing` is admissible, whatever the bytes show.
    let genuine = evidence.reached && !evidence.completed_cleanly;
    if !genuine {
        if !evidence.reached {
            notes.push(
                "writer serial never showed the sync marker, so no interruption was observed"
                    .to_string(),
            );
        }
        if evidence.completed_cleanly {
            notes.push(
                "write completed and closed before the stop — not a genuine interruption"
                    .to_string(),
            );
        }
    }

    match inspected {
        crate::fatfs_inspect::InspectOutcome::Unreadable { reason } => {
            notes.push(format!("host-side volume read failed: {reason}"));
            (InterruptedOutcome::Indeterminate, notes)
        }
        crate::fatfs_inspect::InspectOutcome::NotInspected { reason } => {
            notes.push(format!("the preserved volume was never read: {reason}"));
            (InterruptedOutcome::Indeterminate, notes)
        }
        crate::fatfs_inspect::InspectOutcome::Data { length, .. } if !genuine => {
            notes.push(format!(
                "the volume's {length} observed byte(s) came from a run that never interrupted the write"
            ));
            (InterruptedOutcome::Missing, notes)
        }
        crate::fatfs_inspect::InspectOutcome::Missing { .. } => {
            notes.push("no /SLOW.TXT entry on the preserved volume".to_string());
            (InterruptedOutcome::Missing, notes)
        }
        crate::fatfs_inspect::InspectOutcome::Data {
            length,
            verified_extent,
            mismatch_at,
        } => {
            if *length == 0 {
                // The taxonomy files "no bytes at all" under `Missing`, which is
                // right for recovery and wrong as a description of the volume,
                // so this note is the only place the two cases stay apart.
                notes.push(
                    "the /SLOW.TXT entry exists but is zero-length: no content survived"
                        .to_string(),
                );
                return (InterruptedOutcome::Missing, notes);
            }
            if let Some(at) = mismatch_at {
                notes.push(if *at == *length {
                    format!("read fault/truncation at end of data (offset {at})")
                } else {
                    format!("content diverges from the pattern at offset {at}")
                });
                return (InterruptedOutcome::Corrupt, notes);
            }
            if *length > crate::fatfs_inspect::SLOW_WRITE_EXPECTED {
                // Nothing matched the pattern badly enough to be called corrupt,
                // yet the volume holds *more* than the fixture can write. That
                // is not a survived prefix of this run's interrupted write -- it
                // is a longer file, e.g. one left by a different fixture size on
                // a reused volume -- so the honest verdict is the one that
                // refuses to name a recovery outcome at all. `Partial` here
                // would assert "shorter than expected" about a longer file, and
                // the guest's own inspector now reports the same shape as CAPPED
                // for exactly this reason.
                notes.push(format!(
                    "the volume carries {length} pattern-verified bytes, more than the fixture's {}; no content verdict is admissible",
                    crate::fatfs_inspect::SLOW_WRITE_EXPECTED
                ));
                return (InterruptedOutcome::Indeterminate, notes);
            }
            if *verified_extent == crate::fatfs_inspect::SLOW_WRITE_EXPECTED {
                (InterruptedOutcome::Complete, notes)
            } else {
                notes.push(format!(
                    "verified {verified_extent}/{length} bytes of the interrupted write"
                ));
                (InterruptedOutcome::Partial, notes)
            }
        }
    }
}

/// The recovery report for one interrupted-write experiment, with every field
/// the mission named and the bindings that make the evidence attributable.
///
/// The five evidence columns of the failure-evidence contract are reported
/// **separately** and must never be conflated:
///
/// * `operation_completed` — did the writer itself attest a terminal outcome
///   (clean close `: write_slowly done and closed (flushed)`, or a real
///   `failed at iter=` failure)? False for a genuinely interrupted write,
///   which never reached a terminal state.
/// * `synchronization_succeeded` — did the guest reach a flush/close sync
///   point (the clean-close marker)? Only ever true on the clean path.
/// * `filesystem_recoverable` — did a *fresh boot* from the interrupted bytes
///   mount and serve the filesystem? (Mount is mount; it is never promoted to
///   content recovery on its own.)
/// * `verified_content_extent` / `corruption_or_error` — content evidence is
///   host-side (this run inspected the preserved volume itself):
///   `verified_content_extent` bytes of the expected pattern were authenticated.
/// * `outcome` — the ranked recovery outcome (partial/corrupt/indeterminate/
///   missing/complete).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryReport {
    /// True only if the writer serial showed the sync marker mid-run.
    pub interruption_point_reached: bool,
    /// Iterations of the slow write the harness watched go by before the stop.
    pub iterations_seen: usize,
    /// The writer attested a terminal outcome: clean close, or a real
    /// mid-loop failure. False means the write was still in flight.
    pub operation_completed: bool,
    /// The guest reached its close-time flush/sync point (clean path only).
    pub synchronization_succeeded: bool,
    pub writer_run_id: String,
    pub writer_boot_ok: bool,
    /// The preserved interrupted volume (frozen, inspected host-side).
    pub preserved_image_sha256: String,
    pub preserved_image_size: u64,
    /// True iff the host-side read of the preserved volume found content: an
    /// entry holding at least one byte. A zero-length entry is reported as not
    /// present, and `corruption_or_error` says which of the two was seen.
    pub file_present: bool,
    pub observed_length: u64,
    pub verified_content_extent: u64,
    /// Non-empty iff a content corruption or read error was detected.
    pub corruption_or_error: String,
    pub outcome: String,
    pub verifier_run_id: String,
    pub verifier_boot_ok: bool,
    pub verifier_suite_complete: bool,
    /// True iff the verifier's own serial evidence shows `/wdata` mounted and
    /// serving the filesystem after the interruption.
    pub filesystem_recoverable: bool,
    /// The verifier booted the interrupted bytes (via `REUSE_ENV`).
    pub verifier_booted_same_bytes: bool,
    /// True iff the verifier's boot read the recovered bytes back from inside
    /// the guest and reported the same extent the host measured. Set only by
    /// [`RecoveryReport::record_guest_read_back`], never by hand: an absent or
    /// MISSING inspector line leaves it false.
    pub guest_read_back_observed: bool,
    /// The extent the guest's pre-write recovery inspector printed, or 0 when
    /// it printed none. `MISSING` prints no `total=` token.
    pub guest_read_back_total: u64,
    /// The outcome word from that same line (`PARTIAL`, `COMPLETE`, `MISSING`,
    /// `CORRUPT`, `CAPPED`), or `NOT_OBSERVED` when the boot printed no such
    /// line at all -- which is also what a pre-repair guest binary does, so a
    /// historical report keeps its honest value.
    pub guest_read_back_outcome: String,
    pub started_unix: u64,
}

/// Build a report from raw components (the live coordinator fills these).
#[allow(clippy::too_many_arguments)]
pub fn build_recovery_report(
    evidence: &InterruptionEvidence,
    inspected: &crate::fatfs_inspect::InspectOutcome,
    writer_run_id: &str,
    writer_boot_ok: bool,
    preserved_image_sha256: &str,
    preserved_image_size: u64,
    verifier_run_id: &str,
    verifier_boot_ok: bool,
    verifier_suite_complete: bool,
    filesystem_recoverable: bool,
) -> RecoveryReport {
    let (outcome, notes) = classify_interruption(evidence, inspected);
    let file_present = match inspected {
        crate::fatfs_inspect::InspectOutcome::Data { length, .. } => *length > 0,
        _ => false,
    };
    let (observed_length, verified_extent, corruption_or_error) = match inspected {
        crate::fatfs_inspect::InspectOutcome::Data {
            length,
            verified_extent,
            mismatch_at,
        } => (
            *length as u64,
            *verified_extent as u64,
            mismatch_at.map(|at| format!("content mismatch at offset {at}")),
        ),
        crate::fatfs_inspect::InspectOutcome::Unreadable { reason } => {
            (0, 0, Some(format!("volume read failed: {reason}")))
        }
        crate::fatfs_inspect::InspectOutcome::Missing { .. }
        | crate::fatfs_inspect::InspectOutcome::NotInspected { .. } => (0, 0, None),
    };
    RecoveryReport {
        interruption_point_reached: evidence.reached,
        iterations_seen: evidence.iterations_seen,
        operation_completed: evidence.completed_cleanly || evidence.failed_early,
        synchronization_succeeded: evidence.completed_cleanly,
        writer_run_id: writer_run_id.to_string(),
        writer_boot_ok,
        preserved_image_sha256: preserved_image_sha256.to_string(),
        preserved_image_size,
        file_present,
        observed_length,
        verified_content_extent: verified_extent,
        corruption_or_error: corruption_or_error.unwrap_or_default(),
        outcome: format!("{outcome:?}").to_lowercase(),
        verifier_run_id: verifier_run_id.to_string(),
        verifier_boot_ok,
        verifier_suite_complete,
        filesystem_recoverable,
        verifier_booted_same_bytes: true,
        guest_read_back_observed: false,
        guest_read_back_total: 0,
        guest_read_back_outcome: "NOT_OBSERVED".to_string(),
        started_unix: now_unix(),
    }
    .with_notes(&notes)
}

/// The tag `kernel/src/ipctest.rs`'s `test_recovery_inspect_slow_before_write`
/// passes to the guest's recovery inspector. Its line is the only one accepted
/// as a recovery read-back: the inspector's other registered caller (tag `RI`)
/// runs *after* this boot rewrote the same path, so it re-reads bytes this boot
/// wrote rather than the interrupted ones.
pub const GUEST_READ_BACK_TAG: &str = "RB";

/// What the guest reported reading back before its own writer ran.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuestReadBack {
    pub total: u64,
    pub outcome: String,
}

/// Pull the guest's pre-write recovery-inspect line out of a boot's serial log.
/// A `MISSING` line carries no `total=` token, so its extent reads as 0. `None`
/// means the boot printed no such line at all, which is what a guest binary
/// predating the read-back case does.
pub fn parse_guest_read_back(serial: &str) -> Option<GuestReadBack> {
    let prefix = format!("{GUEST_READ_BACK_TAG}: recovery_inspect ");
    let line = serial.lines().find(|l| l.starts_with(&prefix))?;
    let field = |key: &str| -> Option<&str> {
        line[prefix.len()..]
            .split_whitespace()
            .find_map(|tok| tok.split_once('=').filter(|(k, _)| *k == key))
            .map(|(_, v)| v)
    };
    let outcome = field("outcome")?.to_string();
    let total = field("total").and_then(|v| v.parse().ok()).unwrap_or(0);
    Some(GuestReadBack { total, outcome })
}

impl RecoveryReport {
    /// Bind the guest's own pre-write read-back into the report. The flag goes
    /// true only when the extent the guest printed equals the extent the host
    /// verified from the preserved volume and the guest called those bytes
    /// readable content: an absent line, a `MISSING` one, and a `CORRUPT` or
    /// `CAPPED` one whose number happened to match all leave it false.
    pub fn record_guest_read_back(&mut self, read_back: Option<GuestReadBack>) {
        match read_back {
            Some(rb) => {
                self.guest_read_back_total = rb.total;
                self.guest_read_back_outcome = rb.outcome;
            }
            None => {
                self.guest_read_back_total = 0;
                self.guest_read_back_outcome = "NOT_OBSERVED".to_string();
            }
        }
        self.guest_read_back_observed = self.guest_read_back_total != 0
            && self.guest_read_back_total == self.verified_content_extent
            && matches!(
                self.guest_read_back_outcome.as_str(),
                "PARTIAL" | "COMPLETE"
            );
    }

    pub fn experiment_succeeded(&self) -> bool {
        self.validate().is_ok()
            && self.interruption_point_reached
            && !self.operation_completed
            && self.verifier_booted_same_bytes
            && self.filesystem_recoverable
            && matches!(self.outcome.as_str(), "complete" | "partial")
    }

    fn with_notes(mut self, notes: &[String]) -> Self {
        if !notes.is_empty() {
            self.corruption_or_error = if self.corruption_or_error.is_empty() {
                notes.join("; ")
            } else {
                format!("{}; {}", self.corruption_or_error, notes.join("; "))
            };
        }
        self
    }

    /// Internal consistency: a detector must refuse contradictory records, not
    /// merely report them. `Err` means the report is not trustworthy evidence.
    pub fn validate(&self) -> Result<(), String> {
        if self.outcome.eq_ignore_ascii_case("complete")
            || self.outcome.eq_ignore_ascii_case("partial")
        {
            if !self.interruption_point_reached {
                return Err("content success claimed without an interruption being reached".into());
            }
            if self.verified_content_extent == 0 {
                return Err("content success claimed without any verified content".into());
            }
            // Content recovery is never attested from a run that completed
            // cleanly or failed early: there was no interruption to recover.
            if self.synchronization_succeeded {
                return Err("content recovery claimed from a cleanly-synchronized write".into());
            }
            // Handoff-boundary identity (wrong-image control): content survival
            // is only attributable if the recovery verifier actually booted the
            // *interrupted* bytes, never some other volume.
            if !self.verifier_booted_same_bytes {
                return Err(
                    "content recovery claimed but the verifier did not boot the interrupted bytes"
                        .into(),
                );
            }
        }
        if self.synchronization_succeeded && !self.operation_completed {
            return Err("synchronization claimed without a terminal write outcome".into());
        }
        if self.file_present && self.observed_length == 0 {
            return Err("file present but observed_length is zero".into());
        }
        if self.verified_content_extent > self.observed_length {
            return Err("verified content extent exceeds observed length".into());
        }
        if self.outcome.eq_ignore_ascii_case("missing") && self.verified_content_extent > 0 {
            return Err("missing outcome yet verified content is non-zero".into());
        }
        // An indeterminate report is the detector saying "I do not know", so it
        // must not also carry content, and it must not be silent about the
        // reason it does not know.
        if self.outcome.eq_ignore_ascii_case("indeterminate") {
            if self.file_present || self.observed_length > 0 || self.verified_content_extent > 0 {
                return Err("indeterminate outcome yet content evidence is recorded".into());
            }
            if self.corruption_or_error.trim().is_empty() {
                return Err("indeterminate outcome states no reason".into());
            }
        }
        if self.outcome.eq_ignore_ascii_case("corrupt")
            && self.corruption_or_error.trim().is_empty()
        {
            return Err("corrupt outcome names no corruption".into());
        }
        if self.verifier_suite_complete && !self.verifier_boot_ok {
            return Err("verifier suite complete but boot not ok".into());
        }
        if self.filesystem_recoverable && !self.verifier_boot_ok {
            return Err("filesystem marked recoverable but the verifier never booted".into());
        }
        // The flag asserts that the guest itself read the recovered bytes, so
        // it must be carried by the extent and outcome word that guest printed:
        // a flag whose number does not match the host's verified content extent,
        // or that rests on a MISSING/absent line, is a promoted claim and is
        // refused here even if some caller set it by hand.
        if self.guest_read_back_observed
            && (self.guest_read_back_total == 0
                || self.guest_read_back_total != self.verified_content_extent
                || !matches!(
                    self.guest_read_back_outcome.as_str(),
                    "PARTIAL" | "COMPLETE"
                ))
        {
            return Err(
                "guest read-back flag is not carried by the guest's own reported extent".into(),
            );
        }
        Ok(())
    }
}

/// Render the report as a machine-readable manifest.
pub fn render_recovery_report(report: &RecoveryReport) -> String {
    let mut out = String::from("report=interrupted-write\n");
    let mut push = |key: &str, value: String| out.push_str(&format!("{key}={value}\n"));
    push("started_unix", report.started_unix.to_string());
    push("writer_run_id", report.writer_run_id.clone());
    push(
        "interruption_point_reached",
        report.interruption_point_reached.to_string(),
    );
    push("iterations_seen", report.iterations_seen.to_string());
    push(
        "operation_completed",
        report.operation_completed.to_string(),
    );
    push(
        "synchronization_succeeded",
        report.synchronization_succeeded.to_string(),
    );
    push("writer_boot_ok", report.writer_boot_ok.to_string());
    push(
        "preserved_image_sha256",
        report.preserved_image_sha256.clone(),
    );
    push(
        "preserved_image_size",
        report.preserved_image_size.to_string(),
    );
    push("file_present", report.file_present.to_string());
    push("observed_length", report.observed_length.to_string());
    push(
        "verified_content_extent",
        report.verified_content_extent.to_string(),
    );
    push("corruption_or_error", report.corruption_or_error.clone());
    push("outcome", report.outcome.clone());
    push("verifier_run_id", report.verifier_run_id.clone());
    push("verifier_boot_ok", report.verifier_boot_ok.to_string());
    push(
        "verifier_suite_complete",
        report.verifier_suite_complete.to_string(),
    );
    push(
        "filesystem_recoverable",
        report.filesystem_recoverable.to_string(),
    );
    push(
        "verifier_booted_same_bytes",
        report.verifier_booted_same_bytes.to_string(),
    );
    push(
        "guest_read_back_observed",
        report.guest_read_back_observed.to_string(),
    );
    push(
        "guest_read_back_total",
        report.guest_read_back_total.to_string(),
    );
    push(
        "guest_read_back_outcome",
        report.guest_read_back_outcome.clone(),
    );
    out.push_str("# content evidence is host-side unless guest_read_back_observed=1\n");
    out.push_str("# never promote 'mounted successfully' into 'content recovered':\n");
    out.push_str("# outcome/verified_content_extent are the only content-recovery claims.\n");
    out
}

/// Parse a rendered recovery report back. Test-only: the production path
/// renders reports and no non-test caller reads one back.
#[cfg(test)]
pub fn parse_recovery_report(text: &str) -> Option<RecoveryReport> {
    fn field<'a>(text: &'a str, key: &str) -> Option<&'a str> {
        text.lines()
            .find(|l| l.starts_with(&format!("{key}=")))
            .and_then(|l| l.split_once('='))
            .map(|(_, v)| v)
    }
    fn bool_val(text: &str, key: &str) -> Option<bool> {
        field(text, key).and_then(|v| v.parse().ok())
    }
    fn num_val(text: &str, key: &str) -> Option<u64> {
        field(text, key).and_then(|v| v.parse().ok())
    }

    let report = RecoveryReport {
        started_unix: num_val(text, "started_unix")?,
        interruption_point_reached: bool_val(text, "interruption_point_reached")?,
        iterations_seen: num_val(text, "iterations_seen")?.try_into().ok()?,
        operation_completed: bool_val(text, "operation_completed")?,
        synchronization_succeeded: bool_val(text, "synchronization_succeeded")?,
        writer_run_id: field(text, "writer_run_id")?.to_string(),
        writer_boot_ok: bool_val(text, "writer_boot_ok")?,
        preserved_image_sha256: field(text, "preserved_image_sha256")?.to_string(),
        preserved_image_size: num_val(text, "preserved_image_size")?,
        file_present: bool_val(text, "file_present")?,
        observed_length: num_val(text, "observed_length")?,
        verified_content_extent: num_val(text, "verified_content_extent")?,
        corruption_or_error: field(text, "corruption_or_error")
            .unwrap_or_default()
            .to_string(),
        outcome: field(text, "outcome")?.to_string(),
        verifier_run_id: field(text, "verifier_run_id")?.to_string(),
        verifier_boot_ok: bool_val(text, "verifier_boot_ok")?,
        verifier_suite_complete: bool_val(text, "verifier_suite_complete")?,
        filesystem_recoverable: bool_val(text, "filesystem_recoverable")?,
        verifier_booted_same_bytes: bool_val(text, "verifier_booted_same_bytes")?,
        guest_read_back_observed: bool_val(text, "guest_read_back_observed")?,
        // Rows the first instrument that rendered this manifest did not print,
        // so a report kept from before the read-back case existed must still
        // parse: absent means the guest read nothing back.
        guest_read_back_total: num_val(text, "guest_read_back_total").unwrap_or(0),
        guest_read_back_outcome: field(text, "guest_read_back_outcome")
            .unwrap_or("NOT_OBSERVED")
            .to_string(),
    };
    if report.writer_run_id.is_empty() {
        return None;
    }
    // A report that makes no content claim (never interrupted, or never read)
    // has no verifier run and no preserved volume to name. Demanding their
    // identifiers here made the honest indeterminate manifest unparseable,
    // while content evidence still cannot be read back without them.
    let claims_content = report.file_present
        || report.observed_length > 0
        || report.verified_content_extent > 0
        || matches!(report.outcome.as_str(), "complete" | "partial" | "corrupt");
    if claims_content
        && (report.verifier_run_id.is_empty() || report.preserved_image_sha256.is_empty())
    {
        return None;
    }
    Some(report)
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// A short serial-content probe used by the writer (the guest runs the full
/// suite; only the marker line matters here).
fn logged_config(config: &crate::qemu::QemuConfig, serial: &Path) -> crate::qemu::QemuConfig {
    let mut config = config.clone();
    config.serial_log = Some(serial.to_path_buf());
    config
}

fn serial_reached(serial: &Path) -> InterruptionEvidence {
    fs::read_to_string(serial)
        .map(|t| parse_interruption_evidence(&t))
        .unwrap_or_default()
}

/// Live interrupted-write experiment.
///
/// Requires the merged RW-FAT harness (`fatfs_rw` profile + the candidate
/// `AIOS_FATFS_RW_REUSE` consumer in `qemu.rs`); on a tree without it this
/// returns an explicit error rather than pretending to have run. All QEMU
/// processes launched here are launched and tracked by this run (the lock is
/// held for the whole experiment); only *this run's own* processes are ever
/// stopped.
pub fn live_interrupted_write(
    work_dir: &Path,
    kill_after_iterations: usize,
) -> Result<RecoveryReport, Box<dyn std::error::Error>> {
    use crate::qemu::{launch_qemu, QemuConfig, RunEnv};

    if !(1..40).contains(&kill_after_iterations) {
        return Err("kill-after must be between 1 and 39".into());
    }
    let _lock = crate::lock::GuestSlot::acquire(1)?;
    fs::create_dir(work_dir)?;
    let profile = crate::machine::load_profile(RW_PROFILE).map_err(|e| {
        format!("interrupted-write requires the merged RW-FAT harness ({RW_PROFILE} profile): {e}")
    })?;
    let mut config = QemuConfig::default();
    config.apply_profile(&profile);
    if std::env::var_os(REUSE_ENV).is_some() {
        return Err("writer must start from a fresh volume (unset AIOS_FATFS_RW_REUSE)".into());
    }

    // ── Writer: fresh volume, kill mid-slow-write ─────────────────────────────
    let mut writer_env = RunEnv::prepare(&config)?;
    writer_env.keep_artifacts();
    let writer_run_id = writer_env.run.id().to_string();
    let writer_serial = writer_env.serial_log.clone();
    let writer_config = logged_config(&config, &writer_serial);
    let mut writer_vm = match launch_qemu(&writer_config, &writer_env) {
        Ok(vm) => vm,
        Err(e) => return Err(format!("writer launch failed: {e}").into()),
    };

    let budget = config.budget().total;
    let start = Instant::now();
    let mut kill_triggered = false;
    loop {
        let ev = serial_reached(&writer_serial);
        if ev.iterations_seen >= kill_after_iterations && ev.reached {
            // We only ever stop the QEMU this handler launched (its own PID).
            writer_vm.terminate()?;
            kill_triggered = true;
            break;
        }
        if ev.completed_cleanly || ev.failed_early {
            break; // no insertable window left; the run finished on its own
        }
        if start.elapsed() > budget {
            break;
        }
        if writer_vm
            .wait_timeout(Duration::from_millis(100))?
            .is_some()
        {
            break;
        }
    }
    drop(writer_vm); // registers termination + releases the QEMU lock
    std::thread::sleep(Duration::from_millis(300));
    let writer_serial_text = fs::read_to_string(&writer_serial).unwrap_or_default();
    let evidence = parse_interruption_evidence(&writer_serial_text);
    let writer_boot_ok = writer_serial_text
        .lines()
        .any(crate::protocol::boot_success_marker);
    if !kill_triggered {
        // Nothing was preserved and nothing was read. The honest claim is that
        // the volume's content is unknown, not that /SLOW.TXT is absent.
        let mut report = build_recovery_report(
            &evidence,
            &crate::fatfs_inspect::InspectOutcome::NotInspected {
                reason: format!(
                    "interruption not triggered within {budget:?}; elapsed {:?}",
                    start.elapsed()
                ),
            },
            &writer_run_id,
            writer_boot_ok,
            "",
            0,
            "",
            false,
            false,
            false,
        );
        report.verifier_booted_same_bytes = false;
        fs::write(
            work_dir.join("recovery-report.txt"),
            render_recovery_report(&report),
        )?;
        return Ok(report);
    }

    // ── Preserve + host-side inspection ───────────────────────────────────────
    let writer_dir = writer_env.run.dir();
    let source_volume = writer_dir.join("scratch-fatfs-rw.img");
    let preserved = work_dir.join("interrupted.img");
    fs::copy(&source_volume, &preserved)?;
    let preserved_sha = crate::provenance::sha256_file(&preserved)?;
    let preserved_size = fs::metadata(&preserved)?.len();
    let inspected =
        crate::fatfs_inspect::inspect_fat_image(&preserved, crate::fatfs_inspect::SLOW_FILE);

    // ── Recovery verifier: boot the interrupted bytes ─────────────────────────
    let mut verifier_env = {
        std::env::set_var(REUSE_ENV, &preserved);
        let r = RunEnv::prepare(&config);
        std::env::remove_var(REUSE_ENV);
        r?
    };
    verifier_env.keep_artifacts();
    let same_bytes = crate::provenance::sha256_file(&verifier_env.run.scratch_fatfs_rw_image())?
        == preserved_sha;
    if !same_bytes {
        return Err("verifier image differs from preserved interrupted image".into());
    }
    let verifier_run_id = verifier_env.run.id().to_string();
    let verifier_config = logged_config(&config, &verifier_env.serial_log);
    let mut verifier_vm = launch_qemu(&verifier_config, &verifier_env)?;
    let verifier_budget = config.budget();
    let (verifier_outcome, _) = crate::runner::run_until(
        &mut verifier_vm,
        &verifier_env.serial_log,
        &verifier_budget,
        crate::protocol::suite_complete_marker,
    )?;
    drop(verifier_vm);
    std::thread::sleep(Duration::from_millis(300));
    let verifier_serial = fs::read_to_string(&verifier_env.serial_log).unwrap_or_default();
    let verifier_boot_ok = verifier_serial
        .lines()
        .any(crate::protocol::boot_success_marker);
    let verifier_suite_complete = verifier_serial
        .lines()
        .any(crate::protocol::suite_complete_marker);
    let verifier_report = crate::runner::parse_serial_log_text(&verifier_serial, None);
    let filesystem_recoverable = verifier_boot_ok
        && verifier_suite_complete
        && !verifier_report.has_failures()
        && verifier_serial.contains("persist.marker: VERIFIED")
        && matches!(verifier_outcome, crate::runner::RunOutcome::MarkerMatch);

    let mut report = build_recovery_report(
        &evidence,
        &inspected,
        &writer_run_id,
        writer_boot_ok,
        &preserved_sha,
        preserved_size,
        &verifier_run_id,
        verifier_boot_ok,
        verifier_suite_complete,
        filesystem_recoverable,
    );
    // The writer run also carries its born-in-harness identity (same-run
    // binding + the interrupted bytes' sha), so the report's preserved volume
    // is attributable even after the fact.
    if let Err(refusal) = crate::fatfs_shelf::preserve_fatfs_shelf(writer_dir) {
        return Err(format!("shelf preservation failed: {refusal:?}").into());
    }
    report.verifier_booted_same_bytes = same_bytes;
    report.record_guest_read_back(parse_guest_read_back(&verifier_serial));
    fs::write(
        work_dir.join("recovery-report.txt"),
        render_recovery_report(&report),
    )?;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fatfs_inspect::{InspectOutcome, SLOW_WRITE_EXPECTED};

    fn evidence(reached: bool) -> InterruptionEvidence {
        InterruptionEvidence {
            reached,
            ..InterruptionEvidence::default()
        }
    }

    #[test]
    fn coordinator_binds_each_serial_destination() {
        let config = crate::qemu::QemuConfig::default();
        let writer = logged_config(&config, Path::new("writer/serial.log"));
        let verifier = logged_config(&config, Path::new("verifier/serial.log"));
        assert_eq!(
            writer.serial_log.as_deref(),
            Some(Path::new("writer/serial.log"))
        );
        assert_eq!(
            verifier.serial_log.as_deref(),
            Some(Path::new("verifier/serial.log"))
        );
        assert!(config.serial_log.is_none());
    }

    #[test]
    fn missing_interruption_and_failed_verifier_fail_command_gate() {
        let mut report = build_recovery_report(
            &evidence(true),
            &data(512, 512),
            "writer",
            true,
            "sha",
            512,
            "verifier",
            true,
            true,
            true,
        );
        assert!(report.experiment_succeeded());
        report.filesystem_recoverable = false;
        assert!(!report.experiment_succeeded());
        report.filesystem_recoverable = true;
        report.interruption_point_reached = false;
        assert!(!report.experiment_succeeded());
        report.outcome = "missing".into();
        report.verified_content_extent = 0;
        assert!(!report.experiment_succeeded());
    }

    #[test]
    fn serial_markers_are_parsed() {
        let ev = parse_interruption_evidence("T: write_slowly iter=4\nT: write_slowly iter=5\n");
        assert!(ev.reached);
        assert_eq!(ev.iterations_seen, 2);
        assert!(!ev.completed_cleanly);

        let done = parse_interruption_evidence(
            "T: write_slowly iter=39\n: write_slowly done and closed (flushed)\n",
        );
        assert!(done.completed_cleanly);

        let failed = parse_interruption_evidence("T: write_slowly failed at iter=3\n");
        assert!(failed.failed_early);
        // No flushed-chunk sync line, so the interruption point was never
        // reached; the classifier must treat that as Missing, never success.
        assert!(!failed.reached);
        let (outcome, _) =
            classify_interruption(&failed, &data(SLOW_WRITE_EXPECTED, SLOW_WRITE_EXPECTED));
        assert_eq!(outcome, InterruptedOutcome::Missing);
    }

    fn data(length: usize, verified: usize) -> InspectOutcome {
        InspectOutcome::Data {
            length,
            verified_extent: verified,
            mismatch_at: None,
        }
    }

    #[test]
    fn no_interruption_never_becomes_success() {
        // A "full pattern intact" preserved file does NOT prove an interrupted
        // write if the sync point was never reached: previous run's leftovers
        // must never be converted into success.
        let clean = evidence(false);
        let (outcome, _) =
            classify_interruption(&clean, &data(SLOW_WRITE_EXPECTED, SLOW_WRITE_EXPECTED));
        assert_eq!(outcome, InterruptedOutcome::Missing);
    }

    #[test]
    fn clean_completion_before_stop_is_not_an_interruption() {
        let done = InterruptionEvidence {
            reached: true,
            iterations_seen: 40,
            completed_cleanly: true,
            failed_early: false,
        };
        let (outcome, _) =
            classify_interruption(&done, &data(SLOW_WRITE_EXPECTED, SLOW_WRITE_EXPECTED));
        assert_eq!(outcome, InterruptedOutcome::Missing);
    }

    #[test]
    fn partial_span_classifies_partial() {
        let ev = evidence(true);
        let (outcome, notes) = classify_interruption(&ev, &data(11 * 512, 11 * 512));
        assert_eq!(outcome, InterruptedOutcome::Partial);
        assert!(
            notes.iter().any(|n| n.contains("verified 5632")),
            "partial outcome must state how much was verified: {notes:?}"
        );
    }

    #[test]
    fn an_over_long_volume_is_not_a_survived_prefix() {
        // More pattern-verified bytes than the fixture can write is not a
        // survived prefix of this run's interrupted write: it is content from
        // outside this run, so no content verdict is admissible.
        let ev = evidence(true);
        let over = SLOW_WRITE_EXPECTED + 512;
        let (outcome, notes) = classify_interruption(&ev, &data(over, over));
        assert_eq!(outcome, InterruptedOutcome::Indeterminate);
        assert!(
            notes.iter().any(|n| n.contains("more than the fixture's")),
            "an over-long volume must say why no verdict is admissible: {notes:?}"
        );
    }

    #[test]
    fn corrupted_span_classifies_corrupt() {
        let ev = evidence(true);
        let (outcome, _) = classify_interruption(
            &ev,
            &InspectOutcome::Data {
                length: SLOW_WRITE_EXPECTED,
                verified_extent: 3000,
                mismatch_at: Some(3000),
            },
        );
        assert_eq!(outcome, InterruptedOutcome::Corrupt);
    }

    #[test]
    fn full_pattern_classifies_complete() {
        let ev = evidence(true);
        let (outcome, _) =
            classify_interruption(&ev, &data(SLOW_WRITE_EXPECTED, SLOW_WRITE_EXPECTED));
        assert_eq!(outcome, InterruptedOutcome::Complete);
    }

    #[test]
    fn unreadable_volume_is_indeterminate_not_missing() {
        let ev = evidence(true);
        let (outcome, _) = classify_interruption(
            &ev,
            &InspectOutcome::Unreadable {
                reason: "mount failed".into(),
            },
        );
        assert_eq!(outcome, InterruptedOutcome::Indeterminate);
    }

    #[test]
    fn missing_file_classifies_missing() {
        let ev = evidence(true);
        let (outcome, _) = classify_interruption(
            &ev,
            &InspectOutcome::Missing {
                path: crate::fatfs_inspect::SLOW_FILE.into(),
            },
        );
        assert_eq!(outcome, InterruptedOutcome::Missing);
    }

    #[test]
    fn zero_verified_bytes_is_missing() {
        let ev = evidence(true);
        let (outcome, _) = classify_interruption(
            &ev,
            &InspectOutcome::Data {
                length: 512,
                verified_extent: 0,
                mismatch_at: Some(0),
            },
        );
        assert_eq!(
            outcome,
            InterruptedOutcome::Corrupt,
            "data that is present but wrong is corrupt"
        );
    }

    #[test]
    fn truncated_output_at_end_of_data_is_corrupt() {
        // Truncated output: the preserved file ends exactly where the read
        // fault/truncation hit — missing tail bytes must classify as corrupt
        // (the file is there but not whole), never as complete or partial.
        let ev = evidence(true);
        let (outcome, notes) = classify_interruption(
            &ev,
            &InspectOutcome::Data {
                length: SLOW_WRITE_EXPECTED,
                verified_extent: 10 * 512,
                mismatch_at: Some(SLOW_WRITE_EXPECTED),
            },
        );
        assert_eq!(outcome, InterruptedOutcome::Corrupt);
        assert!(
            notes
                .iter()
                .any(|n| n.contains("truncation at end of data")),
            "truncation must be called out: {notes:?}"
        );
    }

    #[test]
    fn wrong_image_never_certifies_content_recovery() {
        // Wrong-image control at the handoff boundary: content survival is only
        // attributable when the recovery verifier booted the interrupted bytes.
        // A complete-looking report whose verifier booted a different volume
        // must be refused, not merely reported.
        let mut report = build_recovery_report(
            &evidence(true),
            &data(SLOW_WRITE_EXPECTED, SLOW_WRITE_EXPECTED),
            "r1",
            true,
            "sha-of-preserved",
            1,
            "r2",
            true,
            true,
            true,
        );
        assert_eq!(report.outcome, "complete");
        report.verifier_booted_same_bytes = false;
        assert!(
            report.validate().is_err(),
            "content recovery from a different image refused"
        );
        // Honest non-content outcomes stay expressible without the boundary:
        // an indeterminate (unreadable) or missing report does not need the
        // verifier's same-bytes claim to be truthful.
        let mut partial = build_recovery_report(
            &evidence(true),
            &data(7 * 512, 7 * 512),
            "r1",
            true,
            "sha",
            1,
            "r2",
            true,
            true,
            true,
        );
        assert_eq!(partial.outcome, "partial");
        partial.verifier_booted_same_bytes = false;
        assert!(partial.validate().is_err(), "partial also needs same bytes");
    }

    #[test]
    fn report_round_trips() {
        let report = build_recovery_report(
            &evidence(true),
            &data(7 * 512, 7 * 512),
            "aios-run-writer-1",
            true,
            "aaabbbccc",
            131072,
            "aios-run-verifier-2",
            true,
            true,
            true,
        );
        let text = render_recovery_report(&report);
        let parsed = parse_recovery_report(&text).expect("parses");
        assert_eq!(parsed, report);
        report.validate().expect("consistent");
    }

    #[test]
    fn contradictory_reports_are_refused() {
        // C5 detector: a record claiming content success without an
        // interruption having happened contradicts itself.
        let mut report = build_recovery_report(
            &evidence(false),
            &data(SLOW_WRITE_EXPECTED, SLOW_WRITE_EXPECTED),
            "r1",
            true,
            "sha",
            1,
            "r2",
            true,
            true,
            true,
        );
        report.outcome = "complete".to_string();
        assert!(
            report.validate().is_err(),
            "success without interruption refused"
        );

        let mut report = build_recovery_report(
            &evidence(true),
            &data(512, 512),
            "r1",
            true,
            "sha",
            1,
            "r2",
            true,
            true,
            true,
        );
        report.verified_content_extent = 99999;
        report.observed_length = 512;
        assert!(report.validate().is_err(), "extent beyond length refused");

        let mut report = build_recovery_report(
            &evidence(true),
            &data(0, 0),
            "r1",
            true,
            "sha",
            1,
            "r2",
            true,
            true,
            true,
        );
        report.file_present = true;
        assert!(
            report.validate().is_err(),
            "present-but-zero-length refused"
        );
    }

    #[test]
    fn missing_evidence_never_outputs_success() {
        // The whole point: a run with no reachable sync point produces a
        // Missing outcome even if bytes resemble a complete file on disk.
        let report = build_recovery_report(
            &evidence(false),
            &data(SLOW_WRITE_EXPECTED, SLOW_WRITE_EXPECTED),
            "r1",
            true,
            "sha",
            1,
            "r2",
            true,
            true,
            true,
        );
        assert_eq!(report.outcome, "missing");
    }

    fn not_read(reason: &str) -> InspectOutcome {
        InspectOutcome::NotInspected {
            reason: reason.to_string(),
        }
    }

    #[test]
    fn a_volume_nobody_read_is_indeterminate_not_missing() {
        // R1's recovery contract: an absence claim requires a read. Both the
        // interrupted and the never-interrupted shape of a run that did not
        // inspect the volume must land on Indeterminate, and say why.
        for ev in [evidence(true), evidence(false)] {
            let (outcome, notes) = classify_interruption(&ev, &not_read("volume not preserved"));
            assert_eq!(
                outcome,
                InterruptedOutcome::Indeterminate,
                "reached={}",
                ev.reached
            );
            assert!(
                notes.iter().any(|n| n.contains("volume not preserved")),
                "indeterminate must carry its reason: {notes:?}"
            );
        }
    }

    #[test]
    fn leftovers_are_reported_as_leftovers_not_as_an_absence() {
        // The never-interrupted run that *did* read a volume still gets Missing
        // (nothing was interrupted, so there is nothing to recover), but the
        // report now has to say the bytes it saw prove nothing.
        let (outcome, notes) = classify_interruption(
            &evidence(false),
            &data(SLOW_WRITE_EXPECTED, SLOW_WRITE_EXPECTED),
        );
        assert_eq!(outcome, InterruptedOutcome::Missing);
        assert!(
            notes
                .iter()
                .any(|n| n.contains("never showed the sync marker")),
            "the missing verdict must name its own cause: {notes:?}"
        );
        let size = SLOW_WRITE_EXPECTED.to_string();
        assert!(
            notes.iter().any(|n| n.contains(&size)),
            "an unread-as-evidence note must state the observed size: {notes:?}"
        );
    }

    #[test]
    fn an_unread_report_validates_and_round_trips() {
        // The live coordinator's not-triggered shape, as evidence: it must be
        // self-consistent *and* readable back from its own manifest, which used
        // to fail because the parser demanded a verifier run it never had.
        let report = build_recovery_report(
            &evidence(true),
            &not_read("budget elapsed"),
            "writer-only",
            true,
            "",
            0,
            "",
            false,
            false,
            false,
        );
        assert_eq!(report.outcome, "indeterminate");
        assert!(!report.file_present);
        assert_eq!(report.observed_length, 0);
        assert!(
            report.corruption_or_error.contains("budget elapsed"),
            "the reason must survive into the report: {:?}",
            report.corruption_or_error
        );
        assert!(!report.experiment_succeeded());
        assert!(report.validate().is_ok(), "{:?}", report.validate());
        let parsed = parse_recovery_report(&render_recovery_report(&report)).expect("parses");
        assert_eq!(parsed, report);
    }

    #[test]
    fn indeterminate_must_not_carry_content_or_silence() {
        let base = || {
            build_recovery_report(
                &evidence(true),
                &not_read("no read"),
                "w",
                true,
                "",
                0,
                "",
                false,
                false,
                false,
            )
        };
        assert!(base().validate().is_ok());
        let mut sized = base();
        sized.observed_length = 512;
        assert!(
            sized.validate().is_err(),
            "content evidence on an unread volume is refused"
        );
        let mut silent = base();
        silent.corruption_or_error = String::new();
        assert!(
            silent.validate().is_err(),
            "an indeterminate report that does not say why is refused"
        );
    }

    #[test]
    fn corrupt_must_name_its_corruption() {
        let mut report = build_recovery_report(
            &evidence(true),
            &InspectOutcome::Data {
                length: 512,
                verified_extent: 0,
                mismatch_at: Some(0),
            },
            "w",
            true,
            "sha",
            1,
            "v",
            true,
            false,
            false,
        );
        assert_eq!(report.outcome, "corrupt");
        assert!(!report.corruption_or_error.is_empty());
        report.corruption_or_error = String::new();
        assert!(
            report.validate().is_err(),
            "a corruption claim that never says what broke is refused"
        );
    }

    #[test]
    fn an_empty_entry_is_a_valid_observation() {
        // Reached this state through the real reader's own shape: an entry with
        // zero bytes. It used to produce a report validate() rejected by calling
        // it a self-contradiction.
        let report = build_recovery_report(
            &evidence(true),
            &InspectOutcome::Data {
                length: 0,
                verified_extent: 0,
                mismatch_at: None,
            },
            "w",
            true,
            "sha",
            1,
            "v",
            true,
            false,
            false,
        );
        assert_eq!(report.outcome, "missing");
        assert!(!report.file_present);
        assert!(
            report.corruption_or_error.contains("zero-length"),
            "the empty-entry case must stay distinguishable: {:?}",
            report.corruption_or_error
        );
        assert!(report.validate().is_ok(), "{:?}", report.validate());
    }

    #[test]
    fn a_content_claim_without_image_identity_does_not_parse() {
        let report = build_recovery_report(
            &evidence(true),
            &data(7 * 512, 7 * 512),
            "w",
            true,
            "",
            0,
            "",
            true,
            false,
            false,
        );
        assert_eq!(report.outcome, "partial");
        assert!(
            parse_recovery_report(&render_recovery_report(&report)).is_none(),
            "content evidence that cannot name its volume is not evidence"
        );
    }

    fn read_back(total: u64, outcome: &str) -> Option<GuestReadBack> {
        Some(GuestReadBack {
            total,
            outcome: outcome.to_string(),
        })
    }

    /// A report whose host side verified `extent` bytes of content, so the
    /// read-back tests change only the guest side and nothing else.
    fn report_with_extent(extent: usize) -> RecoveryReport {
        build_recovery_report(
            &evidence(true),
            &data(extent, extent),
            "w",
            true,
            "sha",
            1,
            "v",
            true,
            false,
            false,
        )
    }

    #[test]
    fn the_guest_read_back_line_carries_its_own_extent() {
        let line = "RB: recovery_inspect closed=1 total=1536 expected=20480 outcome=PARTIAL\n";
        let rb = parse_guest_read_back(line).expect("the pre-write inspector line must parse");
        assert_eq!(rb.total, 1536);
        assert_eq!(rb.outcome, "PARTIAL");
    }

    #[test]
    fn a_missing_read_back_reads_as_zero_extent_not_as_a_default() {
        // The MISSING path prints no total= token at all. The extent has to come
        // back as 0, because any other value could coincidentally equal the
        // host's verified extent and promote a file the guest never opened.
        let rb = parse_guest_read_back("RB: recovery_inspect outcome=MISSING\n")
            .expect("MISSING is a read-back attempt that found no file");
        assert_eq!(rb.total, 0);
        assert_eq!(rb.outcome, "MISSING");
    }

    #[test]
    fn the_post_write_inspector_line_is_not_recovery_evidence() {
        // `RI` is the tag of the case registered AFTER this boot rewrote the
        // same path, so its total is a same-boot re-read. Only the RB tag binds.
        assert!(
            parse_guest_read_back(
                "RI: recovery_inspect closed=1 total=1536 expected=20480 outcome=PARTIAL\n"
            )
            .is_none(),
            "the post-write inspector must not count as a recovery read-back"
        );
        assert!(
            parse_guest_read_back("[TEST:PASS] recovery.inspect_after_clean_write\n").is_none()
        );
    }

    #[test]
    fn the_read_back_flag_follows_the_measured_extent_and_nothing_else() {
        // The flag is an equality between two independently measured numbers, so
        // each row carries its own host-side extent: a table that fixed the host
        // extent could only ever express "the guest agrees with 20480" and would
        // call the retained take's genuine 1536-byte read-back a failure.
        for (host_extent, total, outcome, expected) in [
            (1536, 1536, "PARTIAL", true),
            (20480, 20480, "COMPLETE", true),
            (20480, 20480, "CORRUPT", false),
            (20480, 20480, "CAPPED", false),
            (20480, 0, "MISSING", false),
            (1536, 512, "PARTIAL", false),
            (1536, 20480, "COMPLETE", false),
            (1536, 0, "NOT_OBSERVED", false),
        ] {
            let mut report = report_with_extent(host_extent);
            report.record_guest_read_back(read_back(total, outcome));
            assert_eq!(
                report.guest_read_back_observed, expected,
                "host_extent={host_extent} total={total} outcome={outcome}"
            );
            assert_eq!(report.guest_read_back_total, total);
            assert_eq!(report.guest_read_back_outcome, outcome);
            assert!(
                report.validate().is_ok(),
                "host_extent={host_extent} total={total} outcome={outcome}: {:?}",
                report.validate()
            );
        }
    }

    #[test]
    fn an_absent_read_back_line_stays_not_observed() {
        // What a guest binary predating the read-back case produces: the flag
        // must stay false and the rows must say the boot printed nothing,
        // rather than borrowing a word that looks like a guest verdict.
        let mut report = report_with_extent(20480);
        report.record_guest_read_back(None);
        assert!(!report.guest_read_back_observed);
        assert_eq!(report.guest_read_back_total, 0);
        assert_eq!(report.guest_read_back_outcome, "NOT_OBSERVED");
    }

    #[test]
    fn a_promoted_read_back_flag_is_refused_by_validation() {
        // The flag may not be set by hand: validate() re-derives it from the
        // extent and outcome word the guest actually printed.
        for (total, outcome) in [(0u64, "PARTIAL"), (20480, "MISSING"), (1536, "PARTIAL")] {
            let mut report = report_with_extent(20480);
            report.record_guest_read_back(read_back(total, outcome));
            report.guest_read_back_observed = true;
            assert!(
                report.validate().is_err(),
                "total={total} outcome={outcome} must not carry a promoted flag"
            );
        }
    }

    #[test]
    fn the_read_back_rows_survive_the_render_round_trip() {
        let mut report = report_with_extent(20480);
        report.record_guest_read_back(parse_guest_read_back(
            "RB: recovery_inspect closed=1 total=20480 expected=20480 outcome=COMPLETE\n",
        ));
        assert!(report.guest_read_back_observed);
        let parsed = parse_recovery_report(&render_recovery_report(&report))
            .expect("a report carrying a guest read-back still parses");
        assert!(parsed.guest_read_back_observed);
        assert_eq!(parsed.guest_read_back_total, 20480);
        assert_eq!(parsed.guest_read_back_outcome, "COMPLETE");
    }

    #[test]
    fn a_report_without_the_read_back_rows_still_parses() {
        // Historical manifests kept from before these rows existed are evidence
        // that must stay readable; losing them to a parse failure would make the
        // repair silently rewrite the record of what was actually observed.
        let rendered = render_recovery_report(&report_with_extent(20480));
        let stripped: String = rendered
            .lines()
            .filter(|l| {
                !l.starts_with("guest_read_back_total=")
                    && !l.starts_with("guest_read_back_outcome=")
            })
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        let parsed = parse_recovery_report(&stripped).expect("a pre-repair manifest must parse");
        assert!(!parsed.guest_read_back_observed);
        assert_eq!(parsed.guest_read_back_total, 0);
        assert_eq!(parsed.guest_read_back_outcome, "NOT_OBSERVED");
    }
}
