//! Absolute one-millisecond releases shared by the controller and host replay.
//! The original due time stays visible even after a multi-period stall.

pub const PERIOD_NS: u64 = 1_000_000;

// A MEOW timer tick is 200 us. Park only while a full tick plus dispatch
// margin fits. The final check uses the same monotonic clock as publication,
// even when the scheduler or the virtual CPU returns after the target.
// Reserve a further 200 us (one timer interrupt) for the contested-core
// case. A full 1 ms period still parks, allowing lower priorities to run.
const POLL_WINDOW_NS: u64 = 650_000;
const MAX_POLLS: u32 = 8_192;
const MAX_PARKS: u32 = 64;

/// Intervals between consecutive clock samples, including any intervening
/// descheduling. A long poll gap can occur without calling the scheduler.
#[derive(Clone, Copy, Default)]
pub struct WaitProfile {
    pub parks: u64,
    pub polls: u64,
    pub max_park_ns: u64,
    pub max_poll_ns: u64,
}

pub fn wait_release(
    due: u64,
    profile: &mut WaitProfile,
    mut clock: impl FnMut() -> u64,
    mut park: impl FnMut(),
    mut relax: impl FnMut(),
) -> Option<Release> {
    let mut now = clock();
    let mut polls = 0;
    let mut parks = 0;
    while now < due {
        let parked = due - now > POLL_WINDOW_NS || polls == MAX_POLLS;
        if parked {
            if parks == MAX_PARKS {
                return None;
            }
            parks += 1;
            park();
        } else {
            polls += 1;
            relax();
        }
        let observed = clock();
        let elapsed = observed.checked_sub(now)?;
        if parked {
            profile.parks += 1;
            profile.max_park_ns = profile.max_park_ns.max(elapsed);
        } else {
            profile.polls += 1;
            profile.max_poll_ns = profile.max_poll_ns.max(elapsed);
        }
        now = observed;
    }
    Release::at(due, now)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Release {
    pub due_ns: u64,
    pub wake_ns: u64,
    pub next_ns: u64,
    pub skipped: u64,
}

impl Release {
    pub fn at(due_ns: u64, wake_ns: u64) -> Option<Self> {
        let late = wake_ns.checked_sub(due_ns)?;
        // Advance on the original grid. Never run catch-up work back-to-back.
        let next_ns = wake_ns.checked_add(PERIOD_NS - late % PERIOD_NS)?;
        Some(Self {
            due_ns,
            wake_ns,
            next_ns,
            skipped: late / PERIOD_NS,
        })
    }

    pub fn wake_lateness_ns(self) -> u64 {
        self.wake_ns - self.due_ns
    }

    pub fn response_ns(self, published_ns: u64) -> Option<u64> {
        if published_ns < self.wake_ns {
            return None;
        }
        Some(published_ns - self.due_ns)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Totals {
    pub waits: u64,
    pub skipped: u64,
    pub max_response_ns: u64,
    pub late_outputs: u64,
}

impl Totals {
    /// None means the consumer woke but had no publishable decision.
    /// A skipped slot and a late response in the serviced slot are distinct.
    /// Completion exactly at the deadline satisfies the timing contract.
    #[inline(never)]
    pub fn record(&mut self, release: Release, published_ns: Option<u64>) -> Option<()> {
        let mut next = *self;
        next.skipped = next.skipped.checked_add(release.skipped)?;
        if let Some(end) = published_ns {
            next.max_response_ns = next.max_response_ns.max(release.response_ns(end)?);
            if end > release.next_ns {
                next.late_outputs = next.late_outputs.checked_add(1)?;
            }
        } else {
            next.waits = next.waits.checked_add(1)?;
        }
        *self = next;
        Some(())
    }
}

/// A command is sent on each serviced release, including an explicit
/// zero-speed hold when the next plant decision is still waiting for AI.
/// Keep this accounting separate from the 16-step decision trace.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Grid {
    pub sent: u64,
    pub holds: u64,
    pub peak_wake_ns: u64,
    pub peak_work_ns: u64,
    pub peak_finish_ns: u64,
    pub due_late: u64,
    pub late_cycles: u64,
    pub all: Totals,
    pub first_overrun: Option<Overrun>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Overrun {
    pub index: u64,
    pub tick: u64,
    pub hold: bool,
    pub wake_delay_ns: u64,
    pub work_ns: u64,
    pub tail_ns: u64,
    pub skipped: u64,
    pub late: bool,
    pub due_late: bool,
}

impl Grid {
    /// Call only after the command bus confirms publication.
    #[inline(never)]
    pub fn finish_slot(
        &mut self,
        release: Release,
        end: u64,
        finished: u64,
        tick: u64,
        hold: bool,
    ) -> Option<()> {
        let work_ns = end.checked_sub(release.wake_ns)?;
        let tail_ns = finished.checked_sub(end)?;
        // Preserve the legacy serviced-slot count and also check the
        // original deadline. A wake crossing a whole period must stay red
        // even if the actual publication took only a few microseconds.
        let deadline = release.due_ns.checked_add(PERIOD_NS)?;
        let due_late = end > deadline;
        let total_due_late = self.due_late.checked_add(u64::from(due_late))?;
        let cycle_late = finished > deadline;
        let late_cycles = self.late_cycles.checked_add(u64::from(cycle_late))?;
        let sent = self.sent.checked_add(1)?;
        let holds = self.holds.checked_add(u64::from(hold))?;
        if self.sent.checked_sub(self.holds)? != tick {
            return None;
        }
        self.all.record(release, Some(end))?;
        let late = end > release.next_ns;
        if self.first_overrun.is_none() && (release.skipped != 0 || cycle_late) {
            self.first_overrun = Some(Overrun {
                index: self.sent,
                tick,
                hold,
                wake_delay_ns: release.wake_lateness_ns(),
                work_ns,
                tail_ns,
                skipped: release.skipped,
                late,
                due_late,
            });
        }
        self.peak_wake_ns = self.peak_wake_ns.max(release.wake_lateness_ns());
        self.peak_work_ns = self.peak_work_ns.max(finished - release.wake_ns);
        self.peak_finish_ns = self.peak_finish_ns.max(finished - release.due_ns);
        self.late_cycles = late_cycles;
        self.due_late = total_due_late;
        self.sent = sent;
        self.holds = holds;
        Some(())
    }

    pub fn reconciles(&self, start: u64, next: u64, ticks: u64, decisions: Totals) -> bool {
        let span = self.sent.checked_add(self.all.skipped)
            .and_then(|n| n.checked_mul(PERIOD_NS))
            .and_then(|ns| start.checked_add(ns));
        span == Some(next)
            && self.sent.checked_sub(self.holds) == Some(ticks)
            && self.holds == decisions.waits
            && self.all.skipped == decisions.skipped
            && self.all.late_outputs >= decisions.late_outputs
            && self.all.max_response_ns >= decisions.max_response_ns
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coarse_wait_preserves_a_fine_tail_and_never_returns_an_early_release() {
        let mut times = [100_000, 290_000, 550_000, 930_000, 999_999, 1_000_007].into_iter();
        let (mut parks, mut spins) = (0, 0);
        let mut profile = WaitProfile::default();
        let r = wait_release(PERIOD_NS, &mut profile, || times.next().unwrap(), || parks += 1, || spins += 1);
        assert_eq!((parks, spins), (2, 3));
        assert_eq!((profile.parks, profile.polls), (2, 3));
        assert_eq!((profile.max_park_ns, profile.max_poll_ns), (260_000, 380_000));
        assert_eq!(r, Release::at(PERIOD_NS, 1_000_007));
        let r = wait_release(PERIOD_NS, &mut profile, || PERIOD_NS, || panic!(), || panic!());
        assert_eq!(r, Release::at(PERIOD_NS, PERIOD_NS));
        let mut boundary = [349_999, 350_000, PERIOD_NS].into_iter();
        let r = wait_release(PERIOD_NS, &mut profile, || boundary.next().unwrap(), || parks += 1, || spins += 1);
        assert_eq!(r, Release::at(PERIOD_NS, PERIOD_NS));
        assert_eq!((parks, spins), (3, 4));
        assert_eq!((profile.parks, profile.polls), (3, 4));
        assert_eq!((profile.max_park_ns, profile.max_poll_ns), (260_000, 650_000));
    }

    #[test]
    fn a_descheduled_waiter_cannot_rebase_its_deadline_or_hide_skips() {
        let mut clock = [0, 3_400_000].into_iter();
        let mut profile = WaitProfile::default();
        let r = wait_release(PERIOD_NS, &mut profile, || clock.next().unwrap(), || {}, || panic!()).unwrap();
        assert_eq!((profile.max_park_ns, profile.max_poll_ns), (3_400_000, 0));
        assert_eq!((r.skipped, r.next_ns, r.wake_lateness_ns()), (2, 4_000_000, 2_400_000));
        let r = wait_release(PERIOD_NS, &mut profile, || 2_000_000, || panic!(), || panic!()).unwrap();
        assert_eq!((r.skipped, r.next_ns), (1, 3_000_000));
    }

    #[test]
    fn nonadvancing_clocks_bound_both_polling_and_parking() {
        for start in [0, PERIOD_NS - 1] {
            let (mut parks, mut polls) = (0, 0);
            let r = wait_release(PERIOD_NS, &mut WaitProfile::default(), || start, || parks += 1, || polls += 1);
            assert_eq!(r, None);
            assert_eq!(parks, MAX_PARKS);
            assert_eq!(polls, if start == 0 { 0 } else { MAX_POLLS });
        }
        let mut backwards = [900_000, 899_999].into_iter();
        assert_eq!(wait_release(PERIOD_NS, &mut WaitProfile::default(), || backwards.next().unwrap(), || panic!(), || {}), None);
    }

    #[test]
    fn holds_count_as_commands_and_a_late_hold_is_visible_even_without_ai() {
        let mut grid = Grid::default();
        let mut decisions = Totals::default();
        let wait = Release::at(PERIOD_NS, 1_100_000).unwrap();
        grid.finish_slot(wait, 2_000_001, 2_000_002, 0, true).unwrap();
        decisions.record(wait, None).unwrap();
        let tick = Release::at(wait.next_ns, 3_010_000).unwrap();
        grid.finish_slot(tick, 3_020_000, 3_030_000, 0, false).unwrap();
        decisions.record(tick, Some(3_020_000)).unwrap();
        assert_eq!((grid.sent, grid.holds, grid.all.late_outputs, grid.all.skipped), (2, 1, 1, 1));
        assert_eq!((decisions.waits, decisions.late_outputs), (1, 0));
        assert_eq!((grid.due_late, grid.late_cycles), (2, 2));
        assert_eq!(grid.first_overrun, Some(Overrun {
            index: 0, tick: 0, hold: true, wake_delay_ns: 100_000,
            work_ns: 900_001, tail_ns: 1, skipped: 0, late: true, due_late: true,
        }));
        assert!(grid.reconciles(PERIOD_NS, 4_000_000, 1, decisions));
        assert!(!grid.reconciles(PERIOD_NS, 3_000_000, 1, decisions));
        let before = grid;
        assert_eq!(grid.finish_slot(tick, 3_010_000, 3_010_000, 0, false), None);
        assert_eq!(grid.finish_slot(tick, 3_009_999, 3_010_000, 1, false), None);
        assert_eq!(grid.finish_slot(tick, 3_010_001, 3_010_000, 1, false), None);
        assert_eq!(grid, before);
    }

    #[test]
    fn absolute_grid_accounts_for_every_release_during_repeated_advisor_stalls() {
        let mut grid = Grid::default();
        let mut decisions = Totals::default();
        let mut count = 0;
        for i in 1..=10_000 {
            let due = i * PERIOD_NS;
            let r = Release::at(due, due + i % 100).unwrap();
            let hold = i % 5 != 0;
            grid.finish_slot(r, r.next_ns, r.next_ns, count, hold).unwrap();
            decisions.record(r, (!hold).then_some(r.next_ns)).unwrap();
            count += u64::from(!hold);
            assert!(grid.reconciles(PERIOD_NS, r.next_ns, count, decisions));
        }
        assert_eq!((grid.sent, grid.holds, count), (10_000, 8_000, 2_000));
        assert_eq!((grid.all.skipped, grid.all.late_outputs, grid.first_overrun), (0, 0, None));
    }

    #[test]
    fn late_wakeup_remains_visible_after_fast_work() {
        let release = Release::at(1_000_000, 4_000_000).unwrap();
        assert_eq!(release.wake_lateness_ns(), 3_000_000);
        assert_eq!(release.next_ns, 5_000_000);
        assert_eq!(release.skipped, 3);
        let mut totals = Totals::default();
        totals.record(release, Some(4_050_000)).unwrap();
        assert_eq!(totals.max_response_ns, 3_050_000);
        assert_eq!(totals.skipped, 3);
        assert_eq!(totals.late_outputs, 0);
    }

    #[test]
    fn fixed_phase_survives_ten_thousand_nonuniform_wakes() {
        let base = 5_000_000_003u64;
        let mut due = base;
        let mut totals = Totals::default();
        for i in 0..10_000u64 {
            let delay = (i * 13_141) % 190_000;
            let r = Release::at(due, base + i * PERIOD_NS + delay).unwrap();
            assert_eq!(r.due_ns, base + i * PERIOD_NS);
            assert_eq!(r.wake_lateness_ns(), delay);
            assert_eq!(r.skipped, 0);
            totals.record(r, Some(r.wake_ns + 250_000)).unwrap();
            due = r.next_ns;
        }
        assert_eq!(due - base, 10_000_000_000);
        assert_eq!((totals.waits, totals.skipped, totals.late_outputs), (0, 0, 0));
        assert!((439_000..440_000).contains(&totals.max_response_ns));
    }

    #[test]
    fn waiting_skips_and_late_publications_are_not_double_counted() {
        let mut t = Totals::default();
        let wait = Release::at(7, 2 * PERIOD_NS + 10).unwrap();
        t.record(wait, None).unwrap();
        let exact = Release::at(wait.next_ns, wait.next_ns + 1).unwrap();
        t.record(exact, Some(exact.next_ns)).unwrap();
        let overrun = Release::at(exact.next_ns, exact.next_ns).unwrap();
        t.record(overrun, Some(overrun.next_ns + 1)).unwrap();
        assert_eq!((t.waits, t.skipped, t.late_outputs), (1, 2, 1));
        assert_eq!(t.max_response_ns, PERIOD_NS + 1);
    }

    #[test]
    fn clock_reversal_and_overflow_reject_without_wrapping_or_mutation() {
        assert_eq!(Release::at(9, 8), None);
        assert_eq!(Release::at(u64::MAX - PERIOD_NS + 1, u64::MAX), None);
        let r = Release::at(1, 2 * PERIOD_NS).unwrap();
        let mut totals = Totals::default();
        assert!(totals.record(r, Some(r.wake_ns - 1)).is_none());
        assert_eq!(totals, Totals::default());
        totals.waits = u64::MAX;
        let old = totals;
        assert!(totals.record(r, None).is_none());
        assert_eq!(totals, old);
    }
}
