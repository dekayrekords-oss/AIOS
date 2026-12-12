//! Bounded reset-recovery policy.
//!
//! ## Why this is a separate, pure unit
//!
//! Deciding *when to stop* is the part of reset recovery that must not be got
//! wrong, and it is the part that is hardest to observe on real hardware: the
//! interesting states only occur after a device has already misbehaved
//! repeatedly. Keeping the policy pure means the whole ladder — refuse, refuse,
//! refuse, unavailable — is host-tested deterministically, and the kernel
//! adapter only has to wire it to a real device.
//!
//! ## The rule it encodes
//!
//! A device that will not acknowledge a reset has not proven it released the
//! buffers the driver handed it. Nothing may be reclaimed on a refusal, and
//! after enough consecutive refusals the honest conclusion is that it never
//! will be. At that point the device is **unavailable**, and the safe action is
//! to stop accepting work — not to keep asking, and not to reclaim anything in
//! the hope that capacity returns. Stopping is what makes the failure bounded;
//! a retry loop is what turns a dead device into a boot hang or, worse, into
//! descriptor reuse.
//!
//! A single acknowledgement clears the count. The state is about *consecutive*
//! refusals, so a device that answers every third attempt is a device that
//! works, and treating it as dead would be its own kind of wrong.

/// What one reset attempt decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryDecision {
    /// The device acknowledged. Quiescence is established; the port is usable.
    Recovered,
    /// The device refused, and the budget is not exhausted. Retrying is
    /// allowed; nothing was reclaimed.
    Retry { consecutive_failures: u32 },
    /// The budget is exhausted. This is terminal: no further attempt will be
    /// accepted and no work may be submitted.
    Unavailable,
}

/// Consecutive-refusal budget for reset recovery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecoveryPolicy {
    max_attempts: u32,
    failures: u32,
    unavailable: bool,
}

impl RecoveryPolicy {
    /// Refusals tolerated before a device is declared unavailable.
    ///
    /// Three is a deliberate middle: enough to ride out a transient refusal (a
    /// device still draining a burst, or a reset that raced an in-flight
    /// completion), small enough that a genuinely wedged device fails quickly
    /// instead of stalling a boot.
    pub const DEFAULT_MAX_ATTEMPTS: u32 = 3;

    /// A policy tolerating `max_attempts` consecutive refusals.
    ///
    /// `max_attempts == 0` is clamped to 1: a policy that declares a device
    /// unavailable before ever asking it would be a policy that cannot recover
    /// anything, which is never what a caller means.
    pub fn new(max_attempts: u32) -> Self {
        Self {
            max_attempts: if max_attempts == 0 { 1 } else { max_attempts },
            failures: 0,
            unavailable: false,
        }
    }

    /// The device acknowledged a reset.
    ///
    /// Clears the failure count. Once unavailable, stays unavailable: the
    /// terminal state is a decision that the device cannot be trusted to prove
    /// quiescence, and a later acknowledgement would not undo the reclaiming
    /// that already did not happen. Callers that want to re-enable a port must
    /// build a new one, deliberately.
    pub fn note_acknowledged(&mut self) -> RecoveryDecision {
        if self.unavailable {
            return RecoveryDecision::Unavailable;
        }
        self.failures = 0;
        RecoveryDecision::Recovered
    }

    /// The device refused a reset. Nothing was reclaimed.
    pub fn note_refused(&mut self) -> RecoveryDecision {
        if self.unavailable {
            return RecoveryDecision::Unavailable;
        }
        self.failures = self.failures.saturating_add(1);
        if self.failures >= self.max_attempts {
            self.unavailable = true;
            return RecoveryDecision::Unavailable;
        }
        RecoveryDecision::Retry {
            consecutive_failures: self.failures,
        }
    }

    /// Whether new work may be submitted.
    pub fn allows_new_work(&self) -> bool {
        !self.unavailable
    }

    /// Consecutive refusals since the last acknowledgement.
    pub fn consecutive_failures(&self) -> u32 {
        self.failures
    }

    /// Whether the terminal state has been reached.
    pub fn is_unavailable(&self) -> bool {
        self.unavailable
    }

    /// The configured budget.
    pub fn max_attempts(&self) -> u32 {
        self.max_attempts
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_acknowledgement_clears_the_count_and_recovers() {
        let mut p = RecoveryPolicy::new(3);
        assert_eq!(
            p.note_refused(),
            RecoveryDecision::Retry {
                consecutive_failures: 1
            }
        );
        assert_eq!(
            p.note_refused(),
            RecoveryDecision::Retry {
                consecutive_failures: 2
            }
        );
        assert_eq!(p.note_acknowledged(), RecoveryDecision::Recovered);
        assert_eq!(p.consecutive_failures(), 0);
        assert!(p.allows_new_work());
        assert!(!p.is_unavailable());
    }

    #[test]
    fn the_budget_is_consecutive_so_a_later_success_resets_the_ladder() {
        // Refuse/refuse/succeed, repeatedly: a device that answers every third
        // attempt works, and must never be declared unavailable.
        let mut p = RecoveryPolicy::new(3);
        for _ in 0..10 {
            assert_eq!(
                p.note_refused(),
                RecoveryDecision::Retry {
                    consecutive_failures: 1
                }
            );
            assert_eq!(
                p.note_refused(),
                RecoveryDecision::Retry {
                    consecutive_failures: 2
                }
            );
            assert_eq!(p.note_acknowledged(), RecoveryDecision::Recovered);
        }
        assert!(p.allows_new_work());
    }

    #[test]
    fn consecutive_refusals_reach_a_terminal_state() {
        let mut p = RecoveryPolicy::new(3);
        assert_eq!(
            p.note_refused(),
            RecoveryDecision::Retry {
                consecutive_failures: 1
            }
        );
        assert_eq!(
            p.note_refused(),
            RecoveryDecision::Retry {
                consecutive_failures: 2
            }
        );
        assert_eq!(p.note_refused(), RecoveryDecision::Unavailable);
        assert!(p.is_unavailable());
        assert!(!p.allows_new_work());
    }

    #[test]
    fn the_terminal_state_is_terminal() {
        // Once unavailable, neither further refusals nor a late
        // acknowledgement re-enable the port. The decision was that the device
        // cannot prove quiescence; nothing observed afterwards changes what was
        // (and was not) reclaimed.
        let mut p = RecoveryPolicy::new(1);
        assert_eq!(p.note_refused(), RecoveryDecision::Unavailable);
        assert_eq!(p.note_refused(), RecoveryDecision::Unavailable);
        assert_eq!(p.note_acknowledged(), RecoveryDecision::Unavailable);
        assert!(p.is_unavailable());
        assert_eq!(
            p.consecutive_failures(),
            1,
            "the count froze with the decision"
        );
    }

    #[test]
    fn a_zero_budget_still_asks_once() {
        // A budget of zero would be a policy that declares a device dead
        // without ever testing it. Clamped to one: ask, then judge.
        let mut p = RecoveryPolicy::new(0);
        assert_eq!(p.max_attempts(), 1);
        assert!(p.allows_new_work());
        assert_eq!(p.note_refused(), RecoveryDecision::Unavailable);
    }

    #[test]
    fn a_fresh_policy_allows_work_and_has_no_failures() {
        let p = RecoveryPolicy::new(3);
        assert!(p.allows_new_work());
        assert!(!p.is_unavailable());
        assert_eq!(p.consecutive_failures(), 0);
        assert_eq!(p.max_attempts(), 3);
    }

    #[test]
    fn the_count_saturates_rather_than_wrapping() {
        // A caller that keeps asking a device that keeps refusing must not be
        // able to wrap the counter into "no failures yet" and thereby clear its
        // own terminal state.
        let mut p = RecoveryPolicy::new(u32::MAX);
        for _ in 0..3 {
            assert!(matches!(p.note_refused(), RecoveryDecision::Retry { .. }));
        }
        assert_eq!(p.consecutive_failures(), 3);
    }
}
