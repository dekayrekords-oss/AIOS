//! CPU-count matrix testing: run the suite across several `-smp` configurations.
//!
//! Ported from the old `feature/test-harness` branch, which ran the matrix as
//! an unordered `HashMap`. Here it is an ordered `Vec` so that a matrix run
//! always prints (and exits) identically to a local run — CI must produce the
//! same test accounting, and `HashMap` iteration order does not guarantee that.
//!
//! Each entry is a machine profile from `tests/machines/`, and each entry gets
//! its own isolated run directory, QEMU process group and validated serial log
//! through [`crate::runner::run_tests`].

use crate::machine;
use crate::qemu::QemuConfig;
use crate::runner::{self, TestReport};

/// One CPU-count configuration in the matrix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SmpMatrixEntry {
    /// Machine profile name (from `tests/machines/<name>.toml`).
    pub profile: &'static str,
    /// Human readable description.
    pub description: &'static str,
}

/// The default matrix: 1, 2, 4 and 8 CPUs.
///
/// 16 CPUs is deliberately absent: under TCG a 16-vCPU boot is an order of
/// magnitude slower than the whole rest of the suite and buys no additional
/// coverage for the CPU-count selection logic.
pub fn default_matrix() -> Vec<SmpMatrixEntry> {
    vec![
        SmpMatrixEntry {
            profile: "smp1",
            description: "Uniprocessor boot",
        },
        SmpMatrixEntry {
            profile: "smp2",
            description: "Dual-core SMP",
        },
        SmpMatrixEntry {
            profile: "smp4",
            description: "Quad-core SMP",
        },
        SmpMatrixEntry {
            profile: "smp8",
            description: "Octa-core SMP",
        },
    ]
}

/// The result of one matrix entry.
#[derive(Debug)]
pub struct MatrixResult {
    pub entry: SmpMatrixEntry,
    pub cpus: u32,
    pub report: TestReport,
}

impl MatrixResult {
    /// `true` when this configuration's run validated cleanly.
    pub fn passed(&self) -> bool {
        !self.report.has_failures()
    }
}

/// The CPU count a matrix entry resolves to, without launching anything.
#[cfg_attr(not(test), allow(dead_code))]
pub fn cpu_count_for(profile: &str) -> Result<u32, Box<dyn std::error::Error>> {
    let profile = machine::load_profile(profile)?;
    let mut config = QemuConfig::default();
    config.apply_profile(&profile);
    Ok(config.cpus)
}

/// Historical flat per-entry pin. Used only when `--timeout` is passed.
/// The default matrix now uses each profile's derived budget so smp8 is
/// not killed at 120s while `test --machine smp8` is allowed ~814s.
pub const DEFAULT_MATRIX_TIMEOUT_SECS: u64 = 120;

/// Run the suite across every entry in `matrix`, in order.
///
/// Returns one [`MatrixResult`] per entry, in matrix order. Stops early when
/// `fail_fast` is set and an entry fails.
pub fn run_matrix(
    matrix: &[SmpMatrixEntry],
    filter: Option<&str>,
    fail_fast: bool,
    timeout_secs: Option<u64>,
    keep_artifacts: bool,
) -> Result<Vec<MatrixResult>, Box<dyn std::error::Error>> {
    let mut results = Vec::new();

    for entry in matrix {
        println!();
        println!(
            "=== SMP Matrix: {} ({}) ===",
            entry.profile, entry.description
        );

        let profile = machine::load_profile(entry.profile)?;
        let mut config = QemuConfig::default();
        config.apply_profile(&profile);
        config.timeout_secs = timeout_secs;
        let cpus = config.cpus;
        let budget = config.budget();
        println!(
            "Budget: {} (timeout_secs={:?})",
            budget.describe(),
            timeout_secs
        );

        let report = runner::run_tests(&config, filter, keep_artifacts)?;
        let result = MatrixResult {
            entry: entry.clone(),
            cpus,
            report,
        };
        let passed = result.passed();

        runner::print_report(&result.report);
        results.push(result);

        if !passed {
            println!("\nSMP matrix: {} failed", entry.profile);
            if fail_fast {
                println!("SMP matrix: failing fast");
                break;
            }
        }
    }

    Ok(results)
}

/// Print a summary of every matrix result, in matrix order.
pub fn print_matrix_summary(results: &[MatrixResult]) {
    println!();
    println!("=== SMP Matrix Summary ===");
    println!();

    for result in results {
        let status = if result.passed() { "PASS" } else { "FAIL" };
        println!(
            "  {:8} | cpus={:<2} | {} | pass={} fail={} timeout={}",
            result.entry.profile,
            result.cpus,
            status,
            result.report.pass_count(),
            result.report.fail_count(),
            result.report.timeout_count(),
        );
    }

    println!();
    if matrix_has_failures(results) {
        println!("SMP Matrix: FAILURES DETECTED");
    } else {
        println!("SMP Matrix: ALL PASS");
    }
}

/// Did any configuration in the matrix fail?
pub fn matrix_has_failures(results: &[MatrixResult]) -> bool {
    results.iter().any(|r| !r.passed())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matrix_is_ordered_and_covers_the_cpu_counts() {
        let matrix = default_matrix();
        let profiles: Vec<&str> = matrix.iter().map(|e| e.profile).collect();
        assert_eq!(profiles, vec!["smp1", "smp2", "smp4", "smp8"]);
        assert!(!matrix.iter().any(|e| e.description.is_empty()));
    }

    #[test]
    fn every_matrix_profile_resolves_to_the_expected_cpu_count() {
        for (profile, expected) in [("smp1", 1), ("smp2", 2), ("smp4", 4), ("smp8", 8)] {
            assert_eq!(
                cpu_count_for(profile).unwrap_or_else(|e| panic!("{profile}: {e}")),
                expected,
                "{profile} resolved to the wrong CPU count"
            );
        }
    }

    #[test]
    fn an_unknown_profile_is_an_error_not_a_default() {
        assert!(cpu_count_for("does-not-exist").is_err());
    }

    #[test]
    fn unpinned_matrix_entry_uses_the_derived_profile_budget() {
        let profile = crate::machine::load_profile("smp8").expect("smp8 profile");
        let mut config = crate::qemu::QemuConfig::default();
        config.apply_profile(&profile);
        assert!(config.timeout_secs.is_none());
        let derived = config.budget();
        assert!(
            derived.total.as_secs() > DEFAULT_MATRIX_TIMEOUT_SECS,
            "derived smp8 total {}s should exceed the historical 120s pin",
            derived.total.as_secs()
        );
        assert!(derived.per_test > std::time::Duration::ZERO);
    }

    #[test]
    fn pinned_matrix_timeout_does_not_extend_with_observed_tests() {
        let profile = crate::machine::load_profile("smp8").expect("smp8 profile");
        let mut config = crate::qemu::QemuConfig::default();
        config.apply_profile(&profile);
        config.timeout_secs = Some(DEFAULT_MATRIX_TIMEOUT_SECS);
        let pinned = config.budget();
        assert_eq!(pinned.total.as_secs(), DEFAULT_MATRIX_TIMEOUT_SECS);
        assert_eq!(
            pinned.total_for(200).as_secs(),
            DEFAULT_MATRIX_TIMEOUT_SECS,
            "a pinned total must not grow with observed tests"
        );
        assert!(pinned.inactivity <= pinned.total);
        assert!(pinned.per_test.is_zero());
    }

    #[test]
    fn virtio_pc_profile_derives_a_progress_aware_budget() {
        let profile = crate::machine::load_profile("virtio").expect("virtio profile");
        assert_eq!(profile.machine, "pc");
        assert_eq!(profile.cpus, 2);
        let mut config = crate::qemu::QemuConfig::default();
        config.apply_profile(&profile);
        let budget = config.budget();
        assert!(budget.per_test > std::time::Duration::ZERO);
        assert!(budget.total.as_secs() >= crate::timeout::MIN_TOTAL_SECS);
        let extended = budget.total_for(137);
        assert!(
            extended >= budget.total,
            "progress-aware total must not shrink"
        );
    }

    #[test]
    fn matrix_failures_are_detected() {
        // No runs were executed, so a synthetic "matrix" is enough to prove the
        // aggregation logic that the printed summary relies on.
        assert!(!matrix_has_failures(&[]));

        let passing = MatrixResult {
            entry: SmpMatrixEntry {
                profile: "smp1",
                description: "Uniprocessor boot",
            },
            cpus: 1,
            report: TestReport::default(),
        };
        // A default report has no results, so it cannot validate.
        assert!(!passing.passed());
        assert!(matrix_has_failures(std::slice::from_ref(&passing)));
    }
}
