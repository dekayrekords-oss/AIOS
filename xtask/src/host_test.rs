//! `cargo xtask host-test`: every host-side suite, each behind a zero-test gate.
//!
//! `cargo test` exits 0 when a filter matches nothing, when a test binary
//! contributes no tests, or when the suite was never built. A green CI job can
//! therefore mean "zero tests executed", which is worse than a red one because
//! it looks like evidence.
//!
//! This subcommand runs each suite in `HOST_SUITES` separately, parses the
//! `test result:` lines of that run, and fails unless the run passed at least
//! `min` tests. Running them separately is what makes the gate per suite: the
//! six manifests together print eleven `test result:` lines and several of
//! those legitimately report zero — a lib binary with no unit tests, a crate
//! with no doc tests — so the only honest unit of account is one cargo run.
//! Aggregated, a deleted suite is invisible: 550 healthy xtask tests cover for
//! a storage crate that suddenly runs nothing. That is the hole `make test` had
//! while it invoked bare `cargo test` once per crate.
//!
//! Locally and in CI the same command runs, so both produce the same
//! accounting, which is also written to `target/host-test-summary.txt`: the
//! totals first, one line per suite under it.
//!
//! The parsing and the gate are pure (`summarize`, `evaluate`, `merge`) and are
//! unit tested against fabricated cargo output, so the guarantee "zero tests
//! cannot pass" is itself covered by a test. And the suite list is asserted
//! rather than eyeballed, so a workspace member that arrives without a gated
//! suite is a red run.

use std::path::{Path, PathBuf};
use std::process::Command;

/// Default minimum number of passing tests for one suite to count.
pub const DEFAULT_MIN_PASSED: usize = 1;

/// One host-side test harness: a label for the report and the manifest that
/// owns it. The label is the package name, because that is what a reader looks
/// for; the directory is not always it (`tools/mkdisk` publishes `aios-mkdisk`).
#[derive(Debug, Clone, Copy)]
pub struct Suite {
    pub label: &'static str,
    /// Manifest path relative to the repository root.
    pub manifest: &'static str,
}

/// Every std test harness in the workspace. The UEFI kernel has none and is
/// exempted below; a member that is neither listed here nor exempt fails
/// `every_member_has_a_suite`, which is the structural half of this gate.
pub const HOST_SUITES: &[Suite] = &[
    Suite {
        label: "xtask",
        manifest: "xtask/Cargo.toml",
    },
    Suite {
        label: "aios-mm-heap",
        manifest: "kernel/mm-heap/Cargo.toml",
    },
    Suite {
        label: "aios-text-render",
        manifest: "desktop/text/Cargo.toml",
    },
    Suite {
        label: "aios-mkdisk",
        manifest: "tools/mkdisk/Cargo.toml",
    },
    Suite {
        label: "aios-cache-model",
        manifest: "tools/cache-model/Cargo.toml",
    },
    Suite {
        label: "aios-virtio-block",
        manifest: "drivers/virtio-block/Cargo.toml",
    },
    Suite {
        label: "aios-ps2kbd",
        manifest: "drivers/ps2kbd/Cargo.toml",
    },
    Suite {
        label: "aios-storage-block",
        manifest: "storage/block/Cargo.toml",
    },
    Suite {
        label: "aios-vfs",
        manifest: "storage/vfs/Cargo.toml",
    },
    Suite {
        label: "aios-fatfs",
        manifest: "storage/fatfs/Cargo.toml",
    },
    Suite {
        label: "aios-exfat",
        manifest: "storage/exfat/Cargo.toml",
    },
    Suite {
        label: "aios-decision-contracts",
        manifest: "system/decision-engine/contracts/Cargo.toml",
    },
    Suite {
        label: "aios-bus",
        manifest: "sdk/bus/Cargo.toml",
    },
    Suite {
        label: "m1_infer",
        manifest: "sdk/m1_infer/Cargo.toml",
    },
    Suite {
        label: "aios-gguf",
        manifest: "sdk/m2_gguf/Cargo.toml",
    },
];

/// Workspace members with no std test harness, each with its reason.
///
/// The freestanding user programs join the kernel here. They used to be invisible
/// to this gate because they lived in a nested `user/` workspace, so the root
/// member list never named them. One root workspace now names all 23, and they
/// genuinely have no `#[test]`: they are `no_std` position-dependent ET_EXEC
/// binaries linked for `x86_64-unknown-none` with a custom linker script, so
/// `cargo test` cannot build a test harness for them. Exempting them with a
/// reason keeps `every_member_has_a_suite` honest -- a program added tomorrow is
/// still refused unless it is listed here or gated.
#[cfg(test)]
const NON_HOST_MEMBERS: &[(&str, &str)] = &[
    ("kernel", "no std test harness under UEFI"),
    (
        "user",
        "freestanding user programs: no_std ET_EXEC binaries for x86_64-unknown-none, no std test harness",
    ),
];

/// Whether a workspace member is exempt from the host-suite gate.
///
/// Test-only, like the table it reads: `every_member_has_a_suite` is the only
/// consumer, so a non-`cfg(test)` declaration would make this dead code in the
/// `xtask` binary.
///
/// An exemption matches the member exactly, or any member below it as a
/// directory, so one entry can cover a family (`user` -> all 23 programs).
#[cfg(test)]
fn is_exempt(member: &str) -> bool {
    if is_gated(member) {
        // A gated crate is never also exempt. `kernel/mm-heap` sits below the
        // exempted `kernel` directory but has a real host suite, so without this
        // it would be counted twice and the accounting assertion would fire.
        return false;
    }
    NON_HOST_MEMBERS
        .iter()
        .any(|(m, _)| *m == member || member.starts_with(&format!("{m}/")))
}

/// Whether a workspace member has a gated host suite.
#[cfg(test)]
fn is_gated(member: &str) -> bool {
    HOST_SUITES
        .iter()
        .any(|s| s.manifest.trim_end_matches("/Cargo.toml") == member)
}

/// What a `cargo test` run reported.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Summary {
    /// Number of `test result:` lines (one per test binary).
    pub suites: usize,
    pub passed: usize,
    pub failed: usize,
    pub ignored: usize,
}

impl Summary {
    /// One-line accounting, stable across hosts so local and CI runs can be
    /// compared directly.
    pub fn accounting(&self) -> String {
        format!(
            "suites={} passed={} failed={} ignored={}",
            self.suites, self.passed, self.failed, self.ignored
        )
    }
}

/// Add up the runs one report covers.
pub fn merge(summaries: &[Summary]) -> Summary {
    summaries.iter().fold(Summary::default(), |mut acc, s| {
        acc.suites += s.suites;
        acc.passed += s.passed;
        acc.failed += s.failed;
        acc.ignored += s.ignored;
        acc
    })
}

/// Parse the `test result:` lines of a `cargo test` run.
///
/// Only lines that start with `test result:` are considered; everything else
/// (compiler output, `running N tests`, warnings) is ignored.
pub fn summarize(output: &str) -> Summary {
    let mut summary = Summary::default();

    for line in output.lines() {
        let line = line.trim();
        if !line.starts_with("test result:") {
            continue;
        }
        summary.suites += 1;

        // Totals arrive as "<count> <name>" pairs, e.g. `165 passed;`. The
        // trailing punctuation is stripped, then each number is attributed to
        // the name that follows it.
        let mut pending: Option<usize> = None;
        for field in line.split_whitespace() {
            let field = field.trim_end_matches([';', '.', ',', ':']);
            if let Ok(value) = field.parse::<usize>() {
                pending = Some(value);
                continue;
            }
            match field {
                "passed" => summary.passed += pending.take().unwrap_or(0),
                "failed" => summary.failed += pending.take().unwrap_or(0),
                "ignored" => summary.ignored += pending.take().unwrap_or(0),
                _ => pending = None,
            }
        }
    }

    summary
}

/// Apply the gate to a parsed run.
///
/// `cargo_status` is the exit status of `cargo test` itself: a non-zero status
/// is a failure regardless of what the summary says.
pub fn evaluate(output: &str, cargo_status: i32, min_passed: usize) -> Result<Summary, String> {
    if cargo_status != 0 {
        return Err(format!("cargo test exited with status {cargo_status}"));
    }

    let summary = summarize(output);

    if summary.suites == 0 {
        return Err("no `test result:` line in the output: the suite did not run".to_string());
    }
    if summary.failed > 0 {
        return Err(format!(
            "{} test(s) failed ({})",
            summary.failed,
            summary.accounting()
        ));
    }
    if summary.passed < min_passed {
        // Two different holes, and the message has to say which: a suite that
        // ran nothing at all, and a suite that ran too few to clear a floor
        // that is now set per suite rather than across the run.
        let why = if summary.passed == 0 {
            "a suite that runs nothing must not be green"
        } else {
            "the floor is per suite, so a healthy suite cannot cover for this one"
        };
        return Err(format!(
            "only {} test(s) passed, at least {min_passed} are required ({}) — {why}",
            summary.passed,
            summary.accounting()
        ));
    }

    Ok(summary)
}

/// One suite's outcome: what it reported, or the reason it does not count.
///
/// The label belongs to the verdict rather than to the message, because one
/// failing manifest has to be identifiable from its line alone while the other
/// five may be perfectly healthy in the same run.
#[derive(Debug)]
pub struct SuiteResult {
    pub label: String,
    pub outcome: Result<Summary, String>,
}

impl SuiteResult {
    /// One line of the report, so a run states all its verdicts rather than
    /// stopping at the first empty suite.
    pub fn describe(&self) -> String {
        match &self.outcome {
            Ok(summary) => format!("{}: OK - {}", self.label, summary.accounting()),
            Err(e) => format!("{}: FAIL - {e}", self.label),
        }
    }
}

/// Where the accounting is recorded so CI and local runs can be compared.
pub fn summary_path() -> PathBuf {
    crate::build::project_root()
        .join("target")
        .join("host-test-summary.txt")
}

/// The summaries of the suites that reported something, in list order.
fn passed(results: &[SuiteResult]) -> Vec<Summary> {
    results
        .iter()
        .filter_map(|r| r.outcome.as_ref().ok().copied())
        .collect()
}

/// The accounting body: totals on the first line, then one line per suite.
///
/// The first line keeps the shape the file has always led with, so anything
/// reading just that line — CI's `cat` step, a diff against a previous run —
/// still reads the same thing.
pub fn report(results: &[SuiteResult]) -> String {
    let mut out = vec![merge(&passed(results)).accounting()];
    out.extend(results.iter().map(|r| r.describe()));
    out.push(String::new());
    out.join("\n")
}

/// Record the accounting of a run.
pub fn write_report(path: &Path, body: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, body)
}

/// Run every host suite and gate each one on its own output.
///
/// Each suite runs even when an earlier one failed, so one pass states every
/// hole there is. `failures` turns the verdicts into a run result.
pub fn run_all(min_passed: usize, extra: &[String]) -> Vec<SuiteResult> {
    let cargo = std::env::var("AIOS_CARGO").unwrap_or_else(|_| "cargo".to_string());
    let root = crate::build::project_root();
    HOST_SUITES
        .iter()
        .map(|suite| {
            run_one(
                &cargo,
                &root.join(suite.manifest),
                suite.label,
                min_passed,
                extra,
            )
        })
        .collect()
}

fn run_one(
    cargo: &str,
    manifest: &Path,
    label: &str,
    min_passed: usize,
    extra: &[String],
) -> SuiteResult {
    let mut command = Command::new(cargo);
    command
        .arg("test")
        .arg("--release")
        .arg("--manifest-path")
        .arg(manifest);
    for arg in extra {
        command.arg(arg);
    }

    let outcome = match command.output() {
        Err(e) => Err(format!(
            "could not run `{cargo} test --manifest-path {}` \
             (set AIOS_CARGO to override): {e}",
            manifest.display()
        )),
        Ok(output) => {
            // The suite's own output is the evidence; echo it verbatim.
            print!("{}", String::from_utf8_lossy(&output.stdout));
            eprint!("{}", String::from_utf8_lossy(&output.stderr));
            let combined = format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            evaluate(&combined, output.status.code().unwrap_or(-1), min_passed)
        }
    };

    SuiteResult {
        label: label.to_string(),
        outcome,
    }
}

/// The verdicts that are not OK, as one message naming each suite.
pub fn failures(results: &[SuiteResult]) -> Option<String> {
    let bad: Vec<&SuiteResult> = results.iter().filter(|r| r.outcome.is_err()).collect();
    if bad.is_empty() {
        return None;
    }
    let labels: Vec<&str> = bad.iter().map(|r| r.label.as_str()).collect();
    Some(format!(
        "{} of {} suites failed: {}",
        labels.len(),
        results.len(),
        labels.join(", ")
    ))
}

/// The totals of the suites that reported something.
pub fn totals(results: &[SuiteResult]) -> Summary {
    merge(&passed(results))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ONE_SUITE: &str = "\
   Compiling xtask v0.1.0
    Finished `release` profile

running 165 tests
test audit_tests::a ... ok
test protocol::tests::b ... ok

test result: ok. 165 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.60s
";

    const TWO_SUITES: &str = "\
running 0 tests

test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s


running 165 tests

test result: ok. 165 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.60s
";

    const ZERO_TESTS: &str = "\
   Compiling xtask v0.1.0
    Finished `release` profile

running 0 tests

test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
";

    const NO_RESULT_LINE: &str = "\
   Compiling xtask v0.1.0
error: could not compile `xtask`
";

    const FAILING: &str = "\
running 3 tests
test a ... ok
test b ... FAILED

test result: FAILED. 1 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s
";

    fn result(label: &str, output: &str) -> SuiteResult {
        SuiteResult {
            label: label.to_string(),
            outcome: evaluate(output, 0, DEFAULT_MIN_PASSED),
        }
    }

    #[test]
    fn summarize_counts_every_suite() {
        let summary = summarize(ONE_SUITE);
        assert_eq!(summary.suites, 1);
        assert_eq!(summary.passed, 165);
        assert_eq!(summary.failed, 0);
        assert_eq!(summary.ignored, 1);

        let summary = summarize(TWO_SUITES);
        assert_eq!(summary.suites, 2);
        assert_eq!(summary.passed, 165);
        assert_eq!(summary.ignored, 1);
    }

    #[test]
    fn summarize_of_empty_output_is_zero() {
        assert_eq!(summarize(""), Summary::default());
        assert_eq!(summarize("running 3 tests\n"), Summary::default());
    }

    #[test]
    fn a_healthy_run_passes_the_gate() {
        let summary = evaluate(ONE_SUITE, 0, DEFAULT_MIN_PASSED).expect("should pass");
        assert_eq!(summary.passed, 165);
    }

    /// The whole point: a run that executed nothing must be a failure, even
    /// though `cargo test` itself exits 0.
    #[test]
    fn zero_tests_cannot_pass() {
        let err = evaluate(ZERO_TESTS, 0, DEFAULT_MIN_PASSED).unwrap_err();
        assert!(err.contains("only 0 test(s) passed"), "unexpected: {err}");
        assert!(err.contains("must not be green"), "unexpected: {err}");
    }

    /// A filter that matches nothing is the same trap as an empty suite.
    #[test]
    fn a_filter_matching_nothing_cannot_pass() {
        const FILTERED_OUT: &str = "\
running 0 tests

test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 165 filtered out; finished in 0.00s
";
        let err = evaluate(FILTERED_OUT, 0, DEFAULT_MIN_PASSED).unwrap_err();
        assert!(err.contains("only 0 test(s) passed"), "unexpected: {err}");
    }

    /// No `test result:` line at all means the suite never ran — which must
    /// not be mistaken for a good run either.
    #[test]
    fn a_run_without_a_result_line_cannot_pass() {
        let err = evaluate(NO_RESULT_LINE, 0, DEFAULT_MIN_PASSED).unwrap_err();
        assert!(err.contains("did not run"), "unexpected: {err}");
    }

    #[test]
    fn a_non_zero_cargo_status_fails_first() {
        let err = evaluate(ONE_SUITE, 101, DEFAULT_MIN_PASSED).unwrap_err();
        assert!(err.contains("exited with status 101"), "unexpected: {err}");
    }

    #[test]
    fn failures_are_reported_even_when_some_tests_passed() {
        let err = evaluate(FAILING, 0, DEFAULT_MIN_PASSED).unwrap_err();
        assert!(err.contains("2 test(s) failed"), "unexpected: {err}");
    }

    #[test]
    fn the_minimum_is_configurable() {
        assert!(evaluate(ONE_SUITE, 0, 165).is_ok());
        assert!(evaluate(ONE_SUITE, 0, 166).is_err());
        assert!(evaluate(TWO_SUITES, 0, 165).is_ok());
    }

    #[test]
    fn accounting_is_stable() {
        let a = summarize(ONE_SUITE).accounting();
        let b = summarize(ONE_SUITE).accounting();
        assert_eq!(a, b);
        assert_eq!(a, "suites=1 passed=165 failed=0 ignored=1");
    }

    /// A suite that ran too few is a different hole than one that ran nothing,
    /// and the message says which. `--min` used to be a whole-run floor; per
    /// suite it also catches a crate that shrinks without emptying.
    #[test]
    fn a_floor_miss_names_the_floor() {
        const FIVE_TESTS: &str = "\
running 5 tests

test result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.03s
";
        assert!(evaluate(FIVE_TESTS, 0, DEFAULT_MIN_PASSED).is_ok());
        let err = evaluate(FIVE_TESTS, 0, 30).unwrap_err();
        assert!(err.contains("only 5 test(s) passed, at least 30"), "{err}");
        assert!(err.contains("the floor is per suite"), "{err}");
        assert!(!err.contains("runs nothing"), "{err}");
    }

    /// A verdict has to name the suite it judges, and name it once. A run of
    /// six where the message said only "0 tests passed" would not say which
    /// crate went empty, and a label printed twice reads like two failures.
    #[test]
    fn a_verdict_names_its_suite_once() {
        let failed = result("aios-fatfs", ZERO_TESTS).describe();
        assert!(failed.starts_with("aios-fatfs: FAIL - "), "{failed}");
        assert!(failed.contains("must not be green"), "{failed}");
        assert_eq!(failed.matches("aios-fatfs").count(), 1, "{failed}");

        let ok = result("xtask", ONE_SUITE).describe();
        assert_eq!(ok, "xtask: OK - suites=1 passed=165 failed=0 ignored=1");
    }

    /// The hole this closes: summed over manifests, a healthy suite covers for
    /// one that runs nothing. Only the per-suite gate sees it, and it sees it
    /// by name.
    #[test]
    fn one_full_suite_does_not_cover_for_an_empty_one() {
        assert!(
            evaluate(TWO_SUITES, 0, DEFAULT_MIN_PASSED).is_ok(),
            "the aggregate gate is the one being replaced: it passes"
        );

        let results = vec![result("xtask", ONE_SUITE), result("aios-vfs", ZERO_TESTS)];
        let failed = failures(&results).expect("the empty suite must fail the run");
        assert!(
            failed.contains("1 of 2 suites failed"),
            "unexpected: {failed}"
        );
        assert!(failed.contains("aios-vfs"), "unexpected: {failed}");
        assert!(!failed.contains("xtask,"), "unexpected: {failed}");
        assert_eq!(totals(&results).passed, 165);
    }

    /// Every verdict survives to the report, because a run that stops at the
    /// first empty suite reports one hole when there are three.
    #[test]
    fn all_failures_are_reported_not_just_the_first() {
        let results = vec![
            result("xtask", ONE_SUITE),
            result("aios-vfs", ZERO_TESTS),
            result("aios-fatfs", NO_RESULT_LINE),
            result("aios-mkdisk", FAILING),
        ];
        let failed = failures(&results).expect("three suites failed");
        assert!(
            failed.contains("3 of 4 suites failed"),
            "unexpected: {failed}"
        );
        let lines = report(&results);
        assert_eq!(
            lines
                .lines()
                .filter(|line| line.contains(": FAIL - "))
                .count(),
            3,
            "{lines}"
        );
    }

    #[test]
    fn the_report_leads_with_the_totals_line() {
        let results = vec![
            result("xtask", ONE_SUITE),
            result("aios-mkdisk", TWO_SUITES),
        ];
        let lines = report(&results);
        let first = lines.lines().next().expect("report is not empty");
        assert_eq!(first, "suites=3 passed=330 failed=0 ignored=2");
        assert!(
            lines.contains("xtask: OK - suites=1 passed=165 failed=0 ignored=1"),
            "{lines}"
        );
    }

    #[test]
    fn merged_totals_add_up() {
        let merged = merge(&[
            summarize(ONE_SUITE),
            summarize(TWO_SUITES),
            Summary::default(),
        ]);
        assert_eq!(merged.suites, 3);
        assert_eq!(merged.passed, 330);
        assert_eq!(merged.ignored, 2);
        assert_eq!(merge(&[]), Summary::default());
    }

    /// Each entry has to point at a real manifest that publishes the name the
    /// report will print, and no manifest may be listed twice.
    #[test]
    fn the_suite_list_is_well_formed() {
        let mut seen = std::collections::HashSet::new();
        for suite in HOST_SUITES {
            assert!(seen.insert(suite.manifest), "{} listed twice", suite.label);
            assert!(
                suite.manifest.ends_with("/Cargo.toml"),
                "{} points at {}",
                suite.label,
                suite.manifest
            );
            let path = crate::build::project_root().join(suite.manifest);
            let toml = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
            assert!(
                toml.contains(&format!("name = \"{}\"", suite.label)),
                "{} does not publish {}",
                path.display(),
                suite.label
            );
        }
    }

    /// The structural half: every workspace member is either a gated host suite
    /// or is named as exempt with a reason. A crate added tomorrow with tests
    /// and no entry here is a red run, not an unmeasured one.
    #[test]
    fn every_member_has_a_suite() {
        let root = crate::build::project_root();
        let toml = std::fs::read_to_string(root.join("Cargo.toml")).expect("root Cargo.toml");
        let members = workspace_members(&toml).expect("no members list in root Cargo.toml");
        assert!(!members.is_empty(), "parsed no members");
        for member in &members {
            let gated = HOST_SUITES
                .iter()
                .any(|s| s.manifest == format!("{member}/Cargo.toml"));
            // A member may be exempt by exact path or, for the freestanding user
            // programs, by its directory under `user/`: the root list names each
            // program individually and there are 23 of them.
            let exempt = is_exempt(member);
            assert!(
                gated || exempt,
                "workspace member {member} is neither a gated suite nor an exemption"
            );
        }
        for suite in HOST_SUITES {
            let member = suite.manifest.trim_end_matches("/Cargo.toml");
            assert!(
                members.iter().any(|m| m == member),
                "{} is gated but not a workspace member",
                suite.label
            );
        }
        // Every member is accounted for exactly once. Counted by classification
        // rather than by adding the exemption table's length, because one
        // exemption ("user") covers all 23 freestanding programs; asserting
        // `len == suites + exemptions` would demand 23 separate entries.
        let exempt_count = members.iter().filter(|m| is_exempt(m)).count();
        let gated_count = members.iter().filter(|m| is_gated(m)).count();
        assert_eq!(
            gated_count + exempt_count,
            members.len(),
            "a workspace member was counted as neither gated nor exempt"
        );
        assert_eq!(
            gated_count,
            HOST_SUITES.len(),
            "a gated suite does not correspond to exactly one workspace member"
        );
    }

    /// The `members = [...]` array of the root manifest, as written today: one
    /// list of quoted paths, no nesting.
    fn workspace_members(toml: &str) -> Option<Vec<String>> {
        let start = toml.find("members = [")? + "members = [".len();
        let end = toml[start..].find(']')?;
        Some(
            toml[start..start + end]
                .split(',')
                .map(|item| item.trim().trim_matches('"'))
                .filter(|item| !item.is_empty())
                .map(String::from)
                .collect(),
        )
    }
}
