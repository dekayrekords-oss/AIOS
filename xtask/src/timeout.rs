//! Wall-clock budgets for a guest run.
//!
//! The suite used to be budgeted with a flat 30-second constant, which is
//! shorter than a healthy 47-test run under TCG: the suite was killed at
//! ~21/47 tests and reported as a timeout, identically to a genuinely hung
//! guest. Two different failures produced the same verdict, so the verdict was
//! useless.
//!
//! This module replaces the constant with a **derived** budget plus a second,
//! progress-aware clock:
//!
//! * [`TimeoutBudget::total`] — the backstop. Derived from the number of tests
//!   the suite is expected to contain, a per-test allowance, a boot allowance
//!   and a per-vCPU slowdown factor, then clamped to
//!   [`MIN_TOTAL_SECS`]..[`MAX_TOTAL_SECS`]. It only fires for a guest that has
//!   run out of road entirely.
//! * [`TimeoutBudget::inactivity`] — the diagnostic clock. It is reset by any
//!   progress on the serial log (new bytes, not only new markers) and fires far
//!   earlier than the total, so a silent guest is reported while the evidence
//!   is still on screen instead of half an hour later.
//!
//! A slow-but-progressing guest therefore keeps its budget as long as it keeps
//! talking; a hung guest does not. `total` is additionally extended as markers
//! arrive ([`TimeoutBudget::total_for`]), so a suite that turns out to be
//! larger than expected is not failed for being larger than expected.
//!
//! Everything here is pure arithmetic over [`BudgetInputs`]: no I/O, no clock,
//! so the model is unit tested directly (see the tests at the bottom) instead
//! of being validated by waiting for real timeouts on real hardware.

use std::time::Duration;

/// Smallest total budget the model will ever hand out.
///
/// Even a suite with no declared tests has to boot firmware, OVMF, and a
/// kernel, so there is a cost that does not scale with the test count.
pub const MIN_TOTAL_SECS: u64 = 300;
/// Largest total budget: half an hour, which is also the point past which a CI
/// job is being cancelled by something else anyway.
pub const MAX_TOTAL_SECS: u64 = 1800;
/// Smallest inactivity budget. A single test can legitimately take a while
/// (timer loops, churn tests), so this must stay comfortably above the slowest
/// observed inter-marker gap; 90s is ~18x the measured worst case on a TCG host.
pub const MIN_INACTIVITY_SECS: u64 = 90;
/// Largest inactivity budget: ten minutes of total silence is a hang, not a
/// slow host.
pub const MAX_INACTIVITY_SECS: u64 = 600;

/// Seconds of budget granted per test in the suite.
///
/// Measured baseline: the 47-test suite completes in ~45s wall clock on this
/// host (a fast Apple Silicon TCG host), i.e. ~0.7s of guest time per test.
/// The default grants ~5.7x that, which is what buys a slower TCG host
/// (shared CI runner, 3-5x slower) the same verdict.
pub const DEFAULT_PER_TEST_SECS: f64 = 4.0;
/// Seconds granted for firmware + kernel boot, before any test runs.
pub const DEFAULT_BOOT_SECS: f64 = 40.0;
/// Test count assumed when neither the machine profile nor the environment
/// declares one.
///
/// This is a *starting* budget, not an estimate of the suite, and it is
/// deliberately **smaller** than it. The suite's size is a measured fact and it
/// moves: on this candidate's `minimal` boot the guest emits **227** unique
/// `[TEST:BEGIN]` markers, counted with
/// `grep -o '\[TEST:BEGIN\] [a-zA-Z0-9_.-]*' serial.log | sort -u | wc -l` over
/// `artifacts/qoder-integ-20260925/serial-minimal-ebf397c.log`. The 20260922 lane
/// this constant came from measured 216 the same way over its own preserved log,
/// and 212 at 530be07, 214 at 541f360, 215 at e1147d4 -- one per registered
/// case. The 11-marker difference on this candidate is additive and checkable by
/// `comm` over the two name sets: `apic`, four `filecmd.*`, four `multicore.*`
/// (`no_duplicate_execution`, `shared_free_refusals_final`,
/// `shared_unmap_postcondition`, `tlb_unmap_reuse_seq_stress`) and two
/// `serial.tx_refusals_*`, with **no marker removed** -- which is what makes the
/// count a growth figure rather than a re-labelling. Nothing gates on it, which
/// is the point of the next sentence, and the host's `xtask` suites have their
/// own clock. The reason a small number is safe is [`TimeoutBudget::total_for`]
/// -- every test the run actually starts buys its own allowance, so a suite
/// longer than assumed extends its own deadline instead of being killed for
/// being long. Measured on this candidate's `minimal` run: 227 tests,
/// `run_elapsed_secs=48.5`, against the [`MIN_TOTAL_SECS`] floor of 300 that the
/// starting budget clamps to -- so the assumed 64 is not what the run came near.
///
/// At the built-in allowances 64 tests derive `(40 + 64*4)s = 296s`, which is
/// below [`MIN_TOTAL_SECS`], so on a single vCPU the floor sets the starting
/// total and this constant does not. Raising it would only grant more slack to
/// a boot that never emits a marker -- the case the inactivity clock, not the
/// total, is meant to catch.
pub const DEFAULT_EXPECTED_TESTS: u32 = 64;
/// How many tests' worth of silence counts as "still working".
pub const IDLE_SLACK_TESTS: f64 = 12.0;
/// Multiple of the slowest observed test that counts as "still working".
///
/// A suite whose slowest test takes 18s cannot be declared hung at 20s of
/// silence: the next test may simply be the slow one.
pub const INACTIVITY_SLACK: u32 = 4;
/// Boot allowance counted towards the *inactivity* budget, capped so a huge
/// boot allowance cannot turn the inactivity clock into the total clock.
pub const IDLE_BOOT_CAP_SECS: f64 = 60.0;
/// Extra slowdown charged per additional vCPU: TCG emulation of N vCPUs costs
/// more host time than one, and the whole suite is paced by the slowest vCPU.
pub const CPU_SLOWDOWN_PER_CPU: f64 = 0.25;

/// Environment override for [`DEFAULT_PER_TEST_SECS`].
pub const PER_TEST_ENV: &str = "AIOS_TEST_ALLOWANCE_SECS";
/// Environment override for [`DEFAULT_BOOT_SECS`].
pub const BOOT_ENV: &str = "AIOS_BOOT_ALLOWANCE_SECS";
/// Environment override for [`DEFAULT_EXPECTED_TESTS`].
pub const EXPECTED_TESTS_ENV: &str = "AIOS_EXPECTED_TESTS";
/// Environment override pinning the inactivity budget directly.
pub const INACTIVITY_ENV: &str = "AIOS_INACTIVITY_SECS";

/// Everything the budget is derived from.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BudgetInputs {
    /// How many tests the suite is expected to contain.
    pub expected_tests: u32,
    /// vCPU count of the guest.
    pub cpus: u32,
    /// Seconds of budget per test.
    pub per_test_secs: f64,
    /// Seconds of budget for boot, before the first test.
    pub boot_secs: f64,
}

impl BudgetInputs {
    /// Inputs for a guest with `cpus` vCPUs and `expected_tests` tests, using
    /// the built-in allowances.
    pub fn new(cpus: u32, expected_tests: u32) -> Self {
        Self {
            expected_tests,
            cpus,
            per_test_secs: DEFAULT_PER_TEST_SECS,
            boot_secs: DEFAULT_BOOT_SECS,
        }
    }

    /// Inputs with the allowances overridden from the environment.
    ///
    /// A malformed or nonsensical value falls back to the default rather than
    /// producing a zero-second budget: an operator who typos
    /// `AIOS_TEST_ALLOWANCE_SECS=abc` must not get a suite that fails instantly.
    pub fn from_env(cpus: u32, expected_tests: u32) -> Self {
        let mut inputs = Self::new(cpus, expected_tests);
        if let Some(value) = env_f64(PER_TEST_ENV) {
            inputs.per_test_secs = value;
        }
        if let Some(value) = env_f64(BOOT_ENV) {
            inputs.boot_secs = value;
        }
        if let Some(value) = env_u32(EXPECTED_TESTS_ENV) {
            inputs.expected_tests = value;
        }
        inputs
    }

    /// Guest slowdown caused by emulation width: 1 vCPU is 1.0, 4 is 1.75,
    /// 8 is 2.75.
    pub fn cpu_factor(&self) -> f64 {
        let cpus = if self.cpus == 0 {
            1.0
        } else {
            self.cpus as f64
        };
        1.0 + CPU_SLOWDOWN_PER_CPU * (cpus - 1.0)
    }

    fn per_test(&self) -> f64 {
        positive(self.per_test_secs, DEFAULT_PER_TEST_SECS)
    }

    fn boot(&self) -> f64 {
        positive(self.boot_secs, DEFAULT_BOOT_SECS)
    }
}

/// A run's wall-clock budget: a total backstop and a shorter inactivity clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimeoutBudget {
    /// Total wall clock the run may consume.
    pub total: Duration,
    /// Longest the guest may stay silent before it is declared hung.
    pub inactivity: Duration,
    /// Per-test allowance used to extend `total` as tests are observed.
    pub per_test: Duration,
    /// Boot allowance used to extend `total` as tests are observed.
    pub boot: Duration,
    /// Test count the total was derived from.
    pub expected_tests: u32,
}

impl TimeoutBudget {
    /// Derive a budget from `inputs`, clamped to the floor/ceiling pair.
    pub fn derive(inputs: &BudgetInputs) -> Self {
        let cpu_factor = inputs.cpu_factor();
        let total = clamp_secs(
            (inputs.boot() + inputs.per_test() * inputs.expected_tests as f64) * cpu_factor,
            MIN_TOTAL_SECS as f64,
            MAX_TOTAL_SECS as f64,
        );
        let inactivity = env_duration(INACTIVITY_ENV).unwrap_or_else(|| {
            clamp_secs(
                (inputs.boot().min(IDLE_BOOT_CAP_SECS) + inputs.per_test() * IDLE_SLACK_TESTS)
                    * cpu_factor,
                MIN_INACTIVITY_SECS as f64,
                MAX_INACTIVITY_SECS as f64,
            )
        });
        Self {
            total,
            inactivity: inactivity.min(total),
            per_test: secs(inputs.per_test()),
            boot: secs(inputs.boot()),
            expected_tests: inputs.expected_tests,
        }
    }

    /// A budget whose total was pinned by the operator (`--timeout SECS`, or
    /// `AIOS_QEMU_TIMEOUT`).
    ///
    /// The pin is honoured exactly for the total — an operator who asks for 15
    /// seconds gets 15 seconds — but the inactivity clock is still derived, so
    /// even a pinned run is diagnosed as "silent" rather than merely "slow".
    /// The inactivity clock can never outlive a pinned total.
    ///
    /// The per-test/boot allowances are zeroed, which disables the growth rule
    /// ([`TimeoutBudget::total_for`]): a pin is a ceiling the operator chose,
    /// not a starting point the suite may extend.
    pub fn pinned(total_secs: u64, inputs: &BudgetInputs) -> Self {
        let derived = Self::derive(inputs);
        let total = clamp_secs(total_secs as f64, 1.0, MAX_TOTAL_SECS as f64);
        Self {
            total,
            inactivity: derived.inactivity.min(total),
            per_test: Duration::ZERO,
            boot: Duration::ZERO,
            expected_tests: derived.expected_tests,
        }
    }

    /// A budget for callers that only have a single number (the soak path).
    ///
    /// The inactivity clock equals the total, so progress-awareness is
    /// effectively off and the old "one number means one deadline" behaviour is
    /// preserved exactly.
    pub fn from_secs(total_secs: u64) -> Self {
        let total = clamp_secs(total_secs as f64, 1.0, MAX_TOTAL_SECS as f64);
        Self {
            total,
            inactivity: total,
            per_test: Duration::ZERO,
            boot: Duration::ZERO,
            expected_tests: 0,
        }
    }

    /// The inactivity budget for a run whose slowest finished test took
    /// `slowest_observed`.
    ///
    /// The base budget is a fixed allowance, but a suite that has *already
    /// shown* it can stay quiet for N seconds is not failed for going quiet for
    /// N seconds again: the slowest observed test is the only evidence-based
    /// measure of how long this suite, on this host, legitimately goes without
    /// a marker. A hung guest has no finished tests, so it gets the base
    /// budget and is still reported quickly — the rule only ever buys time for
    /// a guest with a track record of being slow.
    ///
    /// The result is always at least the base budget and never more than
    /// [`MAX_INACTIVITY_SECS`] or the total.
    pub fn inactivity_for(&self, slowest_observed: Duration) -> Duration {
        let scaled = slowest_observed.saturating_mul(INACTIVITY_SLACK);
        self.inactivity
            .max(scaled)
            .min(Duration::from_secs(MAX_INACTIVITY_SECS))
            .min(self.total)
    }

    /// The total budget for a run that has started `tests_started` tests.
    ///
    /// A suite that turns out to contain more tests than were declared is not
    /// failed for it: each observed test buys its own allowance, so the total
    /// only ever grows, and it stops growing at [`MAX_TOTAL_SECS`].
    ///
    /// Two asymmetries worth knowing before reading a timeout verdict:
    /// [`TimeoutBudget::derive`] scales the *base* total by the CPU slowdown
    /// factor but stores unscaled allowances, so growth past the base costs
    /// `per_test` seconds per test whatever the vCPU count. And a budget
    /// created by [`TimeoutBudget::pinned`] has zero allowances, which disables
    /// this rule entirely -- an operator pin is a ceiling, not a start.
    pub fn total_for(&self, tests_started: u64) -> Duration {
        if self.per_test.is_zero() {
            return self.total;
        }
        (self.boot + self.per_test * tests_started as u32)
            .max(self.total)
            .min(Duration::from_secs(MAX_TOTAL_SECS))
    }

    /// One-line description for run banners and reports.
    pub fn describe(&self) -> String {
        format!(
            "{}s total / {}s inactivity (base: {} tests x {}s; slides with progress to {}s cap)",
            self.total.as_secs(),
            self.inactivity.as_secs(),
            self.expected_tests,
            self.per_test.as_secs(),
            MAX_TOTAL_SECS,
        )
    }
}

/// Why a run was killed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeoutReason {
    /// The total budget ran out while the guest was still talking.
    Total,
    /// The guest stopped talking for longer than the inactivity budget.
    Inactivity,
}

impl TimeoutReason {
    /// One word, for reports and metadata.
    pub fn as_str(self) -> &'static str {
        match self {
            TimeoutReason::Total => "total",
            TimeoutReason::Inactivity => "inactivity",
        }
    }
}

fn secs(value: f64) -> Duration {
    if !value.is_finite() || value <= 0.0 {
        return Duration::ZERO;
    }
    Duration::from_secs_f64(value)
}

fn clamp_secs(value: f64, min: f64, max: f64) -> Duration {
    if !value.is_finite() {
        return Duration::from_secs(min as u64);
    }
    Duration::from_secs_f64(value.clamp(min, max))
}

fn positive(value: f64, fallback: f64) -> f64 {
    if value.is_finite() && value > 0.0 {
        value
    } else {
        fallback
    }
}

fn env_f64(name: &str) -> Option<f64> {
    let raw = std::env::var(name).ok()?;
    let parsed = raw.trim().parse::<f64>().ok()?;
    if parsed.is_finite() && parsed > 0.0 {
        Some(parsed)
    } else {
        None
    }
}

fn env_u32(name: &str) -> Option<u32> {
    let raw = std::env::var(name).ok()?;
    let parsed = raw.trim().parse::<u32>().ok()?;
    if parsed > 0 {
        Some(parsed)
    } else {
        None
    }
}

fn env_duration(name: &str) -> Option<Duration> {
    env_f64(name).map(secs)
}

#[cfg(test)]
mod tests {
    use super::*;

    // The tests mutate the environment, and `cargo test` runs tests in
    // parallel threads within one process, so every test that touches an env
    // var holds this mutex.
    use std::sync::Mutex;
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn inputs(tests: u32, cpus: u32) -> BudgetInputs {
        BudgetInputs::new(cpus, tests)
    }

    /// The regression this module exists for: a healthy 47-test suite must get
    /// more budget than the old flat 30s constant.
    #[test]
    fn a_47_test_suite_gets_far_more_than_the_old_constant() {
        let budget = TimeoutBudget::derive(&inputs(47, 1));
        assert!(
            budget.total.as_secs() > 30,
            "budget {}s must beat the old 30s constant",
            budget.total.as_secs()
        );
    }

    /// The floor: even an empty suite gets a boot's worth of clock.
    #[test]
    fn the_total_never_drops_below_the_floor() {
        let budget = TimeoutBudget::derive(&inputs(0, 1));
        assert_eq!(budget.total.as_secs(), MIN_TOTAL_SECS);

        let tiny = TimeoutBudget::derive(&BudgetInputs {
            expected_tests: 1,
            cpus: 1,
            per_test_secs: 0.001,
            boot_secs: 0.001,
        });
        assert_eq!(tiny.total.as_secs(), MIN_TOTAL_SECS);
    }

    /// The ceiling: a pathological suite cannot ask for an unbounded run.
    #[test]
    fn the_total_never_exceeds_the_ceiling() {
        let huge = TimeoutBudget::derive(&BudgetInputs {
            expected_tests: 100_000,
            cpus: 8,
            per_test_secs: 60.0,
            boot_secs: 60.0,
        });
        assert_eq!(huge.total.as_secs(), MAX_TOTAL_SECS);
    }

    /// What the assumed test count is and is not -- the claims in
    /// [`DEFAULT_EXPECTED_TESTS`]'s doc comment, as assertions.
    #[test]
    fn the_assumed_count_is_a_start_that_progress_outgrows() {
        let budget = TimeoutBudget::derive(&inputs(DEFAULT_EXPECTED_TESTS, 1));
        // 296s derived, so MIN_TOTAL_SECS is what the run starts with: the
        // assumption is not load-bearing on the default profile.
        assert_eq!(
            budget.total.as_secs(),
            MIN_TOTAL_SECS,
            "the assumption derives 296s, so the floor must set the start"
        );
        // A suite far longer than assumed buys its own way: at the 216 markers
        // this revision's minimal boot emits, the deadline is past the starting
        // one, and it stops at the cap.
        assert!(
            budget.total_for(216) > budget.total,
            "a progressing run must outgrow the starting budget"
        );
        assert_eq!(budget.total_for(10_000).as_secs(), MAX_TOTAL_SECS);
        // The banner must not let a reader think the base is the whole story.
        let line = budget.describe();
        assert!(line.contains("slides with progress"), "{line}");
        assert!(line.contains("cap"), "{line}");
    }

    /// The budget scales with the test count once above the floor.
    #[test]
    fn the_total_scales_with_the_test_count() {
        let small = TimeoutBudget::derive(&BudgetInputs {
            expected_tests: 200,
            cpus: 1,
            per_test_secs: DEFAULT_PER_TEST_SECS,
            boot_secs: DEFAULT_BOOT_SECS,
        });
        let large = TimeoutBudget::derive(&BudgetInputs {
            expected_tests: 400,
            cpus: 1,
            per_test_secs: DEFAULT_PER_TEST_SECS,
            boot_secs: DEFAULT_BOOT_SECS,
        });
        assert!(
            large.total > small.total,
            "{}s should exceed {}s",
            large.total.as_secs(),
            small.total.as_secs()
        );
    }

    /// The budget scales with the CPU count: TCG pays for every vCPU.
    #[test]
    fn the_total_scales_with_the_cpu_count() {
        // 200 tests keeps the derived total inside the ceiling for every
        // width, so the comparison is the model and not the clamp.
        let one = TimeoutBudget::derive(&inputs(200, 1));
        let four = TimeoutBudget::derive(&inputs(200, 4));
        let eight = TimeoutBudget::derive(&inputs(200, 8));
        assert!(four.total > one.total, "4 cpus must budget more than 1");
        assert!(eight.total > four.total, "8 cpus must budget more than 4");
        // 1 -> 1.0, 4 -> 1.75, 8 -> 2.75.
        assert_eq!(BudgetInputs::new(1, 1).cpu_factor(), 1.0);
        assert_eq!(BudgetInputs::new(4, 1).cpu_factor(), 1.75);
        assert_eq!(BudgetInputs::new(8, 1).cpu_factor(), 2.75);
        // A zero vCPU count is nonsense but must not produce a negative factor.
        assert_eq!(BudgetInputs::new(0, 1).cpu_factor(), 1.0);
    }

    /// The inactivity clock is always the shorter of the two, so a silent
    /// guest is reported long before the backstop expires.
    #[test]
    fn the_inactivity_clock_is_always_shorter_than_the_total() {
        for (tests, cpus) in [(0u32, 1u32), (47, 1), (47, 8), (400, 4)] {
            let budget = TimeoutBudget::derive(&inputs(tests, cpus));
            assert!(
                budget.inactivity <= budget.total,
                "{tests} tests/{cpus} cpus: inactivity {}s > total {}s",
                budget.inactivity.as_secs(),
                budget.total.as_secs()
            );
            assert!(
                budget.inactivity.as_secs() >= MIN_INACTIVITY_SECS,
                "inactivity floor violated: {}s",
                budget.inactivity.as_secs()
            );
        }
    }

    /// ...but not so short that one slow test can kill a healthy run: it must
    /// stay far above the slowest inter-marker gap ever measured (~5s).
    #[test]
    fn the_inactivity_clock_is_longer_than_the_slowest_measured_test() {
        let budget = TimeoutBudget::derive(&inputs(47, 1));
        assert!(
            budget.inactivity.as_secs() >= 60,
            "inactivity {}s is too tight for a slow TCG host",
            budget.inactivity.as_secs()
        );
    }

    /// A suite that has already produced a slow test is not failed for
    /// producing another one: the allowance follows the evidence.
    #[test]
    fn the_inactivity_budget_follows_the_slowest_observed_test() {
        let budget = TimeoutBudget::derive(&inputs(47, 1));
        let base = budget.inactivity;

        // No evidence yet: a hung guest gets the base budget and is reported
        // as soon as it expires.
        assert_eq!(budget.inactivity_for(Duration::ZERO), base);

        // A suite whose slowest test took 10s is allowed 40s of silence.
        assert_eq!(
            budget.inactivity_for(Duration::from_secs(10)),
            Duration::from_secs(40).max(base)
        );
        // The measured worst case on this host (an 18s test) still sits on the
        // base budget — 4 x 18s is 72s, below the 90s floor — which is exactly
        // the point of the floor: the allowance is the *larger* of the two.
        assert_eq!(budget.inactivity_for(Duration::from_secs(18)), base);
        // A host slow enough that its worst test takes 30s gets 120s.
        assert_eq!(
            budget.inactivity_for(Duration::from_secs(30)),
            Duration::from_secs(120)
        );
    }

    /// ...but it can never outgrow the ceiling, or the total.
    #[test]
    fn the_adaptive_inactivity_budget_is_capped() {
        let budget = TimeoutBudget::derive(&inputs(47, 1));
        let huge = budget.inactivity_for(Duration::from_secs(10_000));
        assert_eq!(
            huge,
            Duration::from_secs(MAX_INACTIVITY_SECS).min(budget.total)
        );

        let pinned = TimeoutBudget::pinned(20, &inputs(47, 1));
        assert_eq!(
            pinned.inactivity_for(Duration::from_secs(600)),
            pinned.total,
            "a pinned total still bounds the inactivity clock"
        );
    }

    /// An operator pin (`--timeout`) is honoured exactly for the total.
    #[test]
    fn a_pinned_total_is_honoured_exactly() {
        let budget = TimeoutBudget::pinned(15, &inputs(47, 1));
        assert_eq!(budget.total.as_secs(), 15);
        // ...and the derived inactivity clock cannot outlive it.
        assert_eq!(budget.inactivity.as_secs(), 15);
    }

    /// The soak path keeps "one number = one deadline".
    #[test]
    fn from_secs_keeps_a_single_deadline() {
        let budget = TimeoutBudget::from_secs(15);
        assert_eq!(budget.total.as_secs(), 15);
        assert_eq!(budget.inactivity.as_secs(), 15);
    }

    /// A suite that grows past its declared size is not failed for it.
    #[test]
    fn observing_more_tests_extends_the_total() {
        let budget = TimeoutBudget::derive(&BudgetInputs {
            expected_tests: 1,
            cpus: 1,
            per_test_secs: DEFAULT_PER_TEST_SECS,
            boot_secs: DEFAULT_BOOT_SECS,
        });
        let base = budget.total_for(0);
        let grown = budget.total_for(500);
        assert!(grown > base, "observed tests must extend the budget");
        assert_eq!(
            grown.as_secs(),
            MAX_TOTAL_SECS,
            "but only up to the ceiling"
        );
        // Monotonic: the deadline never shrinks as tests arrive.
        let mut last = Duration::ZERO;
        for n in 0..600 {
            let now = budget.total_for(n);
            assert!(now >= last, "total_for is not monotonic at {n}");
            last = now;
        }
    }

    /// An operator pin is a ceiling, not a starting point: the growth rule
    /// must not quietly give back the budget the operator took away.
    #[test]
    fn a_pinned_total_is_not_extended_by_observed_tests() {
        let budget = TimeoutBudget::pinned(20, &inputs(47, 1));
        assert_eq!(budget.total_for(0).as_secs(), 20);
        assert_eq!(budget.total_for(5_000).as_secs(), 20);
    }

    /// `from_secs` disables the growth rule (it has no per-test allowance).
    #[test]
    fn a_legacy_budget_does_not_grow() {
        let budget = TimeoutBudget::from_secs(20);
        assert_eq!(budget.total_for(1000).as_secs(), 20);
    }

    /// Garbage in the environment falls back to the defaults instead of
    /// producing a zero-second budget.
    #[test]
    fn malformed_env_overrides_fall_back_to_the_defaults() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        for var in [PER_TEST_ENV, BOOT_ENV, EXPECTED_TESTS_ENV, INACTIVITY_ENV] {
            std::env::set_var(var, "not-a-number");
        }
        let budget = TimeoutBudget::derive(&BudgetInputs::from_env(1, 47));
        assert_eq!(budget.total.as_secs(), MIN_TOTAL_SECS);
        assert!(budget.inactivity.as_secs() >= MIN_INACTIVITY_SECS);

        // Negative and zero values are ignored too.
        std::env::set_var(PER_TEST_ENV, "-4");
        std::env::set_var(EXPECTED_TESTS_ENV, "0");
        let budget = TimeoutBudget::derive(&BudgetInputs::from_env(1, 47));
        assert_eq!(budget.total.as_secs(), MIN_TOTAL_SECS);
        for var in [PER_TEST_ENV, BOOT_ENV, EXPECTED_TESTS_ENV, INACTIVITY_ENV] {
            std::env::remove_var(var);
        }
    }

    /// Well-formed env overrides are honoured.
    #[test]
    fn env_overrides_change_the_budget() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::set_var(PER_TEST_ENV, "20");
        std::env::set_var(EXPECTED_TESTS_ENV, "400");
        let budget = TimeoutBudget::derive(&BudgetInputs::from_env(1, 47));
        assert!(budget.total.as_secs() > MIN_TOTAL_SECS);
        assert_eq!(budget.expected_tests, 400);

        std::env::set_var(INACTIVITY_ENV, "120");
        let pinned = TimeoutBudget::derive(&BudgetInputs::from_env(1, 47));
        assert_eq!(pinned.inactivity.as_secs(), 120);

        for var in [PER_TEST_ENV, BOOT_ENV, EXPECTED_TESTS_ENV, INACTIVITY_ENV] {
            std::env::remove_var(var);
        }
    }

    /// The description is what operators see; keep it complete.
    ///
    /// The tail is the point of this test: "47 tests x 4s" is only the
    /// assumption behind the base total, and a reader who takes it as the
    /// whole budget will misread a `total` timeout as a suite-length verdict.
    /// So the banner has to name the slide and its cap as well.
    #[test]
    fn describe_names_every_number() {
        let budget = TimeoutBudget::derive(&inputs(47, 1));
        let text = budget.describe();
        assert!(text.contains("total"), "{text}");
        assert!(text.contains("inactivity"), "{text}");
        assert!(text.contains("tests x"), "{text}");
        assert!(text.contains("slides with progress"), "{text}");
        assert!(
            text.contains(&format!("to {MAX_TOTAL_SECS}s cap")),
            "{text} must name the cap the slide stops at"
        );
        assert!(
            text.contains(&budget.total.as_secs().to_string()),
            "{text} must name the base total"
        );
    }

    /// `TimeoutReason` renders as the token used in artifact metadata.
    #[test]
    fn timeout_reason_has_a_stable_rendering() {
        assert_eq!(TimeoutReason::Total.as_str(), "total");
        assert_eq!(TimeoutReason::Inactivity.as_str(), "inactivity");
    }
}
