//! Absolute one-millisecond releases shared by the controller and host replay.
//! The original due time stays visible even after a multi-period stall.

pub const PERIOD_NS: u64 = 1_000_000;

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

#[cfg(test)]
mod tests {
    use super::*;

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
