//! Test protocol: serial marker parsing and result types.

/// Result of a single test.
#[derive(Debug, Clone)]
pub enum TestResult {
    Pass {
        name: String,
        details: Option<String>,
    },
    Fail {
        name: String,
        reason: String,
    },
    Timeout {
        name: String,
    },
    /// The test could not run on this profile: the device or resource it
    /// requires is absent. Counted as skipped/unsupported coverage, never as
    /// exercised coverage (see Checkpoint 2).
    Skipped {
        name: String,
        reason: String,
    },
}

/// Parse a test marker from a serial output line.
///
/// Recognized formats:
///   [TEST:BEGIN] <name>
///   [TEST:PASS] <name> [details]
///   [TEST:FAIL] <name> reason="<reason>"
///   [TEST:SKIP] <name> reason="<reason>"
pub fn parse_test_marker(line: &str) -> Option<TestMarker> {
    let line = line.trim();

    if let Some(rest) = line.strip_prefix("[TEST:BEGIN] ") {
        return Some(TestMarker::Begin {
            name: rest.trim().to_string(),
        });
    }

    if let Some(rest) = line.strip_prefix("[TEST:PASS] ") {
        let rest = rest.trim();
        // Split name and optional details.
        let (name, details) = if let Some(idx) = rest.find(' ') {
            (rest[..idx].to_string(), Some(rest[idx + 1..].to_string()))
        } else {
            (rest.to_string(), None)
        };
        return Some(TestMarker::Pass { name, details });
    }

    if let Some(rest) = line.strip_prefix("[TEST:FAIL] ") {
        let (name, reason) = split_name_reason(rest, "kernel reported failure");
        return Some(TestMarker::Fail { name, reason });
    }

    if let Some(rest) = line.strip_prefix("[TEST:SKIP] ") {
        let (name, reason) = split_name_reason(rest, "required device or profile not present");
        return Some(TestMarker::Skipped { name, reason });
    }

    None
}

/// Split the `name` and optional `reason="..."` from a FAIL or SKIP marker's
/// remainder; `fallback` is used when no reason attribute is present.
fn split_name_reason(rest: &str, fallback: &str) -> (String, String) {
    let rest = rest.trim();
    if let Some(idx) = rest.find(" reason=") {
        let name = rest[..idx].to_string();
        let reason_part = &rest[idx + 8..];
        let reason = reason_part
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .unwrap_or(reason_part)
            .to_string();
        (name, reason)
    } else {
        (rest.to_string(), fallback.to_string())
    }
}

/// A parsed test marker from serial output.
#[derive(Debug, Clone)]
pub enum TestMarker {
    Begin {
        name: String,
    },
    Pass {
        name: String,
        details: Option<String>,
    },
    Fail {
        name: String,
        reason: String,
    },
    Skipped {
        name: String,
        reason: String,
    },
}

/// Check if a line indicates a fatal kernel condition.
pub fn fatal_kernel_line(line: &str) -> bool {
    const PATTERNS: &[&str] = &[
        "KERNEL PANIC",
        "DOUBLE FAULT",
        "TRIPLE FAULT",
        "GENERAL PROTECTION FAULT",
        "unexpected reboot",
        // The storage probe's own verdict. It stays out of the [TEST:*] tally
        // so the suite count is unchanged, but a claim like "the read-only
        // device ACCEPTED a write" must fail the run, not sit in a log nobody
        // reads.
        "[BLK:FAIL]",
        // The filesystem fixture gate's own verdict (kernel/src/storage/
        // fsprobe.rs, the read-only/writable fixture contract Claude's
        // filesystem-resilience milestone documents): a failed guest FS
        // assertion — attach failure, read-only device that accepted a write,
        // fixture marker corruption — fails the run even though it emits no
        // [TEST:*] marker.
        "[FS:FAIL]",
    ];

    PATTERNS.iter().any(|p| line.contains(p))
}

/// Check if a line indicates a successful boot (for basic boot tests).
pub fn boot_success_marker(line: &str) -> bool {
    const MARKERS: &[&str] = &[
        "BOOT_OK",
        "Hardware discovery complete",
        "Type 'help'",
        "Boot shell ready",
    ];

    MARKERS.iter().any(|m| line.contains(m))
}

/// The OVMF signature of a firmware-level boot stall.
///
/// Observed when two TCG + OVMF VMs boot concurrently: `BdsDxe` cannot read
/// the IDE disk at all, finds no bootable option, and parks on the boot
/// manager prompt. With `-display none`, `-monitor none` and no stdin there is
/// no way for a key to arrive, so the VM sits there until the harness times
/// it out. Detecting it turns an anonymous timeout into an actionable
/// diagnosis (see [`FIRMWARE_STALL_HINT`]).
pub fn firmware_stall_line(line: &str) -> bool {
    // Only the two lines BdsDxe emits when it found *nothing* to boot.
    //
    // A single `failed to load BootNNNN` line is deliberately NOT a stall:
    // on a healthy q35 boot OVMF first fails Boot0002 ("UEFI Misc Device")
    // and then loads Boot0003 (the disk). Matching on the failed-load line
    // alone marked a 16/16 green run as stalled.
    const PATTERNS: &[&str] = &[
        "Press any key to enter the Boot Manager Menu",
        "No bootable option or device was found.",
    ];
    PATTERNS.iter().any(|p| line.contains(p))
}

/// What to do when [`firmware_stall_line`] matches.
pub const FIRMWARE_STALL_HINT: &str = "\
[harness] OVMF stalled at the boot manager: it could not load the boot disk.
[harness] If another QEMU suite is running concurrently, take /tmp/aios-qemu-lock
[harness] (see 'Concurrency' in tests/README.md). Otherwise check that
[harness] target/disk.img exists and that OVMF_DIR points at a usable firmware.";

/// Check if a line indicates the test suite has completed.
/// Format: [TEST:SUITE_COMPLETE] passed=13 failed=0 [skipped=N]
pub fn suite_complete_marker(line: &str) -> bool {
    line.contains("[TEST:SUITE_COMPLETE]")
}

/// The one `[LOCK:ORDER]` shape a green run is *expected* to carry: the pair
/// `ipctest.rs`'s `sync.lock_order_violation` negative control takes on purpose,
/// to prove the kernel's order detector still fires. Its ranks come from
/// `LOCK_CLASSES` (`ipc` = 0, `pmm` = 2), so the string is part of that test's
/// contract, not an accident of formatting.
pub const LOCK_ORDER_PROBE: &str = "acquiring=ipc.order_probe(0) held=pmm.order_probe(2)";

/// The `acquiring=<name>(<rank>) held=<name>(<rank>)` payload of a
/// `[LOCK:ORDER]` marker, or `None` for any other line.
///
/// Extracted as a *shape* rather than kept as a line because the runner counts
/// occurrences per shape: one inverted pair repeated 400 times is one finding,
/// while two distinct pairs are two, and a gate that only printed a total would
/// hide the second behind the first.
pub fn lock_order_shape(line: &str) -> Option<String> {
    const MARKER: &str = "[LOCK:ORDER]";
    let idx = line.find(MARKER)?;
    let rest = line[idx + MARKER.len()..].trim_start();
    let acquiring = rest.strip_prefix("acquiring=")?;
    let end = acquiring.find(" held=")?;
    let held = &acquiring[end + " held=".len()..];
    let held = held.split_whitespace().next().unwrap_or(held);
    let shape = format!("acquiring={} held={}", &acquiring[..end], held);
    Some(shape)
}

/// Parse the suite-complete marker to extract pass/fail/skip counts.
///
/// Returns `None` if the line is a suite-complete marker but its totals are
/// malformed (missing tokens or non-numeric values) — this lets the runner
/// report a "malformed totals" failure instead of silently treating bad data
/// as a zero count.
///
/// `skipped` is optional: a suite that genuinely skipped nothing may omit it
/// (a null run evidently emitted no `[TEST:SKIP]` markers). A suite that
/// skipped something but omits the total fails later, in the runner, because
/// its own coverage claim (no skipped tests) contradicts its markers.
pub fn parse_suite_complete(line: &str) -> Option<SuiteCompleteInfo> {
    let rest = line.strip_prefix("[TEST:SUITE_COMPLETE] ")?;
    let mut passed: Option<usize> = None;
    let mut failed: Option<usize> = None;
    let mut skipped: Option<usize> = None;
    for part in rest.split_whitespace() {
        if let Some((key, val)) = part.split_once('=') {
            // A non-numeric value makes the totals malformed.
            let v: usize = val.parse().ok()?;
            match key {
                "passed" => passed = Some(v),
                "failed" => failed = Some(v),
                "skipped" => skipped = Some(v),
                _ => {}
            }
        }
    }
    Some(SuiteCompleteInfo {
        passed: passed?,
        failed: failed?,
        skipped,
    })
}

/// Parsed suite-complete information.
#[derive(Debug, Clone)]
pub struct SuiteCompleteInfo {
    pub passed: usize,
    pub failed: usize,
    /// `None` when the suite did not report a skip total.
    pub skipped: Option<usize>,
}

/// Default Tier 3A bare-metal latency limits (`MILESTONE_1.md` §3).
pub const M1_HW_MAX_P99_NS: u64 = 200_000;
pub const M1_HW_MAX_JITTER_NS: u64 = 500_000;

/// Minimum counters required by the M1-6 end-to-end gate.
pub const M1_MIN_VETOES: u64 = 1;
pub const M1_MIN_STALE_FALLBACKS: u64 = 1;
pub const M1_MIN_AI_INFERENCES: u64 = 10;

/// Version 2 records measure wake lateness against the original 1 kHz grid.
/// The response includes publication. The 5 ms work limit remains functional.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct M1Timing {
    pub period_ns: u64,
    pub waits: u64,
    pub skipped: u64,
    pub late: u64,
    pub response_ns: u64,
}

const M1_MIN_RELEASES: u64 = 10_000;
const M1_PERIOD_NS: u64 = 1_000_000;

/// Legacy summaries are still usable for functional checks. Refuse partial
/// timing extensions, conflicting aliases and repeated counters in either form.
fn m1_timing(rest: &str) -> Result<Option<M1Timing>, ()> {
    let mut fields = std::collections::BTreeMap::new();
    for token in rest.split_whitespace() {
        let (key, value) = token.split_once('=').ok_or(())?;
        let key = match key {
            "min_jitter_ns" => "min",
            "p50_jitter_ns" => "p50",
            "p99_jitter_ns" => "p99",
            "max_jitter_ns" => "max",
            other => other,
        };
        if key.is_empty() || value.is_empty() || fields.insert(key, value).is_some() {
            return Err(());
        }
    }
    let keys = ["v", "period_ns", "waits", "skipped", "late", "response_ns"];
    if keys.iter().all(|key| !fields.contains_key(*key)) {
        return Ok(None);
    }
    let number = |key: &str| fields.get(key).ok_or(())?.parse::<u64>().map_err(|_| ());
    if number("v")? != 2 {
        return Err(());
    }
    Ok(Some(M1Timing {
        period_ns: number("period_ns")?,
        waits: number("waits")?,
        skipped: number("skipped")?,
        late: number("late")?,
        response_ns: number("response_ns")?,
    }))
}

/// Parsed telemetry summary emitted by `user/m1_rt_ctrl`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct M1RtStats {
    pub timing: Option<M1Timing>,
    pub ticks: u64,
    pub min_jitter_ns: u64,
    pub p50_jitter_ns: u64,
    pub p99_jitter_ns: u64,
    pub max_jitter_ns: u64,
    pub misses: u64,
    pub vetoes: u64,
    pub stale_fallbacks: u64,
    pub torn: u64,
}

/// Combined M1 gate metrics (from `m1_rt_ctrl` + `m1_ai_worker` or a single
/// `m1: jitter_ns` summary line).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct M1GateMetrics {
    pub timing: Option<M1Timing>,
    pub test_name: String,
    pub ticks: Option<u64>,
    pub min_jitter_ns: Option<u64>,
    pub p50_jitter_ns: u64,
    pub p99_jitter_ns: u64,
    pub max_jitter_ns: u64,
    pub misses: u64,
    pub vetoes: u64,
    pub stale_fallbacks: u64,
    pub ai_inferences: u64,
    pub torn: u64,
}

impl M1GateMetrics {
    /// Build a combined gate record from an `M1RtStats` line and `ai_inferences`.
    pub fn from_parts(test_name: impl Into<String>, rt: M1RtStats, ai_inferences: u64) -> Self {
        Self {
            test_name: test_name.into(),
            timing: rt.timing,
            ticks: Some(rt.ticks),
            min_jitter_ns: Some(rt.min_jitter_ns),
            p50_jitter_ns: rt.p50_jitter_ns,
            p99_jitter_ns: rt.p99_jitter_ns,
            max_jitter_ns: rt.max_jitter_ns,
            misses: rt.misses,
            vetoes: rt.vetoes,
            stale_fallbacks: rt.stale_fallbacks,
            ai_inferences,
            torn: rt.torn,
        }
    }

    /// Enforce functional M1 gate invariants (`misses=0`, `vetoes>=1`,
    /// `stale_fallbacks>=1`, `ai_inferences>=10`, `torn=0`).
    pub fn check_thresholds(&self) -> Result<(), String> {
        if self.misses != 0 {
            return Err(format!(
                "{}: deadline misses={} (expected 0)",
                self.test_name, self.misses
            ));
        }
        if self.vetoes < M1_MIN_VETOES {
            return Err(format!(
                "{}: vetoes={} (expected >= {M1_MIN_VETOES})",
                self.test_name, self.vetoes
            ));
        }
        if self.stale_fallbacks < M1_MIN_STALE_FALLBACKS {
            return Err(format!(
                "{}: stale_fallbacks={} (expected >= {M1_MIN_STALE_FALLBACKS})",
                self.test_name, self.stale_fallbacks
            ));
        }
        if self.ai_inferences < M1_MIN_AI_INFERENCES {
            return Err(format!(
                "{}: ai_inferences={} (expected >= {M1_MIN_AI_INFERENCES})",
                self.test_name, self.ai_inferences
            ));
        }
        if self.torn != 0 {
            return Err(format!(
                "{}: torn={} (expected 0)",
                self.test_name, self.torn
            ));
        }
        Ok(())
    }

    /// Enforce Tier 3A bare-metal latency ceilings on top of functional checks.
    pub fn check_hw_thresholds(&self, max_p99_ns: u64, max_jitter_ns: u64) -> Result<(), String> {
        self.check_thresholds()?;
        if self.p99_jitter_ns > max_p99_ns {
            return Err(format!(
                "{}: p99_jitter_ns={} exceeds Tier 3A budget {max_p99_ns} ns",
                self.test_name, self.p99_jitter_ns
            ));
        }
        if self.max_jitter_ns > max_jitter_ns {
            return Err(format!(
                "{}: max_jitter_ns={} exceeds Tier 3A budget {max_jitter_ns} ns",
                self.test_name, self.max_jitter_ns
            ));
        }
        let ticks = self.ticks.unwrap_or(0);
        if ticks < M1_MIN_RELEASES {
            return Err(format!(
                "{}: {ticks} outputs, need at least {M1_MIN_RELEASES} for hardware timing",
                self.test_name
            ));
        }
        let t = self.timing.ok_or_else(|| {
            format!("{}: missing fixed-period v2 timing evidence", self.test_name)
        })?;
        if t.period_ns != M1_PERIOD_NS || t.waits != 0 || t.skipped != 0 || t.late != 0 {
            return Err(format!(
                "{}: incomplete 1 kHz coverage (period_ns={}, waits={}, skipped={}, late={})",
                self.test_name, t.period_ns, t.waits, t.skipped, t.late
            ));
        }
        if self.min_jitter_ns.is_none_or(|min| min > self.p50_jitter_ns)
            || self.p50_jitter_ns > self.p99_jitter_ns
            || self.p99_jitter_ns > self.max_jitter_ns
            || self.max_jitter_ns >= M1_PERIOD_NS
            || self.max_jitter_ns > t.response_ns
            || t.response_ns > M1_PERIOD_NS
            || self.vetoes > ticks
            || self.stale_fallbacks > ticks - self.vetoes
        {
            return Err(format!(
                "{}: inconsistent timing or response beyond the 1 ms deadline",
                self.test_name
            ));
        }
        Ok(())
    }
}

/// Parse a `m1: rt_ctrl ...` stat line emitted by `user/m1_rt_ctrl`.
pub fn parse_m1_rt_stats(line: &str) -> Option<M1RtStats> {
    let line = line.trim();
    let idx = line.find("m1: rt_ctrl ")?;
    let rest = &line[idx + "m1: rt_ctrl ".len()..];

    let mut ticks = None;
    let mut min_jitter_ns = None;
    let mut p50_jitter_ns = None;
    let mut p99_jitter_ns = None;
    let mut max_jitter_ns = None;
    let mut misses = None;
    let mut vetoes = None;
    let mut stale_fallbacks = None;
    let mut torn = None;

    for part in rest.split_whitespace() {
        let Some((key, val)) = part.split_once('=') else {
            continue;
        };
        let v: u64 = val.parse().ok()?;
        match key {
            "ticks" => ticks = Some(v),
            "min_jitter_ns" => min_jitter_ns = Some(v),
            "p50_jitter_ns" => p50_jitter_ns = Some(v),
            "p99_jitter_ns" => p99_jitter_ns = Some(v),
            "max_jitter_ns" => max_jitter_ns = Some(v),
            "misses" => misses = Some(v),
            "vetoes" => vetoes = Some(v),
            "stale_fallbacks" => stale_fallbacks = Some(v),
            "torn" => torn = Some(v),
            _ => {}
        }
    }

    Some(M1RtStats {
        timing: m1_timing(rest).ok()?,
        ticks: ticks?,
        min_jitter_ns: min_jitter_ns?,
        p50_jitter_ns: p50_jitter_ns?,
        p99_jitter_ns: p99_jitter_ns?,
        max_jitter_ns: max_jitter_ns?,
        misses: misses?,
        vetoes: vetoes?,
        stale_fallbacks: stale_fallbacks?,
        torn: torn?,
    })
}

/// Parse a `m1: ai_inferences=<N>` stat line emitted by `user/m1_ai_worker`.
pub fn parse_m1_ai_inferences(line: &str) -> Option<u64> {
    let line = line.trim();
    let idx = line.find("m1: ai_inferences=")?;
    let rest = &line[idx + "m1: ai_inferences=".len()..];
    let token = rest.split_whitespace().next()?;
    token.parse::<u64>().ok()
}

/// Parse a single-line `m1: jitter_ns p50=... p99=... max=... misses=... vetoes=... stale_fallbacks=... ai_inferences=... torn=...` summary line.
pub fn parse_m1_combined_summary(line: &str) -> Option<M1GateMetrics> {
    let line = line.trim();
    let idx = line.find("m1: jitter_ns ")?;
    let rest = &line[idx + "m1: jitter_ns ".len()..];

    let mut test_name = "m1.coexist".to_string();
    let mut ticks = None;
    let mut min = None;
    let mut p50 = None;
    let mut p99 = None;
    let mut max = None;
    let mut misses = None;
    let mut vetoes = None;
    let mut stale_fallbacks = None;
    let mut ai_inferences = None;
    let mut torn = None;

    for part in rest.split_whitespace() {
        let Some((key, val)) = part.split_once('=') else {
            continue;
        };
        if key == "test" {
            if !val.is_empty() {
                test_name = val.to_string();
            }
            continue;
        }
        let v: u64 = val.parse().ok()?;
        match key {
            "ticks" => ticks = Some(v),
            "min" | "min_jitter_ns" => min = Some(v),
            "p50" | "p50_jitter_ns" => p50 = Some(v),
            "p99" | "p99_jitter_ns" => p99 = Some(v),
            "max" | "max_jitter_ns" => max = Some(v),
            "misses" => misses = Some(v),
            "vetoes" => vetoes = Some(v),
            "stale_fallbacks" => stale_fallbacks = Some(v),
            "ai_inferences" => ai_inferences = Some(v),
            "torn" => torn = Some(v),
            _ => {}
        }
    }

    Some(M1GateMetrics {
        timing: m1_timing(rest).ok()?,
        test_name,
        ticks,
        min_jitter_ns: min,
        p50_jitter_ns: p50?,
        p99_jitter_ns: p99?,
        max_jitter_ns: max?,
        misses: misses?,
        vetoes: vetoes?,
        stale_fallbacks: stale_fallbacks?,
        ai_inferences: ai_inferences?,
        torn: torn?,
    })
}

/// Minimum decoded tokens for the M2 end-to-end gate (>= 1 proves the disk
/// GGUF was loaded, parsed and decoded, not just opened).
pub const M2_MIN_TOKENS: u64 = 1;
/// Minimum reported throughput, in tokens/s x100 (>= 1 means > 0 tok/s).
pub const M2_MIN_TOK_S_X100: u64 = 1;

/// Tier 3A coexistence latency ceilings (`docs/plans/MILESTONE_2.md` M2-7).
/// The native capture document is out of scope for this change; the constants
/// remain here so `m2-check --hw` applies the same budget to a real capture.
pub const M2_HW_MAX_PREFILL_MS: u64 = 5_000;
pub const M2_HW_MAX_DECODE_MS: u64 = 2_000;

/// Structured M2 coexistence metrics from the `m2: ...` marker emitted by
/// `kernel/src/m2_test.rs::m2.gguf_inference_under_rt_load`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct M2GateMetrics {
    pub test_name: String,
    /// Decoded token count (must be >= [`M2_MIN_TOKENS`]).
    pub tokens: u64,
    /// Throughput in tokens/s * 100 (integer, avoids float in the guest).
    pub tok_s_x100: u64,
    pub prefill_ms: u64,
    pub decode_ms: u64,
    /// M1 RT deadline misses observed while the LLM worker was loaded.
    pub rt_misses: u64,
    /// Torn ring/telemetry reads observed during the run.
    pub torn: u64,
    /// `1` when the per-process quota caps were enforced.
    pub quota_ok: u64,
    /// `1` when FPU/XMM/YMM state stayed isolated across preemption.
    pub fpu_ok: u64,
}

impl M2GateMetrics {
    /// Enforce functional M2 gate invariants: valid decode, positive and
    /// reported throughput/latency, zero RT misses and torn reads, and both
    /// quota and FPU isolation checks passing.
    pub fn check_thresholds(&self) -> Result<(), String> {
        let name = &self.test_name;
        if self.tokens < M2_MIN_TOKENS {
            return Err(format!(
                "{name}: tokens={} (expected >= {M2_MIN_TOKENS})",
                self.tokens
            ));
        }
        if self.tok_s_x100 < M2_MIN_TOK_S_X100 {
            return Err(format!(
                "{name}: tok_s_x100={} (expected >= {M2_MIN_TOK_S_X100})",
                self.tok_s_x100
            ));
        }
        if self.prefill_ms == 0 || self.decode_ms == 0 {
            return Err(format!(
                "{name}: latency not reported (prefill_ms={}, decode_ms={})",
                self.prefill_ms, self.decode_ms
            ));
        }
        if self.rt_misses != 0 {
            return Err(format!("{name}: rt_misses={} (expected 0)", self.rt_misses));
        }
        if self.torn != 0 {
            return Err(format!("{name}: torn={} (expected 0)", self.torn));
        }
        if self.quota_ok != 1 {
            return Err(format!("{name}: quota_ok={} (expected 1)", self.quota_ok));
        }
        if self.fpu_ok != 1 {
            return Err(format!("{name}: fpu_ok={} (expected 1)", self.fpu_ok));
        }
        Ok(())
    }

    /// Apply Tier 3A latency ceilings on top of the functional gate.
    pub fn check_hw_thresholds(
        &self,
        max_prefill_ms: u64,
        max_decode_ms: u64,
    ) -> Result<(), String> {
        self.check_thresholds()?;
        if self.prefill_ms > max_prefill_ms {
            return Err(format!(
                "{}: prefill_ms={} exceeds Tier 3A budget {max_prefill_ms} ms",
                self.test_name, self.prefill_ms
            ));
        }
        if self.decode_ms > max_decode_ms {
            return Err(format!(
                "{}: decode_ms={} exceeds Tier 3A budget {max_decode_ms} ms",
                self.test_name, self.decode_ms
            ));
        }
        Ok(())
    }
}

/// Parse the single-line M2 marker:
/// `m2: tokens=... tok_s_x100=... prefill_ms=... decode_ms=... rt_misses=... torn=... quota_ok=... fpu_ok=...`.
///
/// Every key is required; a partial line is rejected rather than silently
/// defaulting a gate field to zero.
pub fn parse_m2_summary(line: &str) -> Option<M2GateMetrics> {
    let line = line.trim();
    let idx = line.find("m2: tokens=")?;
    let rest = &line[idx + "m2: ".len()..];

    let mut test_name = "m2.gguf_inference_under_rt_load".to_string();
    let mut tokens = None;
    let mut tok_s_x100 = None;
    let mut prefill_ms = None;
    let mut decode_ms = None;
    let mut rt_misses = None;
    let mut torn = None;
    let mut quota_ok = None;
    let mut fpu_ok = None;

    for part in rest.split_whitespace() {
        let Some((key, val)) = part.split_once('=') else {
            continue;
        };
        if key == "test" {
            if !val.is_empty() {
                test_name = val.to_string();
            }
            continue;
        }
        let v: u64 = val.parse().ok()?;
        match key {
            "tokens" => tokens = Some(v),
            "tok_s_x100" => tok_s_x100 = Some(v),
            "prefill_ms" => prefill_ms = Some(v),
            "decode_ms" => decode_ms = Some(v),
            "rt_misses" => rt_misses = Some(v),
            "torn" => torn = Some(v),
            "quota_ok" => quota_ok = Some(v),
            "fpu_ok" => fpu_ok = Some(v),
            _ => {}
        }
    }

    Some(M2GateMetrics {
        test_name,
        tokens: tokens?,
        tok_s_x100: tok_s_x100?,
        prefill_ms: prefill_ms?,
        decode_ms: decode_ms?,
        rt_misses: rt_misses?,
        torn: torn?,
        quota_ok: quota_ok?,
        fpu_ok: fpu_ok?,
    })
}

// ---------------------------------------------------------------------------
// Milestone 3 gate (`m3:` markers)
// ---------------------------------------------------------------------------

/// Minimum decoded tokens for a real `Q4_K_M` volume (M3-5). The 4-token
/// micro-fixture is coexistence evidence, not real-model evidence.
pub const M3_MIN_REAL_TOKENS: u64 = 32;
/// Tier 3A real-model throughput floor: 1.5 tok/s, stored x100.
pub const M3_MIN_REAL_TOK_S_X100: u64 = 150;
/// Tier 3A `SYS_WAKE` no-waiter mean ceiling: 3.5 us.
pub const M3_MAX_WAKE_MEAN_NS: u64 = 3_500;
/// Tier 3A `SCHED_LOCK` p50 and outlier ceilings.
pub const M3_MAX_LOCK_P50_NS: u64 = 3_000;
pub const M3_MAX_LOCK_OUTLIER_NS: u64 = 10_000;
/// Tier 3A RT wake-to-publish jitter ceilings (the same budgets as M1).
pub const M3_HW_MAX_RT_P99_NS: u64 = 200_000;
pub const M3_HW_MAX_RT_MAX_NS: u64 = 500_000;
/// Minimum kill/restart cycles and hardware soak length.
pub const M3_MIN_RESTART_CYCLES: u64 = 10;
pub const M3_MIN_SOAK_MINUTES: u64 = 10;

/// The guest tests the M3 gate requires before it may print PASS. They are
/// named in `docs/plans/MILESTONE_3.md` §4 (M3-3, M3-4, M3-5, M3-6). The
/// harness lands first, so an absent test is SKIP — never PASS.
pub const M3_REQUIRED_TESTS: &[&str] = &[
    "m3.budget_cap_prevents_ai_starvation",
    "m3.service_restart_revokes_stale_grants",
    "m3.real_gguf_stream_and_checksum",
    "m3.live_context_changes_tokens",
];

/// Capture identity is part of the evidence, never inferred from fast timings.
/// A profile line is a declaration, not authentication of a machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum M3Profile {
    Virtual,
    Hardware,
}

/// Parse the M3 envelope independently of filtering or suite totals. Old logs
/// remain useful for diagnostics. Only a declared, coherent profile can pass.
pub fn m3_envelope(text: &str) -> Result<Option<M3Profile>, String> {
    let mut profile = None;
    let mut started = false;
    let mut ready = false;
    let mut ended = false;
    let mut owner: Option<String> = None;
    let mut saw_diagnostic = false;
    let mut in_m2 = false;
    let mut saw_kv = false;
    for raw in text.lines() {
        let line = raw.trim();
        if line == "Boot shell ready." || line.ends_with("Type 'help' at the aios> prompt. Boot shell ready.") {
            if ready || started || ended {
                return Err("repeated or misordered M3 boot".into());
            }
            ready = true;
        }
        if line.contains("[M3:PROFILE") {
            if !ready || started || ended || profile.is_some() {
                return Err("repeated or misordered M3 profile".into());
            }
            profile = Some(match line {
                "[M3:PROFILE] v=1 target=virtual" => M3Profile::Virtual,
                "[M3:PROFILE] v=1 target=hardware" => M3Profile::Hardware,
                _ => return Err("unsupported M3 profile".into()),
            });
            continue;
        }
        if suite_complete_marker(line) {
            if owner.is_some() || ended {
                return Err("M3 suite footer inside an open test or duplicate footer".into());
            }
            let totals = line.strip_prefix("[TEST:SUITE_COMPLETE] ")
                .ok_or("invalid M3 suite footer")?;
            let mut keys = std::collections::HashSet::new();
            for field in totals.split_ascii_whitespace() {
                let (key, value) = field.split_once('=').ok_or("invalid M3 suite field")?;
                if !matches!(key, "passed" | "failed" | "skipped")
                    || value.is_empty()
                    || !value.bytes().all(|b| b.is_ascii_digit())
                    || value.parse::<usize>().is_err()
                    || !keys.insert(key)
                {
                    return Err("invalid or repeated M3 suite total".into());
                }
            }
            ended = true;
            continue;
        }
        if line == "[TEST:BEGIN] m2.gguf_inference_under_rt_load" {
            in_m2 = true;
        } else if line.starts_with("[TEST:") {
            in_m2 = false;
        }
        // The M2 producer prints this auxiliary observation *before* the
        // m3.kv_three_zone outcome. It never supplies a mandatory metric.
        if in_m2 && owner.is_none() && !started {
            if let Some(rest) = line.strip_prefix("m3: test=m3.kv_three_zone ") {
                let mut tokens = rest.split_ascii_whitespace();
                let mut values = [0u64; 8];
                for (i, expected) in ["hot", "warm", "cold", "promotions", "evictions",
                    "tokens", "baseline_tokens", "equal"].iter().enumerate() {
                    let (key, word) = tokens.next().and_then(|t| t.split_once('='))
                        .ok_or("short three-zone diagnostic")?;
                    if key != *expected || !word.bytes().all(|b| b.is_ascii_digit()) {
                        return Err("malformed three-zone diagnostic".into());
                    }
                    values[i] = word.parse().map_err(|_| "invalid three-zone count")?;
                }
                if saw_kv || tokens.next().is_some() || values[3] == 0 || values[4] == 0
                    || values[5] == 0 || values[5] != values[6] || values[7] != 1
                {
                    return Err("duplicate or contradictory three-zone diagnostic".into());
                }
                saw_kv = true;
                continue;
            }
        }
        if let Some(marker) = parse_test_marker(line) {
            if ended || line.matches("[TEST:").count() != 1 || line.contains("m3:") {
                return Err("combined or post-footer test marker".into());
            }
            match marker {
                TestMarker::Begin { name } => {
                    if owner.is_some() {
                        return Err("nested test inside M3 case".into());
                    }
                    if name.starts_with("m3.") || matches!(name.as_str(), "syscall.wake_no_waiter" | "sched_lock_stats") {
                        if !ready || name.split_whitespace().count() != 1 {
                            return Err("invalid or unbooted M3 case".into());
                        }
                        if name != "m3.kv_three_zone" {
                            started = true;
                        }
                        saw_diagnostic = false;
                        owner = Some(name);
                    }
                }
                TestMarker::Pass { name, details } => {
                    if M3_REQUIRED_TESTS.contains(&name.as_str()) && details.is_some() {
                        return Err(format!("{name}: noncanonical PASS"));
                    }
                    if let Some(active) = owner.take() {
                        if name != active {
                            return Err(format!("M3 window {active} crossed by {name}"));
                        }
                    }
                }
                TestMarker::Fail { name, .. } | TestMarker::Skipped { name, .. } => {
                    if owner.is_some() && owner.as_deref() != Some(name.as_str()) {
                        return Err(format!("{name}: outcome crossed M3 window"));
                    }
                    owner = None;
                }
            }
            continue;
        }
        if line.contains("[TEST:") && (line.contains("m3.") || owner.is_some()) {
            return Err("unrecognized M3 test marker".into());
        }
        if !line.contains("m3:") {
            continue;
        }
        let name = owner.as_deref().ok_or("M3 stats outside a test window")?;
        // Two producer diagnostics have no gate fields. They cannot supply
        // evidence or obscure a second, malformed summary.
        let diag = match name {
            "m3.real_gguf_stream_and_checksum" => line.strip_prefix("m3: real diag "),
            "m3.live_context_changes_tokens" => line.strip_prefix("m3: live diag "),
            _ => None,
        };
        if let Some(fields) = diag {
            if saw_diagnostic {
                return Err("duplicate M3 diagnostic".into());
            }
            saw_diagnostic = true;
            let expected: &[&str] = if name == "m3.real_gguf_stream_and_checksum" {
                &["worker_rc"]
            } else {
                &["worker_rc", "serve2_rc", "rt_rc", "ai_rc", "turns", "delta_fw"]
            };
            let mut fields = fields.split_ascii_whitespace();
            for key in expected {
                let (k, val) = fields.next().and_then(|s| s.split_once('=')).ok_or("malformed M3 diagnostic")?;
                let n = val.parse::<u64>().map_err(|_| "invalid M3 diagnostic")?;
                let clean = match k {
                    "turns" => n == 2,
                    "delta_fw" => n >= 2,
                    _ => n == 0,
                };
                if k != *key || !clean {
                    return Err("contradictory M3 diagnostic".into());
                }
            }
            if fields.next().is_some() {
                return Err("extra field in M3 diagnostic".into());
            }
            continue;
        }
        let metrics = parse_m3_summary(line).ok_or_else(|| format!("{name}: malformed M3 marker"))?;
        if line.split_whitespace().any(|s| s.starts_with("test=")) && metrics.test_name != name {
            return Err(format!("{name}: M3 test label mismatch"));
        }
        if name == "m3.service_restart_revokes_stale_grants" {
            for field in line.split_ascii_whitespace().skip(1) {
                let (k, v) = field.split_once('=').ok_or("invalid restart proof")?;
                let matches = match k {
                    "mapping_gone" | "no_more_restarts" => v == "1",
                    "restart_count" | "restart_cap" => v.parse::<u64>().ok() == metrics.cycles,
                    _ => true,
                };
                if !matches {
                    return Err("contradictory M3 restart proof".into());
                }
            }
        }
        if (metrics.wake_mean_ns.is_some() && name != "syscall.wake_no_waiter")
            || ((metrics.lock_max_ns.is_some() || metrics.lock_p50_ns.is_some()) && name != "sched_lock_stats")
            || (metrics.soak_minutes.is_some() && name != "m3.soak")
        {
            return Err(format!("{name}: M3 evidence belongs to another case"));
        }
    }
    if owner.is_some() {
        return Err("unfinished M3 case".into());
    }
    Ok(profile)
}

/// Structured M3 metrics from one `m3: ...` marker.
///
/// Every field is optional because the marker is shared by several tests: a
/// test reports only what it measured. [`Self::missing_required_fields`] pins
/// the evidence the four required tests must carry, and [`Self::check_thresholds`]
/// rejects a present field that contradicts its invariant. Absent evidence is
/// never defaulted to zero.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct M3GateMetrics {
    pub test_name: String,
    /// `SYS_WAKE` no-waiter mean cost (M3-1).
    pub wake_mean_ns: Option<u64>,
    /// RT wake-to-publish p99 / max jitter, when the capture reports them
    /// beside the wake cost instead of in the `m1:` telemetry.
    pub rt_p99_ns: Option<u64>,
    pub rt_max_ns: Option<u64>,
    /// RT deadline misses observed under the M3 workload.
    pub rt_misses: Option<u64>,
    /// `SCHED_LOCK` syscall p50 and worst outlier (M3-2).
    pub lock_p50_ns: Option<u64>,
    pub lock_max_ns: Option<u64>,
    /// Budget+period enforcement (M3-3): the runaway worker was capped at
    /// least once while a Normal service kept making progress.
    pub budget_cap_hits: Option<u64>,
    pub normal_progress: Option<u64>,
    /// Supervisor lifecycle (M3-4): kill/restart cycles, stale-handle accepts
    /// and leaked pages/regions/handles/files after the last cycle.
    pub cycles: Option<u64>,
    pub stale_accepts: Option<u64>,
    pub leaks: Option<u64>,
    /// Real-model volume (M3-5): decoded tokens, throughput x100, checksum
    /// match, SHM-window overruns and NaN/corrupt logits.
    pub tokens: Option<u64>,
    pub tok_s_x100: Option<u64>,
    pub checksum_ok: Option<u64>,
    pub shm_overrun: Option<u64>,
    pub nan_corrupt: Option<u64>,
    pub quota_ok: Option<u64>,
    /// Live 3-zone context (M3-6): discovery IPC per turn, whether one delta
    /// changed the generated tokens, zone-1 re-prefills, torn reads.
    pub discovery_ipc: Option<u64>,
    pub tokens_changed: Option<u64>,
    pub zone1_reprefill: Option<u64>,
    pub torn: Option<u64>,
    pub fpu_ok: Option<u64>,
    /// Minutes of continuous soak the guest actually completed.
    pub soak_minutes: Option<u64>,
}

impl M3GateMetrics {
    fn zero(&self, field: &str, value: Option<u64>) -> Result<(), String> {
        if let Some(v) = value {
            if v != 0 {
                return Err(format!("{}: {field}={v} (expected 0)", self.test_name));
            }
        }
        Ok(())
    }

    fn one(&self, field: &str, value: Option<u64>) -> Result<(), String> {
        if let Some(v) = value {
            if v != 1 {
                return Err(format!("{}: {field}={v} (expected 1)", self.test_name));
            }
        }
        Ok(())
    }

    fn at_least(&self, field: &str, value: Option<u64>, min: u64) -> Result<(), String> {
        if let Some(v) = value {
            if v < min {
                return Err(format!(
                    "{}: {field}={v} (expected >= {min})",
                    self.test_name
                ));
            }
        }
        Ok(())
    }

    /// The fields a required test's marker must carry. An auxiliary record
    /// (bench, soak) has no required set; the hardware gate asks for its own
    /// fields in [`crate::runner::evaluate_m3_gate`].
    pub fn missing_required_fields(&self) -> Vec<&'static str> {
        let mut missing = Vec::new();
        let mut require = |field: &'static str, present: bool| {
            if !present {
                missing.push(field);
            }
        };
        match self.test_name.as_str() {
            "m3.budget_cap_prevents_ai_starvation" => {
                require("budget_cap_hits", self.budget_cap_hits.is_some());
                require("normal_progress", self.normal_progress.is_some());
                require("rt_misses", self.rt_misses.is_some());
            }
            "m3.service_restart_revokes_stale_grants" => {
                require("cycles", self.cycles.is_some());
                require("stale_accepts", self.stale_accepts.is_some());
                require("leaks", self.leaks.is_some());
                require("rt_misses", self.rt_misses.is_some());
            }
            "m3.real_gguf_stream_and_checksum" => {
                require("tokens", self.tokens.is_some());
                require("tok_s_x100", self.tok_s_x100.is_some());
                require("checksum_ok", self.checksum_ok.is_some());
                require("quota_ok", self.quota_ok.is_some());
                require("shm_overrun", self.shm_overrun.is_some());
                require("nan_corrupt", self.nan_corrupt.is_some());
            }
            "m3.live_context_changes_tokens" => {
                require("discovery_ipc", self.discovery_ipc.is_some());
                require("tokens_changed", self.tokens_changed.is_some());
                require("zone1_reprefill", self.zone1_reprefill.is_some());
                require("torn", self.torn.is_some());
                require("rt_misses", self.rt_misses.is_some());
            }
            _ => {}
        }
        missing
    }

    /// Functional M3 invariants, applied to every record that reports them.
    /// These are the `0 failures / 0 leaks / 0 torn` half of the gate; the
    /// hardware latency/throughput budgets live in [`Self::check_hw_thresholds`].
    pub fn check_thresholds(&self) -> Result<(), String> {
        self.zero("rt_misses", self.rt_misses)?;
        self.zero("torn", self.torn)?;
        self.zero("stale_accepts", self.stale_accepts)?;
        self.zero("leaks", self.leaks)?;
        self.zero("shm_overrun", self.shm_overrun)?;
        self.zero("nan_corrupt", self.nan_corrupt)?;
        self.zero("discovery_ipc", self.discovery_ipc)?;
        self.zero("zone1_reprefill", self.zone1_reprefill)?;
        self.one("checksum_ok", self.checksum_ok)?;
        self.one("quota_ok", self.quota_ok)?;
        self.one("fpu_ok", self.fpu_ok)?;
        match self.test_name.as_str() {
            "m3.budget_cap_prevents_ai_starvation" => {
                self.at_least("budget_cap_hits", self.budget_cap_hits, 1)?;
                self.at_least("normal_progress", self.normal_progress, 1)?;
            }
            "m3.service_restart_revokes_stale_grants" => {
                self.at_least("cycles", self.cycles, M3_MIN_RESTART_CYCLES)?;
            }
            "m3.real_gguf_stream_and_checksum" => {
                self.at_least("tokens", self.tokens, M3_MIN_REAL_TOKENS)?;
            }
            "m3.live_context_changes_tokens" => {
                self.one("tokens_changed", self.tokens_changed)?;
            }
            _ => {}
        }
        Ok(())
    }

    /// Tier 3A hardware budgets from `MILESTONE_3.md` §3A, applied on top of
    /// the functional invariants. Called only with `m3-check --hw`; QEMU/TCG
    /// numbers are regression signals and must never be graded here.
    pub fn check_hw_thresholds(&self) -> Result<(), String> {
        self.check_thresholds()?;
        if let Some(v) = self.wake_mean_ns {
            if v > M3_MAX_WAKE_MEAN_NS {
                return Err(format!(
                    "{}: wake_mean_ns={v} exceeds Tier 3A budget {M3_MAX_WAKE_MEAN_NS} ns",
                    self.test_name
                ));
            }
        }
        if let Some(v) = self.rt_p99_ns {
            if v > M3_HW_MAX_RT_P99_NS {
                return Err(format!(
                    "{}: rt_p99_ns={v} exceeds Tier 3A budget {M3_HW_MAX_RT_P99_NS} ns",
                    self.test_name
                ));
            }
        }
        if let Some(v) = self.rt_max_ns {
            if v > M3_HW_MAX_RT_MAX_NS {
                return Err(format!(
                    "{}: rt_max_ns={v} exceeds Tier 3A budget {M3_HW_MAX_RT_MAX_NS} ns",
                    self.test_name
                ));
            }
        }
        if let Some(v) = self.lock_p50_ns {
            if v > M3_MAX_LOCK_P50_NS {
                return Err(format!(
                    "{}: lock_p50_ns={v} exceeds Tier 3A budget {M3_MAX_LOCK_P50_NS} ns",
                    self.test_name
                ));
            }
        }
        if let Some(v) = self.lock_max_ns {
            if v > M3_MAX_LOCK_OUTLIER_NS {
                return Err(format!(
                    "{}: lock_max_ns={v} exceeds Tier 3A outlier budget {M3_MAX_LOCK_OUTLIER_NS} ns",
                    self.test_name
                ));
            }
        }
        if let Some(v) = self.tok_s_x100 {
            if v < M3_MIN_REAL_TOK_S_X100 {
                return Err(format!(
                    "{}: tok_s_x100={v} below Tier 3A floor {M3_MIN_REAL_TOK_S_X100}",
                    self.test_name
                ));
            }
        }
        if let Some(v) = self.soak_minutes {
            if v < M3_MIN_SOAK_MINUTES {
                return Err(format!(
                    "{}: soak_minutes={v} below Tier 3A minimum {M3_MIN_SOAK_MINUTES}",
                    self.test_name
                ));
            }
        }
        Ok(())
    }

    /// `key=value` rendering of the fields the record actually carried.
    pub fn describe(&self) -> String {
        let fields: [(&str, Option<u64>); 23] = [
            ("wake_mean_ns", self.wake_mean_ns),
            ("rt_p99_ns", self.rt_p99_ns),
            ("rt_max_ns", self.rt_max_ns),
            ("rt_misses", self.rt_misses),
            ("lock_p50_ns", self.lock_p50_ns),
            ("lock_max_ns", self.lock_max_ns),
            ("budget_cap_hits", self.budget_cap_hits),
            ("normal_progress", self.normal_progress),
            ("cycles", self.cycles),
            ("stale_accepts", self.stale_accepts),
            ("leaks", self.leaks),
            ("tokens", self.tokens),
            ("tok_s_x100", self.tok_s_x100),
            ("checksum_ok", self.checksum_ok),
            ("shm_overrun", self.shm_overrun),
            ("nan_corrupt", self.nan_corrupt),
            ("quota_ok", self.quota_ok),
            ("fpu_ok", self.fpu_ok),
            ("discovery_ipc", self.discovery_ipc),
            ("tokens_changed", self.tokens_changed),
            ("zone1_reprefill", self.zone1_reprefill),
            ("torn", self.torn),
            ("soak_minutes", self.soak_minutes),
        ];
        fields
            .iter()
            .filter_map(|(key, value)| value.map(|v| format!("{key}={v}")))
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// Parse one `m3: key=value ...` marker.
///
/// Every value is an unsigned integer except `test=`. Unknown keys are
/// ignored so a later M3 card can add diagnostics without breaking this
/// parser, but a line that carries no known metric is rejected. A truncated
/// marker is never defaulted: the absent field stays `None`.
pub fn parse_m3_summary(line: &str) -> Option<M3GateMetrics> {
    let line = line.trim();
    let rest = line.strip_prefix("m3: ")?;
    let mut keys = std::collections::HashSet::new();

    let mut metrics = M3GateMetrics {
        test_name: "m3.unknown".to_string(),
        ..Default::default()
    };
    let mut saw_known = false;

    for part in rest.split_whitespace() {
        let (key, val) = part.split_once('=')?;
        if key.is_empty() || val.is_empty() || !keys.insert(key)
            || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            return None;
        }
        if key == "test" {
            metrics.test_name = val.to_string();
            continue;
        }
        let value = || val.bytes().all(|b| b.is_ascii_digit()).then(|| val.parse::<u64>().ok()).flatten();
        match key {
            "wake_mean_ns" => metrics.wake_mean_ns = value(),
            "rt_p99_ns" => metrics.rt_p99_ns = value(),
            "rt_max_ns" => metrics.rt_max_ns = value(),
            "rt_misses" => metrics.rt_misses = value(),
            "lock_p50_ns" => metrics.lock_p50_ns = value(),
            "lock_max_ns" => metrics.lock_max_ns = value(),
            "budget_cap_hits" => metrics.budget_cap_hits = value(),
            "normal_progress" => metrics.normal_progress = value(),
            "cycles" => metrics.cycles = value(),
            "stale_accepts" => metrics.stale_accepts = value(),
            "leaks" => metrics.leaks = value(),
            "tokens" => metrics.tokens = value(),
            "tok_s_x100" => metrics.tok_s_x100 = value(),
            "checksum_ok" => metrics.checksum_ok = value(),
            "shm_overrun" => metrics.shm_overrun = value(),
            "nan_corrupt" => metrics.nan_corrupt = value(),
            "quota_ok" => metrics.quota_ok = value(),
            "fpu_ok" => metrics.fpu_ok = value(),
            "discovery_ipc" => metrics.discovery_ipc = value(),
            "tokens_changed" => metrics.tokens_changed = value(),
            "zone1_reprefill" => metrics.zone1_reprefill = value(),
            "torn" => metrics.torn = value(),
            "soak_minutes" => metrics.soak_minutes = value(),
            _ => continue,
        }
        // A recognized key with an unparseable value invalidates the marker
        // instead of silently leaving the gate field absent.
        if value().is_none() {
            return None;
        }
        saw_known = true;
    }

    if saw_known {
        Some(metrics)
    } else {
        None
    }
}

/// Integration contract constants.
///
/// These define the exact strings that Agents 1 and 2 must emit
/// for their features to be considered tested.
#[allow(dead_code)]
pub mod contracts {
    // Agent 1: Ring 3 / syscalls
    pub const TEST_RING3_ENTRY: &str = "ring3_entry";
    pub const TEST_SYSCALL: &str = "syscall";
    pub const TEST_FAULT_INJECTION: &str = "fault_injection";

    // Agent 2: SMP
    pub const TEST_SMP: &str = "smp";
    pub const TEST_APIC: &str = "apic";

    // Memory tests
    pub const TEST_MEMORY_ALLOC: &str = "memory_alloc";
    pub const TEST_MEMORY_MAP: &str = "memory_map";
    pub const TEST_ADDRESS_SPACE: &str = "address_space";

    // Boot test
    pub const TEST_BOOT: &str = "boot";
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_begin() {
        let marker = parse_test_marker("[TEST:BEGIN] ring3_entry").unwrap();
        match marker {
            TestMarker::Begin { name } => assert_eq!(name, "ring3_entry"),
            _ => panic!("expected Begin"),
        }
    }

    #[test]
    fn test_parse_pass() {
        let marker = parse_test_marker("[TEST:PASS] smp cpus=4").unwrap();
        match marker {
            TestMarker::Pass { name, details } => {
                assert_eq!(name, "smp");
                assert_eq!(details.unwrap(), "cpus=4");
            }
            _ => panic!("expected Pass"),
        }
    }

    #[test]
    fn test_parse_fail() {
        let marker = parse_test_marker("[TEST:FAIL] ring3 reason=\"wrong CPL\"").unwrap();
        match marker {
            TestMarker::Fail { name, reason } => {
                assert_eq!(name, "ring3");
                assert_eq!(reason, "wrong CPL");
            }
            _ => panic!("expected Fail"),
        }
    }

    #[test]
    fn test_fatal_detection() {
        assert!(fatal_kernel_line("KERNEL PANIC: something bad"));
        assert!(fatal_kernel_line("TRIPLE FAULT detected"));
        assert!(!fatal_kernel_line("normal log message"));
    }

    #[test]
    fn test_fatal_detection_covers_every_listed_pattern() {
        for line in [
            "KERNEL PANIC: boom",
            "DOUBLE FAULT at 0x0",
            "TRIPLE FAULT",
            "GENERAL PROTECTION FAULT",
            "unexpected reboot",
            "[BLK:FAIL] dev1: read-only device ACCEPTED a write",
            "[FS:FAIL] dev2: fixture device must be attached read-only",
            "[FS:FAIL] dev2: LBA0 read failed",
            "[FS:FAIL] dev2: fixture (read-only) ACCEPTED a write",
        ] {
            assert!(fatal_kernel_line(line), "not fatal: {line}");
        }
        // A near miss must not be treated as fatal: "reboot" alone is normal,
        // and the FS gate's *passing* diagnostics must stay non-fatal.
        assert!(!fatal_kernel_line("reboot requested"));
        assert!(!fatal_kernel_line(
            "[BLK] dev1: write lba=0 (valid, in bounds) REFUSED ReadOnly"
        ));
        assert!(!fatal_kernel_line(
            "[FS] dev2: fixture marker ok at LBA0 (bytes 90..98)"
        ));
        assert!(!fatal_kernel_line(""));
    }

    // --------------------------------------------------------- marker parsing

    /// A marker tag must be followed by a space; anything else is plain output.
    #[test]
    fn test_parse_marker_requires_a_space_after_the_tag() {
        assert!(parse_test_marker("[TEST:PASS]boot").is_none());
        assert!(parse_test_marker("[TEST:BEGIN]").is_none());
        assert!(parse_test_marker("[TEST:PASS] ").is_none());
        assert!(parse_test_marker("[TEST:FAIL]").is_none());
    }

    #[test]
    fn test_parse_skip() {
        match parse_test_marker("[TEST:SKIP] smp reason=\"single scheduling cpu\"").unwrap() {
            TestMarker::Skipped { name, reason } => {
                assert_eq!(name, "smp");
                assert_eq!(reason, "single scheduling cpu");
            }
            _ => panic!("expected Skipped"),
        }
    }

    #[test]
    fn test_parse_skip_without_reason() {
        match parse_test_marker("[TEST:SKIP] virtio").unwrap() {
            TestMarker::Skipped { name, reason } => {
                assert_eq!(name, "virtio");
                assert_eq!(reason, "required device or profile not present");
            }
            _ => panic!("expected Skipped"),
        }
    }

    /// Markers the protocol does not define must be ignored, not guessed at.
    #[test]
    fn test_unknown_markers_are_ignored() {
        assert!(parse_test_marker("[TEST] boot").is_none());
        assert!(parse_test_marker("TEST:PASS boot").is_none());
        assert!(parse_test_marker("").is_none());
        assert!(parse_test_marker("random kernel output").is_none());
        assert!(parse_test_marker("[TEST:PASS] boot [extra]").is_some());
    }

    /// Serial output is noisy: leading/trailing blanks and a CR from a CRLF
    /// line ending must never end up inside a test name.
    #[test]
    fn test_parse_marker_tolerates_surrounding_whitespace() {
        match parse_test_marker("   [TEST:PASS] boot   ").unwrap() {
            TestMarker::Pass { name, details } => {
                assert_eq!(name, "boot");
                assert_eq!(details, None);
            }
            _ => panic!("expected Pass"),
        }
        match parse_test_marker("[TEST:PASS] boot\r").unwrap() {
            TestMarker::Pass { name, .. } => assert_eq!(name, "boot"),
            _ => panic!("expected Pass"),
        }
        match parse_test_marker("[TEST:BEGIN]   ring3_entry  ").unwrap() {
            TestMarker::Begin { name } => assert_eq!(name, "ring3_entry"),
            _ => panic!("expected Begin"),
        }
    }

    #[test]
    fn test_parse_pass_without_details() {
        match parse_test_marker("[TEST:PASS] boot").unwrap() {
            TestMarker::Pass { name, details } => {
                assert_eq!(name, "boot");
                assert_eq!(details, None);
            }
            _ => panic!("expected Pass"),
        }
    }

    /// A FAIL without a `reason=` attribute still names the test.
    #[test]
    fn test_parse_fail_without_reason() {
        match parse_test_marker("[TEST:FAIL] smp").unwrap() {
            TestMarker::Fail { name, reason } => {
                assert_eq!(name, "smp");
                assert_eq!(reason, "kernel reported failure");
            }
            _ => panic!("expected Fail"),
        }
    }

    /// An unquoted reason is taken verbatim rather than dropped.
    #[test]
    fn test_parse_fail_with_unquoted_reason() {
        match parse_test_marker("[TEST:FAIL] smp reason=timeout").unwrap() {
            TestMarker::Fail { name, reason } => {
                assert_eq!(name, "smp");
                assert_eq!(reason, "timeout");
            }
            _ => panic!("expected Fail"),
        }
    }

    /// A reason containing spaces survives parsing.
    #[test]
    fn test_parse_fail_with_quoted_multiword_reason() {
        match parse_test_marker("[TEST:FAIL] ring3 reason=\"wrong CPL after return\"").unwrap() {
            TestMarker::Fail { name, reason } => {
                assert_eq!(name, "ring3");
                assert_eq!(reason, "wrong CPL after return");
            }
            _ => panic!("expected Fail"),
        }
    }

    // ------------------------------------------------------------ boot marker

    #[test]
    fn test_boot_marker_variants() {
        for line in [
            "BOOT_OK",
            "Hardware discovery complete.",
            "Type 'help' at the aios> prompt.",
            "Boot shell ready",
            "[SHELL] Type 'help'",
        ] {
            assert!(boot_success_marker(line), "not a boot marker: {line}");
        }
        // A test named `boot` must not be mistaken for a boot marker.
        assert!(!boot_success_marker("[TEST:PASS] boot"));
        assert!(!boot_success_marker("Booting..."));
    }

    // ------------------------------------------------------ firmware stall

    #[test]
    fn test_firmware_stall_is_detected() {
        // The exact signature captured from two concurrent TCG + OVMF runs.
        for line in [
            "BdsDxe: No bootable option or device was found.\r",
            "BdsDxe: Press any key to enter the Boot Manager Menu.\r",
        ] {
            assert!(firmware_stall_line(line), "not a stall line: {line}");
        }
    }

    /// Regression: a healthy q35 boot fails Boot0002 and *then* loads the
    /// disk from Boot0003. Only the "nothing bootable" lines are a stall —
    /// matching the failed-load line marked a 16/16 green run as stalled.
    #[test]
    fn test_a_healthy_q35_boot_is_not_a_firmware_stall() {
        for line in [
            "BdsDxe: failed to load Boot0002 \"UEFI Misc Device\" from PciRoot(0x0)/Pci(0x3,0x0): Not Found",
            "BdsDxe: loading Boot0003 \"UEFI QEMU HARDDISK QM00001 \" from PciRoot(0x0)/Pci(0x1F,0x2)/Sata(0x0,0xFFFF,0x0)",
            "BdsDxe: starting Boot0003 \"UEFI QEMU HARDDISK QM00001 \" from PciRoot(0x0)/Pci(0x1F,0x2)/Sata(0x0,0xFFFF,0x0)",
        ] {
            assert!(!firmware_stall_line(line), "false stall: {line}");
        }
    }

    /// And the healthy `pc` (IDE) boot, where the disk *is* Boot0002.
    #[test]
    fn test_a_healthy_ide_boot_is_not_a_firmware_stall() {
        assert!(!firmware_stall_line(
            "BdsDxe: loading Boot0002 \"UEFI QEMU HARDDISK\" from PciRoot(0x0)/Pci(0x1,0x1)/Ata(Primary,Master)"
        ));
        assert!(!firmware_stall_line("Hardware discovery complete."));
        assert!(!firmware_stall_line("[TEST:PASS] boot"));
    }

    /// A whole healthy boot log must not contain a stall line.
    #[test]
    fn test_a_whole_healthy_log_is_not_stalled() {
        const HEALTHY: &str = "\
BdsDxe: failed to load Boot0002 \"UEFI Misc Device\" from PciRoot(0x0)/Pci(0x3,0x0): Not Found
BdsDxe: loading Boot0003 \"UEFI QEMU HARDDISK QM00001 \" from PciRoot(0x0)/Pci(0x1F,0x2)/Sata(0x0,0xFFFF,0x0)
BdsDxe: starting Boot0003 \"UEFI QEMU HARDDISK QM00001 \" from PciRoot(0x0)/Pci(0x1F,0x2)/Sata(0x0,0xFFFF,0x0)
Hardware discovery complete.
Boot shell ready.
[TEST:BEGIN] boot
[TEST:PASS] boot
[TEST:SUITE_COMPLETE] passed=1 failed=0
";
        assert!(!HEALTHY.lines().any(firmware_stall_line));
    }

    #[test]
    fn test_firmware_stall_hint_names_the_lock() {
        assert!(FIRMWARE_STALL_HINT.contains("/tmp/aios-qemu-lock"));
        assert!(FIRMWARE_STALL_HINT.contains("OVMF_DIR"));
    }

    // --------------------------------------------------------- suite complete

    /// Totals may be emitted in either order and with extra fields.
    #[test]
    fn test_parse_suite_complete_totals_in_any_order() {
        let info = parse_suite_complete("[TEST:SUITE_COMPLETE] failed=3 passed=10").unwrap();
        assert_eq!(info.passed, 10);
        assert_eq!(info.failed, 3);

        let info =
            parse_suite_complete("[TEST:SUITE_COMPLETE] passed=16 failed=0 skipped=1").unwrap();
        assert_eq!((info.passed, info.failed), (16, 0));
    }

    #[test]
    fn test_suite_complete_marker() {
        assert!(suite_complete_marker(
            "[TEST:SUITE_COMPLETE] passed=13 failed=0"
        ));
        assert!(suite_complete_marker(
            "[TEST:SUITE_COMPLETE] passed=10 failed=3"
        ));
        assert!(!suite_complete_marker("[TEST:PASS] boot"));
        assert!(!suite_complete_marker("normal log message"));
    }

    #[test]
    fn test_parse_suite_complete() {
        let info = parse_suite_complete("[TEST:SUITE_COMPLETE] passed=13 failed=0").unwrap();
        assert_eq!(info.passed, 13);
        assert_eq!(info.failed, 0);
        assert_eq!(info.skipped, None);
    }

    #[test]
    fn test_parse_suite_complete_with_skipped() {
        let info =
            parse_suite_complete("[TEST:SUITE_COMPLETE] passed=13 failed=0 skipped=9").unwrap();
        assert_eq!(info.passed, 13);
        assert_eq!(info.failed, 0);
        assert_eq!(info.skipped, Some(9));
    }

    #[test]
    fn test_parse_suite_complete_malformed() {
        // Non-numeric value is malformed.
        assert!(parse_suite_complete("[TEST:SUITE_COMPLETE] passed=abc failed=0").is_none());
        // Missing the totals entirely is malformed.
        assert!(parse_suite_complete("[TEST:SUITE_COMPLETE]").is_none());
        // A non-suite-complete line is not a suite marker at all.
        assert!(parse_suite_complete("[TEST:PASS] boot").is_none());
    }

    #[test]
    fn test_valid_passing_log() {
        let log = "\
Hardware discovery complete.
Type 'help' at the aios> prompt. Boot shell ready.
[TEST:BEGIN] boot
[TEST:PASS] boot
[TEST:BEGIN] ring3_entry
[TEST:PASS] ring3_entry
[TEST:SUITE_COMPLETE] passed=2 failed=0
";
        let path = write_temp_log(log);
        let report = crate::runner::parse_serial_log(&path, None).unwrap();
        assert!(report.boot_ok);
        assert!(report.suite_complete);
        assert!(!report.has_failures());
        assert_eq!(report.pass_count(), 2);
        remove_temp_log(&path);
    }

    #[test]
    fn test_failing_log() {
        let log = "\
Hardware discovery complete.
Boot shell ready.
[TEST:BEGIN] boot
[TEST:PASS] boot
[TEST:BEGIN] ring3_entry
[TEST:FAIL] ring3_entry reason=\"wrong CPL\"
[TEST:SUITE_COMPLETE] passed=1 failed=1
";
        let path = write_temp_log(log);
        let report = crate::runner::parse_serial_log(&path, None).unwrap();
        assert!(report.boot_ok);
        assert!(report.has_failures());
        assert_eq!(report.fail_count(), 1);
        remove_temp_log(&path);
    }

    #[test]
    fn test_timeout_log() {
        let log = "\
[TEST:BEGIN] boot
[TEST:PASS] boot
[TEST:BEGIN] ring3_entry
";
        let path = write_temp_log(log);
        let report = crate::runner::parse_serial_log(&path, None).unwrap();
        assert!(report.has_failures());
        assert_eq!(report.timeout_count(), 1);
        remove_temp_log(&path);
    }

    #[test]
    fn test_empty_log() {
        let log = "";
        let path = write_temp_log(log);
        let report = crate::runner::parse_serial_log(&path, None).unwrap();
        assert!(!report.boot_ok);
        assert!(!report.suite_complete);
        assert!(report.has_failures());
        remove_temp_log(&path);
    }

    #[test]
    fn test_missing_boot_marker() {
        let log = "\
[TEST:BEGIN] boot
[TEST:PASS] boot
[TEST:SUITE_COMPLETE] passed=1 failed=0
";
        let path = write_temp_log(log);
        let report = crate::runner::parse_serial_log(&path, None).unwrap();
        assert!(!report.boot_ok);
        assert!(report.has_failures());
        remove_temp_log(&path);
    }

    #[test]
    fn test_missing_completion_marker() {
        let log = "\
Hardware discovery complete.
Type 'help' at the aios> prompt. Boot shell ready.
[TEST:BEGIN] boot
[TEST:PASS] boot
";
        let path = write_temp_log(log);
        let report = crate::runner::parse_serial_log(&path, None).unwrap();
        assert!(report.boot_ok);
        assert!(!report.suite_complete);
        assert!(report.has_failures());
        remove_temp_log(&path);
    }

    #[test]
    fn test_duplicate_test_names() {
        let log = "\
Hardware discovery complete.
Boot shell ready.
[TEST:BEGIN] boot
[TEST:PASS] boot
[TEST:BEGIN] boot
[TEST:PASS] boot
[TEST:SUITE_COMPLETE] passed=2 failed=0
";
        let path = write_temp_log(log);
        let report = crate::runner::parse_serial_log(&path, None).unwrap();
        assert!(report.has_failures());
        assert!(report.fatal_error.is_some());
        assert!(report.fatal_error.unwrap().contains("duplicate"));
        remove_temp_log(&path);
    }

    #[test]
    fn test_malformed_markers() {
        let log = "\
Hardware discovery complete.
Boot shell ready.
[TEST:BEGIN] boot
[TEST:PASS] boot
[TEST:SUITE_COMPLETE] passed=1 failed=0
";
        let path = write_temp_log(log);
        let report = crate::runner::parse_serial_log(&path, None).unwrap();
        assert!(!report.has_failures());
        remove_temp_log(&path);

        // Now test a truly malformed marker (should be ignored)
        let log2 = "GARBAGE LINE NO MARKER HERE\n[TEST:SUITE_COMPLETE] passed=0 failed=0\n";
        let path2 = write_temp_log(log2);
        let report2 = crate::runner::parse_serial_log(&path2, None).unwrap();
        assert!(report2.has_failures()); // no boot marker, no tests
        remove_temp_log(&path2);
    }

    #[test]
    fn test_kernel_panic_detection() {
        let log = "\
Hardware discovery complete.
Boot shell ready.
KERNEL PANIC: null pointer in scheduler
";
        let path = write_temp_log(log);
        let report = crate::runner::parse_serial_log(&path, None).unwrap();
        assert!(report.boot_ok);
        assert!(report.has_failures());
        assert!(report.fatal_error.is_some());
        remove_temp_log(&path);
    }

    #[test]
    fn test_truncated_log() {
        let log = "\
Hardware discovery complete.
[TEST:BEGIN] boot
[TEST:PASS] boot
[TEST:BEGIN] ring3_entry
";
        let path = write_temp_log(log);
        let report = crate::runner::parse_serial_log(&path, None).unwrap();
        assert!(report.has_failures());
        assert_eq!(report.timeout_count(), 1);
        remove_temp_log(&path);
    }

    /// Write `content` to a temp serial log in its own private directory.
    ///
    /// The directory (not just the file) is unique per call: `pid + sequence +
    /// nanos`. Cargo runs tests in parallel on shared threads, and the previous
    /// scheme (one flat file named from the wall clock) collided — a test would
    /// delete or overwrite a sibling's log and then parse "serial log not
    /// found" or another test's output, which made the suite fail about a third
    /// of the time with a different test blamed each run.
    fn write_temp_log(content: &str) -> std::path::PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);

        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = crate::run::temp_base().join(format!(
            "aios-proto-test-{}-{seq}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let path = dir.join("serial.log");
        std::fs::write(&path, content).unwrap();
        path
    }

    /// Remove a temp log created by [`write_temp_log`], including its
    /// private directory.
    fn remove_temp_log(path: &std::path::Path) {
        if let Some(dir) = path.parent() {
            std::fs::remove_dir_all(dir).ok();
        }
    }

    #[test]
    fn parses_m1_rt_ctrl_and_ai_worker_stats() {
        let rt_line = "m1: rt_ctrl ticks=16 min_jitter_ns=1200 p50_jitter_ns=8500 p99_jitter_ns=42000 max_jitter_ns=95000 misses=0 vetoes=4 stale_fallbacks=4 torn=0\r";
        let rt = parse_m1_rt_stats(rt_line).expect("valid m1: rt_ctrl line");
        assert_eq!(rt.ticks, 16);
        assert_eq!(rt.min_jitter_ns, 1200);
        assert_eq!(rt.p50_jitter_ns, 8500);
        assert_eq!(rt.p99_jitter_ns, 42000);
        assert_eq!(rt.max_jitter_ns, 95000);
        assert_eq!(rt.misses, 0);
        assert_eq!(rt.vetoes, 4);
        assert_eq!(rt.stale_fallbacks, 4);
        assert_eq!(rt.torn, 0);

        assert_eq!(parse_m1_ai_inferences("m1: ai_inferences=16\r"), Some(16));
        assert!(parse_m1_ai_inferences("m1: ai_inferences=bad").is_none());
        assert!(parse_m1_rt_stats("m1: rt_ctrl ticks=16 misses=oops").is_none());

        let metrics = M1GateMetrics::from_parts("m1.rt_control_under_ai_load", rt, 16);
        assert!(metrics.check_thresholds().is_ok());
        assert!(metrics
            .check_hw_thresholds(M1_HW_MAX_P99_NS, M1_HW_MAX_JITTER_NS)
            .unwrap_err()
            .contains("10000"));
    }

    #[test]
    fn m1_timing_requires_full_coverage_in_both_record_formats() {
        let full = "ticks=10000 min_jitter_ns=1 p50_jitter_ns=2500 p99_jitter_ns=200000 max_jitter_ns=500000 misses=0 vetoes=4 stale_fallbacks=4 torn=0 v=2 period_ns=1000000 waits=0 skipped=0 late=0 response_ns=1000000";
        let check = |fields: &str, valid: bool| {
            let rt = parse_m1_rt_stats(&format!("m1: rt_ctrl {fields}")).unwrap();
            let paired = M1GateMetrics::from_parts("control", rt, 10);
            let together = parse_m1_combined_summary(&format!(
                "m1: jitter_ns test=control {fields} ai_inferences=10"
            )).unwrap();
            assert_eq!(paired, together);
            assert!(paired.check_thresholds().is_ok());
            assert_eq!(
                paired.check_hw_thresholds(M1_HW_MAX_P99_NS, M1_HW_MAX_JITTER_NS).is_ok(),
                valid, "{fields}"
            );
        };
        check(full, true);
        check(full.split(" v=").next().unwrap(), false);
        for (from, to) in [
            ("ticks=10000", "ticks=9999"),
            ("ticks=10000", "ticks=16"),
            ("period_ns=1000000", "period_ns=1000001"),
            ("waits=0", "waits=1"),
            ("skipped=0", "skipped=1"),
            ("late=0", "late=1"),
            ("response_ns=1000000", "response_ns=1000001"),
            ("response_ns=1000000", "response_ns=499999"),
            ("max_jitter_ns=500000", "max_jitter_ns=500001"),
            ("p99_jitter_ns=200000", "p99_jitter_ns=200001"),
            ("p99_jitter_ns=200000", "p99_jitter_ns=2499"),
            ("min_jitter_ns=1", "min_jitter_ns=2501"),
            ("vetoes=4", "vetoes=18446744073709551615"),
            ("stale_fallbacks=4", "stale_fallbacks=9997"),
        ] {
            check(&full.replace(from, to), false);
        }
    }

    #[test]
    fn m1_timing_rejects_incomplete_and_ambiguous_summaries() {
        let core = "ticks=10000 min_jitter_ns=1 p50_jitter_ns=2 p99_jitter_ns=3 max_jitter_ns=4 misses=0 vetoes=1 stale_fallbacks=1 torn=0";
        let extension = "v=2 period_ns=1000000 waits=0 skipped=0 late=0 response_ns=5";
        for bad in [
            extension.replace("v=2", "v=1"),
            extension.replace("period_ns=1000000", ""),
            extension.replace("response_ns=5", "response_ns=18446744073709551616"),
            format!("{extension} ticks=10001"),
            format!("{extension} p99=2"),
            format!("{extension} skipped=1"),
            format!("{extension} late"),
        ] {
            assert!(parse_m1_rt_stats(&format!("m1: rt_ctrl {core} {bad}")).is_none());
            assert!(parse_m1_combined_summary(&format!(
                "m1: jitter_ns {core} {bad} ai_inferences=10"
            )).is_none());
        }
    }

    #[test]
    fn parses_combined_m1_summary_and_enforces_hw_limits() {
        let line = "m1: jitter_ns p50=12000 p99=210000 max=490000 misses=0 vetoes=1 stale_fallbacks=1 ai_inferences=10 torn=0";
        let m = parse_m1_combined_summary(line).expect("valid combined line");
        assert!(m.check_thresholds().is_ok());
        let err = m
            .check_hw_thresholds(M1_HW_MAX_P99_NS, M1_HW_MAX_JITTER_NS)
            .unwrap_err();
        assert!(err.contains("p99_jitter_ns"), "{err}");

        let bad = M1GateMetrics {
            misses: 1,
            ..m.clone()
        };
        assert!(bad.check_thresholds().unwrap_err().contains("misses=1"));
        assert!(M1GateMetrics {
            vetoes: 0,
            ..m.clone()
        }
        .check_thresholds()
        .is_err());
        assert!(M1GateMetrics {
            stale_fallbacks: 0,
            ..m.clone()
        }
        .check_thresholds()
        .is_err());
        assert!(M1GateMetrics {
            ai_inferences: 9,
            ..m.clone()
        }
        .check_thresholds()
        .is_err());
        assert!(M1GateMetrics { torn: 1, ..m }.check_thresholds().is_err());
    }

    #[test]
    fn m2_summary_parses_and_gates() {
        let line = "m2: tokens=4 tok_s_x100=137 prefill_ms=9 decode_ms=29 rt_misses=0 torn=0 quota_ok=1 fpu_ok=1";
        let m = super::parse_m2_summary(line).expect("complete marker parses");
        assert_eq!(m.tokens, 4);
        assert_eq!(m.tok_s_x100, 137);
        assert_eq!(m.prefill_ms, 9);
        assert_eq!(m.decode_ms, 29);
        assert!(m.check_thresholds().is_ok());
        assert!(m.check_hw_thresholds(5_000, 2_000).is_ok());
        // A truncated marker must be rejected, not defaulted to zero.
        assert!(super::parse_m2_summary("m2: tokens=4 torn=0").is_none());
        // Functional invariants.
        assert!(super::M2GateMetrics {
            rt_misses: 1,
            ..m.clone()
        }
        .check_thresholds()
        .is_err());
        assert!(super::M2GateMetrics {
            torn: 1,
            ..m.clone()
        }
        .check_thresholds()
        .is_err());
        assert!(super::M2GateMetrics {
            quota_ok: 0,
            ..m.clone()
        }
        .check_thresholds()
        .is_err());
        assert!(super::M2GateMetrics {
            fpu_ok: 0,
            ..m.clone()
        }
        .check_thresholds()
        .is_err());
        assert!(super::M2GateMetrics {
            tokens: 0,
            ..m.clone()
        }
        .check_thresholds()
        .is_err());
        assert!(super::M2GateMetrics {
            prefill_ms: 0,
            ..m.clone()
        }
        .check_thresholds()
        .is_err());
        assert!(super::M2GateMetrics {
            tok_s_x100: 0,
            ..m.clone()
        }
        .check_thresholds()
        .is_err());
        assert!(super::M2GateMetrics {
            prefill_ms: 9_000,
            ..m
        }
        .check_hw_thresholds(5_000, 2_000)
        .is_err());
    }

    #[test]
    fn m3_summary_parses_and_gates() {
        let line = "m3: test=m3.real_gguf_stream_and_checksum tokens=64 tok_s_x100=182 \
                    checksum_ok=1 quota_ok=1 shm_overrun=0 nan_corrupt=0 rt_misses=0 torn=0";
        let m = super::parse_m3_summary(line).expect("complete marker parses");
        assert_eq!(m.test_name, "m3.real_gguf_stream_and_checksum");
        assert_eq!(m.tokens, Some(64));
        assert_eq!(m.tok_s_x100, Some(182));
        assert!(m.missing_required_fields().is_empty());
        assert!(m.check_thresholds().is_ok());
        assert!(m.check_hw_thresholds().is_ok());
        assert!(m.describe().contains("tokens=64"));
        assert!(m.describe().contains("quota_ok=1"));

        // Absent evidence is not zero: a marker with only `test=` is not a
        // marker, and a bad value invalidates the line instead of defaulting.
        assert!(super::parse_m3_summary("m3: test=m3.soak").is_none());
        assert!(super::parse_m3_summary("m3: tokens=not-a-number").is_none());
        assert!(super::parse_m3_summary("m3: note=hello").is_none());

        // Each required test must carry its own evidence.
        let budget = super::M3GateMetrics {
            test_name: "m3.budget_cap_prevents_ai_starvation".to_string(),
            budget_cap_hits: Some(1),
            rt_misses: Some(0),
            ..Default::default()
        };
        assert_eq!(budget.missing_required_fields(), vec!["normal_progress"]);
        assert!(super::M3GateMetrics {
            normal_progress: Some(1),
            ..budget
        }
        .check_thresholds()
        .is_ok());

        let restart = super::M3GateMetrics {
            test_name: "m3.service_restart_revokes_stale_grants".to_string(),
            cycles: Some(9),
            stale_accepts: Some(0),
            leaks: Some(0),
            rt_misses: Some(0),
            ..Default::default()
        };
        assert!(restart.check_thresholds().unwrap_err().contains("cycles=9"));
        assert!(super::M3GateMetrics {
            cycles: Some(10),
            ..restart
        }
        .check_thresholds()
        .is_ok());

        let real = super::M3GateMetrics {
            test_name: "m3.real_gguf_stream_and_checksum".to_string(),
            tokens: Some(31),
            tok_s_x100: Some(182),
            checksum_ok: Some(1),
            quota_ok: Some(1),
            shm_overrun: Some(0),
            nan_corrupt: Some(0),
            ..Default::default()
        };
        assert!(real.check_thresholds().unwrap_err().contains("tokens=31"));
        assert!(super::M3GateMetrics {
            tokens: Some(32),
            ..real.clone()
        }
        .check_thresholds()
        .is_ok());
        assert_eq!(
            super::M3GateMetrics {
                tok_s_x100: None,
                ..real
            }
            .missing_required_fields(),
            vec!["tok_s_x100"]
        );

        let live = super::M3GateMetrics {
            test_name: "m3.live_context_changes_tokens".to_string(),
            discovery_ipc: Some(0),
            tokens_changed: Some(0),
            zone1_reprefill: Some(0),
            torn: Some(0),
            rt_misses: Some(0),
            ..Default::default()
        };
        assert!(live
            .check_thresholds()
            .unwrap_err()
            .contains("tokens_changed=0"));
        assert!(super::M3GateMetrics {
            tokens_changed: Some(1),
            ..live
        }
        .check_thresholds()
        .is_ok());

        // Tier 3A budgets are applied only by `check_hw_thresholds`.
        for (case, metrics) in [
            (
                "wake",
                super::M3GateMetrics {
                    wake_mean_ns: Some(super::M3_MAX_WAKE_MEAN_NS + 1),
                    ..Default::default()
                },
            ),
            (
                "lock p50",
                super::M3GateMetrics {
                    lock_p50_ns: Some(super::M3_MAX_LOCK_P50_NS + 1),
                    ..Default::default()
                },
            ),
            (
                "lock max",
                super::M3GateMetrics {
                    lock_max_ns: Some(super::M3_MAX_LOCK_OUTLIER_NS + 1),
                    ..Default::default()
                },
            ),
            (
                "tok_s",
                super::M3GateMetrics {
                    tok_s_x100: Some(super::M3_MIN_REAL_TOK_S_X100 - 1),
                    ..Default::default()
                },
            ),
            (
                "soak",
                super::M3GateMetrics {
                    soak_minutes: Some(super::M3_MIN_SOAK_MINUTES - 1),
                    ..Default::default()
                },
            ),
        ] {
            assert!(
                metrics.check_hw_thresholds().is_err(),
                "{case} over budget must fail"
            );
        }
        assert!(super::M3GateMetrics {
            wake_mean_ns: Some(super::M3_MAX_WAKE_MEAN_NS),
            lock_p50_ns: Some(super::M3_MAX_LOCK_P50_NS),
            lock_max_ns: Some(super::M3_MAX_LOCK_OUTLIER_NS),
            tok_s_x100: Some(super::M3_MIN_REAL_TOK_S_X100),
            soak_minutes: Some(super::M3_MIN_SOAK_MINUTES),
            ..Default::default()
        }
        .check_hw_thresholds()
        .is_ok());
    }
}
