//! Required-coverage gate for the acceptance checkpoint (C7 / C2 hardening).
//!
//! A passing acceptance aggregate must *exercise* every required behavior, not
//! merely report a count of passing tests. This module maps each required
//! capability to (a) the guest tests that witness it and (b) the context
//! (machine profile / persistence boot) in which a witness actually exercises
//! the behavior.
//!
//! Context-awareness is not optional: the guest's `file.*` and `write.*` tests
//! return `Ok(())` immediately when their fixture is not mounted
//! (`kernel/src/fileio.rs::mount_installed()` false — see the comment at
//! `kernel/src/ipctest.rs` before the read-only file tests). A `[TEST:PASS]`
//! for `file.read_small` on a profile that carries no `virtio_fatfs` fixture,
//! or for `write.small_readback` on a profile without `virtio_fatfs_rw`,
//! proves **nothing** about the filesystem. Coverage therefore only counts a
//! witness from a context that carries the device the capability needs.
//!
//! The required capabilities:
//!
//! * `cross_cpu_ipc` — exercised only on a profile with `cpus >= 2`, by a
//!   passing test whose name contains `ipc`. On a 1-CPU profile the
//!   multicore battery deliberately emits `[TEST:SKIP]` (`reason="single
//!   scheduling cpu"`, `kernel/src/multicore_test.rs`), so a selection of only
//!   1-CPU profiles can never exercise it.
//! * `readonly_fs` — exercised only on a context carrying the read-only
//!   `virtio_fatfs` fixture, by a passing `file.*` test run against the real
//!   mount.
//! * `writable_fs` — exercised only on a context carrying `virtio_fatfs_rw`,
//!   by a passing `write.*` / `persist.*` test.
//! * `persistence` — exercised by a passing `persist.marker` test on the
//!   writable volume (the persistence stage certifies the deeper
//!   writer→verifier byte handoff; this gate additionally guarantees the
//!   guest test itself ran and passed somewhere with the fixture).
//! * `disk_full` — exercised by a passing `write.disk_full` test on the
//!   writable volume: the volume must reach "no space" and the kernel must
//!   refuse the write rather than silently truncate or corrupt.
//! * `partial_write` — exercised by a passing `write.partial_write_*` test:
//!   the short-count a caller receives when only part of the request fits
//!   must be truthful.
//! * `process_death_write` — exercised by a passing `write.process_death_*`
//!   test: a process killed with a write handle still open must leave the
//!   slot reclaimed, the volume usable, and no torn or over-long content.
//! * `concurrent_writers` — exercised by a passing
//!   `concurrency.two_process_*` test on a context carrying `virtio_fatfs_rw`:
//!   two live processes whose write phases interleave on the one volume. A
//!   fixtureless profile cannot satisfy it (the test returns early). Note what
//!   this does *not* ask for: a CPU count. The battery runs before the Gate 5A
//!   multicore battery, so one CPU schedules during it regardless of the
//!   profile, and the guest-side test reports the online/active counts it saw
//!   rather than pretending the regime is something it is not.
//!
//! The gate rejects an acceptance run when, for any required capability,
//!
//! * **no suitable context was selected** (e.g. `--profiles smp1` for every
//!   filesystem capability), or
//! * every suitable context **skipped or failed** every witness (a capability
//!   silently dropped from every run it could have run on).
//!
//! Total test counts are never the coverage signal; these capability checks
//! are. Pure logic over `runner::TestReport`s — fully unit-tested, no I/O.

use crate::protocol::TestResult;
use crate::runner::TestReport;

/// What kind of run produced a [`Context`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContextKind {
    /// A CPU/device matrix profile (`profile[smp2]`, ...).
    Profile,
    /// The persistence stage's writer boot.
    PersistenceWriter,
    /// The persistence stage's verifier boot.
    PersistenceVerifier,
}

/// One suite run the coverage gate can draw evidence from.
#[derive(Debug, Clone)]
pub struct Context {
    /// Manifest-style label, e.g. `profile[fatfs]` or `persistence[writer]`.
    pub label: String,
    pub kind: ContextKind,
    pub cpus: u32,
    pub machine: String,
    /// Whether this context attached the read-only FAT fixture (`virtio_fatfs`).
    pub has_ro_fs: bool,
    /// Whether this context attached the writable FAT fixture (`virtio_fatfs_rw`).
    pub has_rw_fs: bool,
    /// The parsed suite results of this run (its own, never stale).
    pub report: TestReport,
}

impl Context {
    fn witness_passes(&self, witness: Witness) -> Vec<String> {
        self.report
            .results
            .iter()
            .filter_map(|r| match r {
                TestResult::Pass { name, .. } if witness.matches(name) => Some(name.clone()),
                _ => None,
            })
            .collect()
    }

    fn witness_statuses(&self, witness: Witness) -> Vec<String> {
        let mut out = Vec::new();
        let mut passed = 0usize;
        let mut skipped = 0usize;
        let mut failed = 0usize;
        let mut timeout = 0usize;
        let mut first_skip: Option<String> = None;
        let mut first_fail: Option<String> = None;
        for r in &self.report.results {
            let name = match r {
                TestResult::Pass { name, .. }
                | TestResult::Fail { name, .. }
                | TestResult::Timeout { name }
                | TestResult::Skipped { name, .. } => name,
            };
            if !witness.matches(name) {
                continue;
            }
            match r {
                TestResult::Pass { .. } => passed += 1,
                TestResult::Skipped { reason, .. } => {
                    skipped += 1;
                    if first_skip.is_none() {
                        first_skip = Some(reason.clone());
                    }
                }
                TestResult::Fail { reason, .. } => {
                    failed += 1;
                    if first_fail.is_none() {
                        first_fail = Some(reason.clone());
                    }
                }
                TestResult::Timeout { .. } => timeout += 1,
            }
        }
        if passed > 0 {
            out.push(format!("{passed} passed"));
        }
        if skipped > 0 {
            let extra = first_skip
                .map(|s| format!(" (first reason: {s})"))
                .unwrap_or_default();
            out.push(format!("{skipped} skipped{extra}"));
        }
        if failed > 0 {
            let extra = first_fail
                .map(|s| format!(" (first reason: {s})"))
                .unwrap_or_default();
            out.push(format!("{failed} failed{extra}"));
        }
        if timeout > 0 {
            out.push(format!("{timeout} timed out"));
        }
        out
    }
}

/// The guest tests that prove a capability ran.
#[derive(Debug, Clone, Copy)]
pub enum Witness {
    NameContains(&'static str),
    Prefix(&'static str),
    AnyPrefix(&'static [&'static str]),
}

impl Witness {
    fn matches(&self, name: &str) -> bool {
        match self {
            Witness::NameContains(sub) => name.contains(sub),
            Witness::Prefix(prefix) => name.starts_with(prefix),
            Witness::AnyPrefix(prefixes) => prefixes.iter().any(|p| name.starts_with(p)),
        }
    }
}

/// A required capability and the evidence that satisfies it.
#[derive(Debug, Clone, Copy)]
pub struct Capability {
    pub id: &'static str,
    pub label: &'static str,
    pub witness: Witness,
    pub suitable: fn(&Context) -> bool,
    /// Human-readable pointer to the profiles that can exercise it.
    pub suitable_hint: &'static str,
}

fn context_is_multicpu(c: &Context) -> bool {
    c.cpus >= 2
}

fn context_has_ro_fs(c: &Context) -> bool {
    c.has_ro_fs
}

fn context_has_rw_fs(c: &Context) -> bool {
    c.has_rw_fs
}

pub const REQUIRED_CAPABILITIES: &[Capability] = &[
    Capability {
        id: "cross_cpu_ipc",
        label: "cross-CPU IPC on a suitable multi-CPU profile",
        witness: Witness::NameContains("ipc"),
        suitable: context_is_multicpu,
        suitable_hint: "a profile with cpus>=2 (smp2/smp4/smp8/virtio/fatfs/fatfs_rw)",
    },
    Capability {
        id: "readonly_fs",
        label: "read-only filesystem gate with the fixture actually mounted",
        witness: Witness::Prefix("file."),
        suitable: context_has_ro_fs,
        suitable_hint: "a profile carrying the virtio_fatfs fixture (fatfs or fatfs_rw)",
    },
    Capability {
        id: "writable_fs",
        label: "writable filesystem on the RW fixture",
        witness: Witness::AnyPrefix(&["write.", "persist."]),
        suitable: context_has_rw_fs,
        suitable_hint:
            "a profile carrying the virtio_fatfs_rw fixture (fatfs_rw, or the persistence stage)",
    },
    Capability {
        id: "persistence",
        label: "real persistence marker test on the writable volume",
        witness: Witness::Prefix("persist."),
        suitable: context_has_rw_fs,
        suitable_hint:
            "a profile carrying the virtio_fatfs_rw fixture (fatfs_rw, or the persistence stage)",
    },
    Capability {
        id: "disk_full",
        label: "write refusal once the volume has no space left",
        witness: Witness::Prefix("write.disk_full"),
        suitable: context_has_rw_fs,
        suitable_hint:
            "a profile carrying the virtio_fatfs_rw fixture (fatfs_rw, or the persistence stage)",
    },
    Capability {
        id: "partial_write",
        label: "short-count contract for a partial write",
        witness: Witness::Prefix("write.partial_write"),
        suitable: context_has_rw_fs,
        suitable_hint:
            "a profile carrying the virtio_fatfs_rw fixture (fatfs_rw, or the persistence stage)",
    },
    Capability {
        id: "process_death_write",
        label: "medium state after a process dies with an open write handle",
        witness: Witness::Prefix("write.process_death"),
        suitable: context_has_rw_fs,
        suitable_hint:
            "a profile carrying the virtio_fatfs_rw fixture (fatfs_rw, or the persistence stage)",
    },
    Capability {
        id: "concurrent_writers",
        label: "two live writer processes on one volume with overlapping write phases",
        witness: Witness::Prefix("concurrency.two_process"),
        suitable: context_has_rw_fs,
        suitable_hint:
            "a profile carrying the virtio_fatfs_rw fixture (fatfs_rw, or the persistence stage)",
    },
];

/// The verdict for one required capability.
#[derive(Debug, Clone)]
pub struct CapabilityResult {
    pub capability: &'static Capability,
    pub exercised: bool,
    /// Concrete `context: witness` lines that satisfy the capability.
    pub evidence: Vec<String>,
    /// Why it is not covered, when it is not.
    pub unmet_reason: Option<String>,
}

/// Aggregate required-coverage verdict over one acceptance run's contexts.
#[derive(Debug, Clone)]
pub struct CoverageReport {
    pub results: Vec<CapabilityResult>,
}

impl CoverageReport {
    pub fn is_covered(&self) -> bool {
        self.results.iter().all(|r| r.exercised)
    }

    pub fn unmet(&self) -> Vec<&CapabilityResult> {
        self.results.iter().filter(|r| !r.exercised).collect()
    }

    /// `key=value` rendering for `stages/coverage.txt`.
    pub fn to_text(&self) -> String {
        let mut out = String::from("report=coverage\n");
        for result in &self.results {
            let cap = result.capability;
            if result.exercised {
                out.push_str(&format!(
                    "coverage_{}=covered:evidence=\"{}\"\n",
                    cap.id,
                    result.evidence.join("; ")
                ));
            } else {
                out.push_str(&format!(
                    "coverage_{}=uncovered:reason=\"{}\"\n",
                    cap.id,
                    result
                        .unmet_reason
                        .as_deref()
                        .unwrap_or("no reason recorded")
                ));
            }
        }
        out
    }
}

/// Evaluate required coverage over the contexts an acceptance run actually
/// performed. Pure logic — never consults files, totals, or stale artifacts.
pub fn evaluate(contexts: &[Context]) -> CoverageReport {
    let results = REQUIRED_CAPABILITIES
        .iter()
        .map(|cap| evaluate_one(cap, contexts))
        .collect();
    CoverageReport { results }
}

fn evaluate_one(cap: &'static Capability, contexts: &[Context]) -> CapabilityResult {
    let suitable: Vec<&Context> = contexts.iter().filter(|c| (cap.suitable)(c)).collect();
    if suitable.is_empty() {
        return CapabilityResult {
            capability: cap,
            exercised: false,
            evidence: Vec::new(),
            unmet_reason: Some(format!(
                "no suitable context in this run; requires {}. {} Selected: {}",
                cap.suitable_hint,
                cap.label,
                contexts
                    .iter()
                    .map(|c| format!(
                        "{} ({:?}, machine={}, cpus={}, ro_fs={}, rw_fs={})",
                        c.label, c.kind, c.machine, c.cpus, c.has_ro_fs, c.has_rw_fs
                    ))
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
        };
    }

    let mut evidence = Vec::new();
    for context in &suitable {
        for name in context.witness_passes(cap.witness) {
            evidence.push(format!("{}: {name}", context.label));
        }
    }
    if !evidence.is_empty() {
        // Keep the report readable; dedup identical context:name lines.
        evidence.sort();
        evidence.dedup();
        evidence.truncate(6);
        return CapabilityResult {
            capability: cap,
            exercised: true,
            evidence,
            unmet_reason: None,
        };
    }

    // Every suitable context was present but none ever passed a witness.
    let mut detail = Vec::new();
    for context in &suitable {
        let statuses = context.witness_statuses(cap.witness);
        let summary = if statuses.is_empty() {
            "no matching tests ran".to_string()
        } else {
            statuses.join(", ")
        };
        detail.push(format!("{}: {}", context.label, summary));
    }
    CapabilityResult {
        capability: cap,
        exercised: false,
        evidence: Vec::new(),
        unmet_reason: Some(format!(
            "a suitable context was selected ({suitable_count}) but no witness ever passed: {detail}",
            suitable_count = suitable.len(),
            detail = detail.join("; ")
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::TestResult;

    fn pass(name: &str) -> TestResult {
        TestResult::Pass {
            name: name.to_string(),
            details: None,
        }
    }

    fn skip(name: &str, reason: &str) -> TestResult {
        TestResult::Skipped {
            name: name.to_string(),
            reason: reason.to_string(),
        }
    }

    fn rep(results: Vec<TestResult>) -> TestReport {
        let reported_passed = results.len();
        TestReport {
            results,
            fatal_error: None,
            boot_ok: true,
            suite_complete: true,
            reported_passed,
            reported_failed: 0,
            reported_skipped: None,
            truncated_log: false,
            firmware_stalled: false,
            run_id: None,
            git: None,
            qemu_exit: None,
            qemu_exit_unclean: false,
            log_path: None,
            timings: Vec::new(),
            elapsed: None,
            max_silence: None,
            timeout: None,
            lock_order_violations: Vec::new(),
            lock_order_probe: 0,
            m1_metrics: Vec::new(),
            m1_gate_violations: Vec::new(),
            m2_metrics: Vec::new(),
            m2_gate_violations: Vec::new(),
            m3_metrics: Vec::new(),
            m3_gate_violations: Vec::new(),
            m3_profile: None,
            m3_envelope_error: None,
        }
    }

    fn ctx(label: &str, cpus: u32, ro: bool, rw: bool, results: Vec<TestResult>) -> Context {
        Context {
            label: label.to_string(),
            kind: ContextKind::Profile,
            cpus,
            machine: "pc".to_string(),
            has_ro_fs: ro,
            has_rw_fs: rw,
            report: rep(results),
        }
    }

    const IPC: &str = "test_ipc_stress_10k";

    #[test]
    fn all_required_capabilities_are_covered_by_a_full_selection() {
        // smp2 (multi-cpu IPC) + fatfs (read-only fixture) + persistence
        // writer (read-only AND writable fixtures, persist.marker passes).
        let contexts = vec![
            ctx(
                "profile[smp2]",
                2,
                false,
                false,
                vec![pass(IPC), pass("ipc.echo")],
            ),
            ctx(
                "profile[fatfs]",
                2,
                true,
                false,
                vec![pass("file.read_small"), pass("file.quota_exhaustion")],
            ),
            ctx(
                "persistence[writer]",
                2,
                true,
                true,
                vec![
                    pass("file.read_small"),
                    pass("write.small_readback"),
                    pass("persist.marker"),
                    pass("write.disk_full"),
                    pass("write.partial_write_short_count"),
                    pass("write.process_death_mid_write"),
                    pass("concurrency.two_process_writers"),
                ],
            ),
        ];
        let report = evaluate(&contexts);
        assert!(report.is_covered(), "{}", report.to_text());
        assert_eq!(report.results.len(), REQUIRED_CAPABILITIES.len());
    }

    #[test]
    fn overlapping_writers_need_a_writable_volume_not_a_cpu_count() {
        // CPU count is deliberately NOT part of this capability's context
        // predicate: the battery runs before the Gate 5A multicore battery
        // raises the scheduler's active count, so one CPU schedules during the
        // test on every profile. The guest test reports the counts it saw;
        // the gate must accept any context that carries the RW fixture.
        const W: &str = "concurrency.two_process_writers";
        let cases = [
            (
                "profile[smp2] no rw fixture",
                ctx("profile[smp2]", 2, false, false, vec![pass(W)]),
                false,
            ),
            (
                "profile[fatfs_rw] one cpu",
                ctx("profile[fatfs_rw]", 1, true, true, vec![pass(W)]),
                true,
            ),
            (
                "profile[fatfs_rw] two cpus",
                ctx("profile[fatfs_rw]", 2, true, true, vec![pass(W)]),
                true,
            ),
        ];
        for (label, context, expect) in cases {
            let report = evaluate(&[context]);
            let cap = report
                .results
                .iter()
                .find(|r| r.capability.id == "concurrent_writers")
                .expect("concurrent_writers capability");
            assert_eq!(cap.exercised, expect, "{label}: {}", report.to_text());
            if !expect {
                assert!(cap
                    .unmet_reason
                    .as_ref()
                    .unwrap()
                    .contains("no suitable context"));
            }
        }
    }

    #[test]
    fn media_failure_capabilities_require_the_rw_fixture() {
        // A fixtureless profile passes every write.* test vacuously; none of
        // the disk-media capabilities may be credited from it.
        let contexts = vec![ctx(
            "profile[smp4]",
            4,
            false,
            false,
            vec![
                pass("write.disk_full"),
                pass("write.partial_write_short_count"),
                pass("write.process_death_mid_write"),
            ],
        )];
        let report = evaluate(&contexts);
        for id in ["disk_full", "partial_write", "process_death_write"] {
            let cap = report
                .results
                .iter()
                .find(|r| r.capability.id == id)
                .unwrap_or_else(|| panic!("{id} capability"));
            assert!(!cap.exercised, "{id} credited without a fixture");
        }
    }

    #[test]
    fn a_skipped_media_witness_on_a_suitable_context_is_not_covered() {
        // fatfs_rw carries the fixture but skipped write.disk_full: the gate
        // must report the skip, not fall back to an unqualified pass count.
        let contexts = vec![ctx(
            "profile[fatfs_rw]",
            2,
            true,
            true,
            vec![skip(
                "write.disk_full",
                "volume already full from a prior boot",
            )],
        )];
        let report = evaluate(&contexts);
        let cap = report
            .results
            .iter()
            .find(|r| r.capability.id == "disk_full")
            .expect("disk_full capability");
        assert!(!cap.exercised);
        assert!(cap.unmet_reason.as_ref().unwrap().contains("skipped"));
    }

    #[test]
    fn a_write_witness_on_a_fixtureless_context_counts_for_nothing() {
        // `write.*` returns Ok(()) without the RW fixture, so a silent pass on
        // a profile without virtio_fatfs_rw must NOT satisfy writable_fs —
        // this is the vacuous-pass trap the context gate exists to close.
        let contexts = vec![ctx(
            "profile[smp2]",
            2,
            false,
            false,
            vec![pass("write.small_readback"), pass("file.read_small")],
        )];
        let report = evaluate(&contexts);
        assert!(!report.is_covered(), "{}", report.to_text());
        let writable = report
            .results
            .iter()
            .find(|r| r.capability.id == "writable_fs")
            .expect("writable_fs capability");
        assert!(!writable.exercised);
        assert!(writable
            .unmet_reason
            .as_ref()
            .unwrap()
            .contains("no suitable context"));
    }

    #[test]
    fn a_file_witness_on_a_fixtureless_context_counts_for_nothing() {
        let contexts = vec![ctx(
            "profile[smp2]",
            2,
            false,
            false,
            vec![pass("file.read_small")],
        )];
        let report = evaluate(&contexts);
        let readonly = report
            .results
            .iter()
            .find(|r| r.capability.id == "readonly_fs")
            .expect("readonly_fs capability");
        assert!(!readonly.exercised);
    }

    #[test]
    fn ro_fixture_context_without_a_passing_witness_is_rejected_with_skips() {
        // fatfs carries the fixture but skipped every file.* test → a
        // capability silently dropped across a suitable context must fail.
        let contexts = vec![ctx(
            "profile[fatfs]",
            2,
            true,
            false,
            vec![skip("file.read_small", "fixture not mounted"), pass(IPC)],
        )];
        let report = evaluate(&contexts);
        let readonly = report
            .results
            .iter()
            .find(|r| r.capability.id == "readonly_fs")
            .expect("readonly_fs capability");
        assert!(!readonly.exercised);
        let reason = readonly.unmet_reason.as_ref().unwrap();
        assert!(reason.contains("skipped"), "{reason}");
    }

    #[test]
    fn single_cpu_selection_cannot_cover_cross_cpu_ipc() {
        let contexts = vec![ctx(
            "profile[smp1]",
            1,
            false,
            false,
            vec![skip(IPC, "single scheduling cpu")],
        )];
        let report = evaluate(&contexts);
        let ipc = report
            .results
            .iter()
            .find(|r| r.capability.id == "cross_cpu_ipc")
            .expect("cross_cpu_ipc capability");
        assert!(!ipc.exercised);
        assert!(ipc
            .unmet_reason
            .as_ref()
            .unwrap()
            .contains("no suitable context"));
    }

    #[test]
    fn persistence_requires_an_rw_fixture_context_even_if_it_passes_elsewhere() {
        // fatfs (RO only) passing persist.marker would be a vacuous pass.
        let contexts = vec![ctx(
            "profile[fatfs]",
            2,
            true,
            false,
            vec![pass("persist.marker")],
        )];
        let report = evaluate(&contexts);
        let persistence = report
            .results
            .iter()
            .find(|r| r.capability.id == "persistence")
            .expect("persistence capability");
        assert!(!persistence.exercised);
    }

    #[test]
    fn empty_context_set_covers_nothing() {
        let report = evaluate(&[]);
        assert!(!report.is_covered());
        let reason = report.results[0].unmet_reason.as_ref().unwrap();
        assert!(reason.contains("no suitable context"), "{reason}");
        let text = report.to_text();
        assert!(text.contains("coverage_cross_cpu_ipc=uncovered"), "{text}");
        assert!(text.contains("coverage_writable_fs=uncovered"), "{text}");
    }
}
