//! Timing fence for the opt-in simulated inference outage.
//! Interactive sessions still use the normal lease and freshness rules.
use super::MS;

pub(super) struct Window {
    lab: bool,
    arm: u64,
}

impl Window {
    pub(super) fn new(lab: bool, arm: u64) -> Self {
        Self { lab, arm }
    }

    /// The complete inclusive observation interval must be disjoint from
    /// [6 s, 6.45 s). Compare elapsed times to avoid adding to a large arm.
    #[inline]
    pub(super) fn permits(&self, sensed: u64, through: u64) -> bool {
        if !self.lab {
            return true;
        }
        sensed >= self.arm
            && sensed <= through
            && (through - self.arm < 6000 * MS || sensed - self.arm >= 6450 * MS)
    }
}
