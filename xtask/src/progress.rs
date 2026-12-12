//! Serial-log progress tracking: durations, liveness, and timeout diagnosis.
//!
//! [`LogTail`] reads a serial log incrementally, as QEMU appends to it, and
//! hands complete lines to [`ProgressTracker`]. The tracker answers the three
//! questions a timeout report has to answer:
//!
//! * **Is the guest still working?** Every byte appended to the log — not just
//!   every marker — resets [`ProgressTracker::since_progress`]. A guest that is
//!   slowly printing is alive; a guest that has gone quiet for the whole
//!   inactivity budget is not.
//! * **How long did each test take?** [`TestTiming`] pairs a `[TEST:BEGIN]`
//!   with the `[TEST:PASS]`/`[TEST:FAIL]` that closes it, measured against the
//!   harness monotonic clock. This is the "observed per-test allowance" the
//!   budget model is calibrated against, and it is printed with the report.
//! * **What was running when it died?** [`ProgressTracker::diagnose`] names the
//!   last marker seen, the test that never finished, the elapsed time and the
//!   silence, so a timeout says *where* the guest stopped rather than just
//!   *that* it stopped.
//!
//! The tracker is clock-driven but pure otherwise: it never touches the
//! filesystem, so all of it is unit tested by feeding it lines and a clock.

use crate::protocol::{self, TestMarker};
use crate::timeout::{TimeoutBudget, TimeoutReason};
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;
use std::time::{Duration, Instant};

/// How much of the log is read in one go.
const READ_CHUNK: usize = 16 * 1024;

/// How one test ended, for the timing table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimingOutcome {
    Pass,
    Fail,
    /// The test began and was never closed before the run ended.
    Unfinished,
    /// The test began, then reported it could not run on this profile
    /// ([TEST:SKIP]); its short slot is closed, not timed as a pass.
    Skipped,
}

impl TimingOutcome {
    /// Short token used in reports and metadata.
    pub fn as_str(self) -> &'static str {
        match self {
            TimingOutcome::Pass => "pass",
            TimingOutcome::Fail => "fail",
            TimingOutcome::Unfinished => "unfinished",
            TimingOutcome::Skipped => "skipped",
        }
    }
}

/// Wall-clock duration of one test, from BEGIN to PASS/FAIL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestTiming {
    pub name: String,
    pub duration: Duration,
    pub outcome: TimingOutcome,
}

// The tracker's accessors are exercised by this module's own tests; a release
// build only needs `note_bytes`, `note_line`, `into_timings` and `diagnose`.
#[cfg_attr(not(test), allow(dead_code))]
impl TestTiming {
    /// Duration in milliseconds, for reports and metadata.
    pub fn millis(&self) -> u128 {
        self.duration.as_millis()
    }

    /// `name=1.234s` — the form used in reports and artifact sidecars.
    pub fn describe(&self) -> String {
        format!(
            "{}={:.3}s{}",
            self.name,
            self.duration.as_secs_f64(),
            match self.outcome {
                TimingOutcome::Pass => String::new(),
                other => format!(" ({})", other.as_str()),
            }
        )
    }
}

/// What a run knew at the moment it was killed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimeoutDiagnosis {
    /// Total vs inactivity.
    pub reason: TimeoutReason,
    /// The budget the run was given.
    pub budget: TimeoutBudget,
    /// How long the run had been going.
    pub elapsed: Duration,
    /// How long the serial log had been silent.
    pub since_progress: Duration,
    /// Last `[TEST:*]` marker observed, verbatim.
    pub last_marker: Option<String>,
    /// Test that had begun and never finished.
    pub running: Option<String>,
    /// Tests that reached PASS or FAIL.
    pub completed: usize,
    /// Bytes of serial output read.
    pub bytes: u64,
}

impl TimeoutDiagnosis {
    /// One-line diagnosis, also embedded in the run's fatal error and its
    /// artifact sidecar, so a timeout is diagnosable from either.
    ///
    /// Both reasons name the same four facts — how long the run had been going,
    /// how long the guest had been silent, the last marker it emitted and the
    /// test that never finished — because "timed out" alone does not say
    /// whether the guest was slow or wedged, or where it stopped.
    pub fn describe(&self) -> String {
        let silence = format!("{:.1}s", self.since_progress.as_secs_f64());
        let elapsed = format!("{:.1}s", self.elapsed.as_secs_f64());
        let running = self
            .running
            .as_deref()
            .map(|name| format!(", test in flight: {name}"))
            .unwrap_or_default();
        let marker = self
            .last_marker
            .as_deref()
            .map(|line| format!(", last marker: {line:?}"))
            .unwrap_or_else(|| ", no markers seen".to_string());
        let state = format!(
            "elapsed {elapsed} of {}s total, {} test(s) completed, {} bytes of serial \
             output{marker}{running}",
            self.budget.total.as_secs(),
            self.completed,
            self.bytes,
        );
        match self.reason {
            TimeoutReason::Inactivity => format!(
                "no serial progress for {silence} (inactivity budget {}s, {state})",
                self.budget.inactivity.as_secs()
            ),
            TimeoutReason::Total => format!(
                "total budget of {}s exhausted (last progress {silence} ago, {state})",
                self.budget.total.as_secs()
            ),
        }
    }

    /// The `key=value` lines added to a failed run's artifact sidecar.
    pub fn to_text(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!("timeout_reason={}\n", self.reason.as_str()));
        out.push_str(&format!(
            "elapsed_at_kill_secs={:.3}\n",
            self.elapsed.as_secs_f64()
        ));
        out.push_str(&format!(
            "since_progress_secs={:.3}\n",
            self.since_progress.as_secs_f64()
        ));
        out.push_str(&format!(
            "total_budget_secs={}\ninactivity_budget_secs={}\n",
            self.budget.total.as_secs(),
            self.budget.inactivity.as_secs()
        ));
        out.push_str(&format!(
            "last_marker={}\n",
            self.last_marker
                .clone()
                .unwrap_or_else(|| "none".to_string())
        ));
        out.push_str(&format!(
            "running_test={}\n",
            self.running.clone().unwrap_or_else(|| "none".to_string())
        ));
        out.push_str(&format!("tests_completed={}\n", self.completed));
        out.push_str(&format!("serial_bytes={}\n", self.bytes));
        out
    }
}

/// Incremental reader for a serial log that QEMU is still appending to.
///
/// QEMU owns the file: it is created by the guest, appended to, and never
/// rewritten, so a byte offset is a stable position. The tail opens the file on
/// first success (it does not exist until QEMU creates it) and afterwards only
/// reads what was appended, which is what makes "new bytes" a cheap, reliable
/// liveness signal.
pub struct LogTail {
    file: Option<File>,
    offset: u64,
    /// Bytes after the last newline: a line the guest is still writing.
    pending: Vec<u8>,
}

/// What one [`LogTail::poll`] found.
#[derive(Debug, Default)]
pub struct Poll {
    /// Complete lines appended since the previous poll.
    pub lines: Vec<String>,
    /// Bytes appended since the previous poll (including partial lines).
    pub bytes: u64,
}

#[cfg_attr(not(test), allow(dead_code))]
impl LogTail {
    /// A tail that has read nothing.
    pub fn new() -> Self {
        Self {
            file: None,
            offset: 0,
            pending: Vec::new(),
        }
    }

    /// Total bytes read so far.
    pub fn bytes_read(&self) -> u64 {
        self.offset
    }

    /// Read whatever was appended since the last call.
    ///
    /// A missing file is not an error: QEMU has not created it yet.
    pub fn poll(&mut self, path: &Path) -> io::Result<Poll> {
        if self.file.is_none() {
            match File::open(path) {
                Ok(file) => self.file = Some(file),
                Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Poll::default()),
                Err(err) => return Err(err),
            }
        }

        let mut poll = Poll::default();
        let mut chunk = [0u8; READ_CHUNK];
        let file = self.file.as_mut().expect("file just opened");
        loop {
            let read = file.read(&mut chunk)?;
            if read == 0 {
                break;
            }
            poll.bytes += read as u64;
            self.offset += read as u64;
            self.pending.extend_from_slice(&chunk[..read]);
            while let Some(idx) = self.pending.iter().position(|b| *b == b'\n') {
                let mut line: Vec<u8> = self.pending.drain(..=idx).collect();
                // A guest that emits CRLF would otherwise hand every marker a
                // trailing '\r'; the parser trims, but the tracker should not
                // depend on that.
                while line.last() == Some(&b'\n') || line.last() == Some(&b'\r') {
                    line.pop();
                }
                // Lossy per *line*, so a byte that is invalid UTF-8 (a fault
                // dump, an echoed user buffer) cannot hide the rest of the log.
                poll.lines.push(String::from_utf8_lossy(&line).into_owned());
            }
        }
        Ok(poll)
    }

    /// The trailing partial line, if the guest was cut off mid-write.
    ///
    /// Only meaningful once the guest is gone: it is the log's final, newline-
    /// less fragment. It is what the truncated-log check exists to reject, so
    /// it is surfaced rather than parsed as a completed line.
    pub fn take_pending(&mut self) -> Option<String> {
        if self.pending.is_empty() {
            return None;
        }
        let line = String::from_utf8_lossy(&self.pending).into_owned();
        self.pending.clear();
        Some(line)
    }
}

impl Default for LogTail {
    fn default() -> Self {
        Self::new()
    }
}

/// Liveness and per-test timing for one run.
pub struct ProgressTracker {
    started: Instant,
    last_progress: Instant,
    bytes: u64,
    markers: usize,
    /// `[TEST:BEGIN]` markers seen.
    begun: u64,
    /// `[TEST:PASS]`/`[TEST:FAIL]` markers seen.
    closed: u64,
    /// Tests that have begun and not yet been closed, in order.
    running: Vec<String>,
    /// When each in-flight test began.
    began_at: HashMap<String, Instant>,
    timings: Vec<TestTiming>,
    /// Duration of the slowest test observed so far.
    slowest: Duration,
    /// Longest the log stayed silent between two progress events.
    max_silence: Duration,
    last_marker: Option<String>,
    /// Whether the guest has produced any output at all yet.
    saw_output: bool,
}

#[cfg_attr(not(test), allow(dead_code))]
impl ProgressTracker {
    /// Start tracking; both clocks begin now.
    pub fn new() -> Self {
        let now = Instant::now();
        Self {
            started: now,
            last_progress: now,
            bytes: 0,
            markers: 0,
            begun: 0,
            closed: 0,
            running: Vec::new(),
            began_at: HashMap::new(),
            timings: Vec::new(),
            slowest: Duration::ZERO,
            max_silence: Duration::ZERO,
            last_marker: None,
            saw_output: false,
        }
    }

    /// Record appended bytes: any byte at all is progress.
    ///
    /// The silence between two progress events is what the inactivity clock
    /// measures, so it is recorded: it is the number the inactivity budget has
    /// to beat, and printing it is what makes that claim checkable.
    pub fn note_bytes(&mut self, bytes: u64) {
        if bytes == 0 {
            return;
        }
        let now = Instant::now();
        self.max_silence = self
            .max_silence
            .max(now.saturating_duration_since(self.last_progress));
        self.bytes += bytes;
        self.last_progress = now;
        self.saw_output = true;
    }

    /// Record one complete log line, tracking markers and test durations.
    pub fn note_line(&mut self, line: &str) {
        let Some(marker) = protocol::parse_test_marker(line) else {
            return;
        };
        self.markers += 1;
        self.last_marker = Some(line.trim().to_string());
        match marker {
            TestMarker::Begin { name } => {
                self.begun += 1;
                self.running.push(name.clone());
                self.began_at.insert(name, Instant::now());
            }
            TestMarker::Pass { name, .. } => self.finish(&name, TimingOutcome::Pass),
            TestMarker::Fail { name, .. } => self.finish(&name, TimingOutcome::Fail),
            TestMarker::Skipped { name, .. } => self.finish(&name, TimingOutcome::Skipped),
        }
    }

    fn finish(&mut self, name: &str, outcome: TimingOutcome) {
        self.closed += 1;
        // Tests are closed most-recent-first: a repeated name (a kernel bug the
        // parser reports separately) resolves to the latest in-flight one.
        let pos = self.running.iter().rposition(|n| n == name);
        if let Some(pos) = pos {
            self.running.remove(pos);
        }
        let started = self.began_at.remove(name);
        // A PASS/FAIL without a BEGIN (a filtered-out test, or a kernel that
        // reports a result it never announced) has no measurable duration, so
        // it is counted but not timed.
        if let Some(started) = started {
            let duration = started.elapsed();
            self.slowest = self.slowest.max(duration);
            self.timings.push(TestTiming {
                name: name.to_string(),
                duration,
                outcome,
            });
        }
    }

    /// How long the run has been going.
    pub fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }

    /// How long the serial log has been silent.
    pub fn since_progress(&self) -> Duration {
        self.last_progress.elapsed()
    }

    /// When the log last changed: the instant the inactivity clock is measured
    /// from, so a monotonic comparison cannot be skewed by a second clock read.
    pub fn last_progress_instant(&self) -> Instant {
        self.last_progress
    }

    /// Duration of the slowest test that has finished.
    ///
    /// The inactivity budget is scaled by this: a suite that has already shown
    /// it can stay quiet for 18s is not failed for staying quiet for 30s.
    pub fn slowest_observed(&self) -> Duration {
        self.slowest
    }

    /// Longest the serial log stayed completely silent.
    pub fn max_silence(&self) -> Duration {
        self.max_silence
    }

    /// Has the guest produced any output at all?
    pub fn saw_output(&self) -> bool {
        self.saw_output
    }

    /// Per-test durations, in completion order.
    pub fn timings(&self) -> &[TestTiming] {
        &self.timings
    }

    /// Take the timings, marking every test still in flight as unfinished.
    ///
    /// A run that was killed mid-test still owes a row for that test: the
    /// report has to name the test that was running when the budget ran out.
    pub fn into_timings(mut self) -> Vec<TestTiming> {
        for name in &self.running {
            if let Some(started) = self.began_at.get(name) {
                self.timings.push(TestTiming {
                    name: name.clone(),
                    duration: started.elapsed(),
                    outcome: TimingOutcome::Unfinished,
                });
            }
        }
        self.timings
    }

    /// Number of `[TEST:BEGIN]` markers observed: the suite's observed size,
    /// which is what extends the total budget.
    pub fn tests_started(&self) -> u64 {
        self.begun
    }

    /// Tests that reached PASS or FAIL.
    pub fn completed(&self) -> usize {
        self.closed as usize
    }

    /// Last marker line seen, verbatim.
    pub fn last_marker(&self) -> Option<&str> {
        self.last_marker.as_deref()
    }

    /// The test that began most recently and has not been closed.
    pub fn running_test(&self) -> Option<&str> {
        self.running.last().map(String::as_str)
    }

    /// Bytes of serial output read so far.
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// Build the diagnosis for a run killed at `reason`.
    pub fn diagnose(&self, reason: TimeoutReason, budget: &TimeoutBudget) -> TimeoutDiagnosis {
        TimeoutDiagnosis {
            reason,
            budget: *budget,
            elapsed: self.elapsed(),
            since_progress: self.since_progress(),
            last_marker: self.last_marker.clone(),
            running: self.running_test().map(|s| s.to_string()),
            completed: self.completed(),
            bytes: self.bytes,
        }
    }
}

impl Default for ProgressTracker {
    fn default() -> Self {
        Self::new()
    }
}

/// Summaries of a timing table, for the report footer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimingSummary {
    pub count: usize,
    pub total: Duration,
    pub mean: Duration,
    pub max: Duration,
}

/// Aggregate the durations of every timed test.
pub fn summarize(timings: &[TestTiming]) -> TimingSummary {
    let count = timings.len();
    let total: Duration = timings.iter().map(|t| t.duration).sum();
    let mean = if count == 0 {
        Duration::ZERO
    } else {
        total / count as u32
    };
    let max = timings.iter().map(|t| t.duration).max().unwrap_or_default();
    TimingSummary {
        count,
        total,
        mean,
        max,
    }
}

/// The `count` slowest timings, slowest first.
///
/// A test suite's cost is dominated by a handful of tests, and those are the
/// ones a budget decision needs to see, so the report shows them rather than
/// all 47 rows twice.
pub fn slowest(timings: &[TestTiming], count: usize) -> Vec<&TestTiming> {
    let mut sorted: Vec<&TestTiming> = timings.iter().collect();
    sorted.sort_by(|a, b| b.duration.cmp(&a.duration).then(a.name.cmp(&b.name)));
    sorted.truncate(count);
    sorted
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn append(path: &Path, text: &str) {
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(path)
            .unwrap();
        file.write_all(text.as_bytes()).unwrap();
        file.flush().unwrap();
    }

    // ------------------------------------------------------------- LogTail

    #[test]
    fn a_missing_log_is_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let mut tail = LogTail::new();
        let poll = tail.poll(&dir.path().join("serial.log")).unwrap();
        assert!(poll.lines.is_empty());
        assert_eq!(poll.bytes, 0);
    }

    #[test]
    fn the_tail_reads_only_what_was_appended() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("serial.log");
        let mut tail = LogTail::new();

        append(&path, "one\ntwo\n");
        let poll = tail.poll(&path).unwrap();
        assert_eq!(poll.lines, vec!["one", "two"]);
        assert_eq!(poll.bytes, 8);

        let poll = tail.poll(&path).unwrap();
        assert!(poll.lines.is_empty(), "nothing new must be re-reported");
        assert_eq!(poll.bytes, 0);

        append(&path, "three\n");
        let poll = tail.poll(&path).unwrap();
        assert_eq!(poll.lines, vec!["three"]);
        assert_eq!(tail.bytes_read(), 14);
    }

    /// The whole point of tracking bytes: a partial line is progress even
    /// though no complete marker has arrived yet.
    #[test]
    fn a_partial_line_counts_as_progress_without_becoming_a_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("serial.log");
        let mut tail = LogTail::new();

        append(&path, "[TEST:BEG");
        let poll = tail.poll(&path).unwrap();
        assert!(poll.lines.is_empty(), "an incomplete line is not a line");
        assert_eq!(poll.bytes, 9, "but it is progress");

        append(&path, "IN] boot\n");
        let poll = tail.poll(&path).unwrap();
        assert_eq!(poll.lines, vec!["[TEST:BEGIN] boot"]);
    }

    #[test]
    fn crlf_lines_are_stripped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("serial.log");
        let mut tail = LogTail::new();
        append(&path, "[TEST:PASS] boot\r\n");
        let poll = tail.poll(&path).unwrap();
        assert_eq!(poll.lines, vec!["[TEST:PASS] boot"]);
    }

    /// A fault dump emits bytes that are not UTF-8; the surrounding markers
    /// must survive.
    #[test]
    fn invalid_utf8_cannot_hide_the_rest_of_the_log() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("serial.log");
        let mut tail = LogTail::new();
        append(&path, "[TEST:BEGIN] boot\n");
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        file.write_all(&[0xff, 0xfe, b'\n']).unwrap();
        file.write_all(b"[TEST:PASS] boot\n").unwrap();
        drop(file);

        let poll = tail.poll(&path).unwrap();
        let marker = poll
            .lines
            .iter()
            .find(|line| line.contains("[TEST:PASS]"))
            .expect("the PASS marker must survive a bad byte");
        assert_eq!(marker, "[TEST:PASS] boot");
    }

    #[test]
    fn the_trailing_partial_line_is_surfaced_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("serial.log");
        let mut tail = LogTail::new();
        append(&path, "[TEST:PA");
        tail.poll(&path).unwrap();
        assert_eq!(tail.take_pending().as_deref(), Some("[TEST:PA"));
        assert_eq!(tail.take_pending(), None, "and only once");
    }

    /// Reading more than one chunk: a real log is bigger than READ_CHUNK.
    #[test]
    fn a_log_larger_than_one_chunk_is_read_completely() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("serial.log");
        let mut tail = LogTail::new();
        let line = "[TEST:PASS] filler\n";
        let reps = (READ_CHUNK * 3) / line.len() + 10;
        append(&path, &line.repeat(reps));
        let poll = tail.poll(&path).unwrap();
        assert_eq!(poll.lines.len(), reps);
    }

    // --------------------------------------------------------- ProgressTracker

    fn tracker_with_timings() -> ProgressTracker {
        let mut tracker = ProgressTracker::new();
        for (i, name) in ["a", "b", "c"].iter().enumerate() {
            tracker.note_line(&format!("[TEST:BEGIN] {name}"));
            if i == 1 {
                std::thread::sleep(Duration::from_millis(30));
            }
            tracker.note_line(&format!("[TEST:PASS] {name}"));
        }
        tracker
    }

    #[test]
    fn every_began_test_is_timed() {
        let tracker = tracker_with_timings();
        let timings = tracker.timings();
        assert_eq!(timings.len(), 3);
        assert_eq!(timings[0].name, "a");
        assert_eq!(timings[1].name, "b");
        assert!(timings.iter().all(|t| t.outcome == TimingOutcome::Pass));
    }

    /// The slowest test has to be identifiable: it is what the per-test
    /// allowance is calibrated against.
    #[test]
    fn the_slowest_test_is_identifiable() {
        let tracker = tracker_with_timings();
        let slowest = slowest(tracker.timings(), 1);
        assert_eq!(slowest[0].name, "b", "b slept, so b must be slowest");
        assert!(slowest[0].duration >= Duration::from_millis(25));
    }

    #[test]
    fn a_failed_test_is_timed_too() {
        let mut tracker = ProgressTracker::new();
        tracker.note_line("[TEST:BEGIN] boot");
        tracker.note_line("[TEST:FAIL] boot reason=\"boom\"");
        assert_eq!(tracker.timings().len(), 1);
        assert_eq!(tracker.timings()[0].outcome, TimingOutcome::Fail);
        assert_eq!(tracker.completed(), 1);
    }

    #[test]
    fn an_unclosed_test_is_reported_as_in_flight_and_timed() {
        let mut tracker = ProgressTracker::new();
        tracker.note_line("[TEST:BEGIN] boot");
        tracker.note_line("[TEST:BEGIN] hang");
        assert_eq!(tracker.running_test(), Some("hang"));
        assert_eq!(tracker.completed(), 0);

        let timings = tracker.into_timings();
        assert_eq!(timings.len(), 2, "the in-flight test still owes a row");
        assert_eq!(timings[1].name, "hang");
        assert_eq!(timings[1].outcome, TimingOutcome::Unfinished);
    }

    /// A repeated name resolves to the latest in-flight instance.
    #[test]
    fn a_repeated_name_closes_the_latest_instance() {
        let mut tracker = ProgressTracker::new();
        tracker.note_line("[TEST:BEGIN] boot");
        tracker.note_line("[TEST:BEGIN] boot");
        tracker.note_line("[TEST:PASS] boot");
        assert_eq!(tracker.running_test(), Some("boot"), "one is still open");
        assert_eq!(tracker.completed(), 1);
        tracker.note_line("[TEST:PASS] boot");
        assert_eq!(tracker.running_test(), None);
        assert_eq!(tracker.completed(), 2, "every result is counted once");
        assert_eq!(tracker.tests_started(), 2);
    }

    /// A result without a BEGIN is counted, but has no duration to report.
    #[test]
    fn a_result_without_a_begin_is_not_timed() {
        let mut tracker = ProgressTracker::new();
        tracker.note_line("[TEST:PASS] ghost");
        assert!(tracker.timings().is_empty());
        assert_eq!(tracker.tests_started(), 0);
    }

    #[test]
    fn non_marker_lines_are_not_markers() {
        let mut tracker = ProgressTracker::new();
        tracker.note_line("Hardware discovery complete.");
        tracker.note_line("[TEST:SUITE_COMPLETE] passed=2 failed=0");
        assert_eq!(tracker.markers, 0);
        assert!(tracker.last_marker().is_none());
    }

    #[test]
    fn bytes_alone_reset_the_progress_clock() {
        let mut tracker = ProgressTracker::new();
        assert!(!tracker.saw_output());
        std::thread::sleep(Duration::from_millis(20));
        let before = tracker.since_progress();
        tracker.note_bytes(0);
        assert!(
            tracker.since_progress() >= before,
            "zero bytes is not progress"
        );
        tracker.note_bytes(42);
        assert!(tracker.saw_output());
        assert!(
            tracker.since_progress() < before,
            "bytes must reset the inactivity clock"
        );
        assert_eq!(tracker.bytes(), 42);
    }

    /// Progress is bytes, not just markers: a guest printing non-marker output
    /// is alive and must not be killed.
    #[test]
    fn a_guest_that_only_prints_noise_is_still_making_progress() {
        let mut tracker = ProgressTracker::new();
        std::thread::sleep(Duration::from_millis(20));
        tracker.note_bytes(7);
        assert!(tracker.since_progress() < Duration::from_millis(10));
        assert_eq!(tracker.completed(), 0, "no markers, but still alive");
    }

    #[test]
    fn the_observed_suite_size_grows_with_each_begin() {
        let mut tracker = ProgressTracker::new();
        assert_eq!(tracker.tests_started(), 0);
        tracker.note_line("[TEST:BEGIN] a");
        assert_eq!(tracker.tests_started(), 1);
        tracker.note_line("[TEST:PASS] a");
        assert_eq!(
            tracker.tests_started(),
            1,
            "closing a test does not shrink it"
        );
        tracker.note_line("[TEST:BEGIN] b");
        assert_eq!(tracker.tests_started(), 2);
    }

    #[test]
    fn a_diagnosis_names_where_the_run_stopped() {
        let mut tracker = ProgressTracker::new();
        tracker.note_bytes(120);
        tracker.note_line("[TEST:BEGIN] boot");
        tracker.note_line("[TEST:PASS] boot");
        tracker.note_line("[TEST:BEGIN] sched_no_starvation");
        let budget = TimeoutBudget::from_secs(60);
        let diagnosis = tracker.diagnose(TimeoutReason::Inactivity, &budget);

        assert_eq!(diagnosis.reason, TimeoutReason::Inactivity);
        assert_eq!(diagnosis.running.as_deref(), Some("sched_no_starvation"));
        assert_eq!(diagnosis.completed, 1);
        assert_eq!(diagnosis.bytes, 120);

        let text = diagnosis.describe();
        assert!(text.contains("sched_no_starvation"), "{text}");
        assert!(text.contains("inactivity"), "{text}");
        assert!(text.contains("[TEST:BEGIN] sched_no_starvation"), "{text}");

        let meta = diagnosis.to_text();
        assert!(meta.contains("timeout_reason=inactivity"), "{meta}");
        assert!(meta.contains("running_test=sched_no_starvation"), "{meta}");
        assert!(meta.contains("elapsed_at_kill_secs="), "{meta}");
        assert!(meta.contains("since_progress_secs="), "{meta}");
    }

    /// A guest that never spoke has no marker to name, and the diagnosis has
    /// to say so rather than inventing one.
    #[test]
    fn a_silent_guest_has_no_marker_to_name() {
        let tracker = ProgressTracker::new();
        let diagnosis = tracker.diagnose(TimeoutReason::Total, &TimeoutBudget::from_secs(60));
        assert_eq!(diagnosis.last_marker, None);
        assert_eq!(diagnosis.running, None);
        let text = diagnosis.describe();
        assert!(text.contains("no markers seen"), "{text}");
        // The sidecar must say so explicitly rather than leaving the field out.
        assert!(diagnosis.to_text().contains("last_marker=none"), "{text}");
    }

    #[test]
    fn the_summary_aggregates_the_table() {
        let timings = vec![
            TestTiming {
                name: "a".into(),
                duration: Duration::from_millis(100),
                outcome: TimingOutcome::Pass,
            },
            TestTiming {
                name: "b".into(),
                duration: Duration::from_millis(300),
                outcome: TimingOutcome::Pass,
            },
        ];
        let summary = summarize(&timings);
        assert_eq!(summary.count, 2);
        assert_eq!(summary.total, Duration::from_millis(400));
        assert_eq!(summary.mean, Duration::from_millis(200));
        assert_eq!(summary.max, Duration::from_millis(300));
        assert_eq!(summarize(&[]).mean, Duration::ZERO);
    }

    #[test]
    fn slowest_is_bounded_and_ordered() {
        let timings = vec![
            TestTiming {
                name: "a".into(),
                duration: Duration::from_millis(100),
                outcome: TimingOutcome::Pass,
            },
            TestTiming {
                name: "b".into(),
                duration: Duration::from_millis(300),
                outcome: TimingOutcome::Pass,
            },
            TestTiming {
                name: "c".into(),
                duration: Duration::from_millis(200),
                outcome: TimingOutcome::Pass,
            },
        ];
        let top = slowest(&timings, 2);
        assert_eq!(
            top.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(),
            vec!["b", "c"]
        );
        assert_eq!(slowest(&timings, 0).len(), 0);
        assert_eq!(slowest(&timings, 99).len(), 3);
    }

    #[test]
    fn a_timing_renders_with_its_outcome() {
        let timing = TestTiming {
            name: "boot".into(),
            duration: Duration::from_millis(1500),
            outcome: TimingOutcome::Pass,
        };
        assert_eq!(timing.describe(), "boot=1.500s");
        assert_eq!(timing.millis(), 1500);
        let unfinished = TestTiming {
            outcome: TimingOutcome::Unfinished,
            ..timing
        };
        assert_eq!(unfinished.describe(), "boot=1.500s (unfinished)");
    }
}
