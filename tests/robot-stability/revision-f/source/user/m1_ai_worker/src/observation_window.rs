//! Timing fence for the opt-in simulated inference outage.
//! Interactive sessions still use the normal lease and freshness rules.
use super::MS;

pub(super) struct Window {
    lab: bool,
    inject: bool,
    arm: u64,
}

impl Window {
    pub(super) fn new(lab: bool, arm: u64) -> Self {
        Self { lab, arm, inject: true }
    }

    /// A separate, explicit lab build may leave the inference worker
    /// running during the fault interval. The default profile still stalls.
    /// Neither profile permits a reversed or pre-arm lab observation.
    pub(super) fn configured(
        lab: bool,
        servo: bool,
        arm: u64,
        profile: Option<&str>,
    ) -> Option<Self> {
        let mut window = Self::new(lab, arm);
        match profile {
            None => {}
            Some("uninterrupted-60-v1" | "uninterrupted-300-v1" | "uninterrupted-600-v1" | "uninterrupted-1800-v1") => {
                window.inject = !(lab && servo);
            }
            Some(_) => return None,
        }
        Some(window)
    }

    /// In the fault profile the complete inclusive observation interval must be disjoint from
    /// [6 s, 6.45 s). Compare elapsed times to avoid adding to a large arm.
    #[inline]
    pub(super) fn permits(&self, sensed: u64, through: u64) -> bool {
        if !self.lab {
            return true;
        }
        sensed >= self.arm
            && sensed <= through
            && (!self.inject || through - self.arm < 6000 * MS || sensed - self.arm >= 6450 * MS)
    }
}
