//! One local time sample anchored to the kernel's calibrated TSC timeline.
//! No firmware pointers, allocation, locks or device reads are needed here.

use core::sync::atomic::{AtomicU64, Ordering};

const NS_PER_SECOND: u64 = 1_000_000_000;
const NS_PER_DAY: u64 = 86_400 * NS_PER_SECOND;
const UNSAMPLED: u64 = u64::MAX;
const UNAVAILABLE: u64 = u64::MAX - 1;
const TRUSTED_UNSET: u64 = u64::MAX;

/// Time of day in the same local time convention as the firmware.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WallClock {
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
}

pub(super) fn parse_local_time(text: &str) -> Option<u64> {
    if text.len() != 14 || !text.bytes().all(|x| x.is_ascii_digit()) {
        return None;
    }
    // At exactly fourteen decimal digits the intermediate is always in u64.
    let ns = text.bytes().fold(0u64, |a, b| a * 10 + u64::from(b - b'0'));
    (ns < NS_PER_DAY).then_some(ns)
}

pub(super) struct BootClock {
    epoch: AtomicU64,
    local_ns: AtomicU64,
    sample_ticks: AtomicU64,
    trusted_offset: AtomicU64,
}

impl BootClock {
    pub(super) const fn new() -> Self {
        Self {
            epoch: AtomicU64::new(UNSAMPLED),
            local_ns: AtomicU64::new(UNSAMPLED),
            sample_ticks: AtomicU64::new(0),
            trusted_offset: AtomicU64::new(TRUSTED_UNSET),
        }
    }

    /// A TSC may already be far from zero when this kernel is entered. Do
    /// not count that earlier machine time towards desktop system uptime.
    pub(super) fn mark_start(&self, ticks: u64) {
        let _ = self
            .epoch
            .compare_exchange(UNSAMPLED, ticks, Ordering::Release, Ordering::Relaxed);
    }

    pub(super) fn uptime_secs(&self, now_ns: u64, hz: u64) -> u64 {
        let epoch = self.epoch.load(Ordering::Acquire);
        if epoch == UNSAMPLED || hz == 0 {
            return 0;
        }
        let ns = u128::from(epoch) * u128::from(NS_PER_SECOND) / u128::from(hz);
        (u128::from(now_ns).saturating_sub(ns) / u128::from(NS_PER_SECOND)) as u64
    }

    /// Claim the single firmware read even if it fails. Publishing the sample
    /// last lets readers see either an unavailable clock or a complete pair.
    pub(super) fn capture(&self, read: impl FnOnce() -> Option<(WallClock, u32, u64)>) {
        if self
            .local_ns
            .compare_exchange(UNSAMPLED, UNAVAILABLE, Ordering::Relaxed, Ordering::Relaxed)
            .is_err()
        {
            return;
        }
        let Some((time, nanos, ticks)) = read() else {
            return;
        };
        if time.hour >= 24
            || time.minute >= 60
            || time.second >= 60
            || u64::from(nanos) >= NS_PER_SECOND
        {
            return;
        }
        let seconds =
            u64::from(time.hour) * 3600 + u64::from(time.minute) * 60 + u64::from(time.second);
        self.sample_ticks.store(ticks, Ordering::Relaxed);
        self.local_ns.store(
            seconds * NS_PER_SECOND + u64::from(nanos),
            Ordering::Release,
        );
    }

    /// Calibration occurs after the sample. Convert its counter reading with
    /// the same scale as clock_ns_now, so boot time before the sample is never
    /// added twice. Use wide arithmetic through the midnight reduction.
    pub(super) fn at(&self, now_ns: u64, hz: u64) -> Option<WallClock> {
        if hz == 0 {
            return None;
        }
        let trusted = self.trusted_offset.load(Ordering::Acquire);
        if trusted != TRUSTED_UNSET {
            let local_ns = (u128::from(trusted) + u128::from(now_ns)) % u128::from(NS_PER_DAY);
            return Some(Self::render(local_ns));
        }
        let local = self.local_ns.load(Ordering::Acquire);
        if local >= NS_PER_DAY {
            return None;
        }
        let ticks = self.sample_ticks.load(Ordering::Relaxed);
        let origin_ns = u128::from(ticks) * u128::from(NS_PER_SECOND) / u128::from(hz);
        let elapsed = u128::from(now_ns).checked_sub(origin_ns)?;
        let day_ns = (u128::from(local) + elapsed) % u128::from(NS_PER_DAY);
        Some(Self::render(day_ns))
    }

    pub(super) fn align_local_time(
        &self,
        local_ns: u64,
        started_ns: u64,
        received_ns: u64,
        hz: u64,
    ) -> bool {
        if local_ns >= NS_PER_DAY
            || hz == 0
            || started_ns == 0
            || received_ns < started_ns
            || received_ns - started_ns > 250_000_000
        {
            return false;
        }
        let Some(midpoint) = started_ns.checked_add((received_ns - started_ns) / 2) else {
            return false;
        };
        let offset = (u128::from(local_ns) + u128::from(NS_PER_DAY)
            - u128::from(midpoint) % u128::from(NS_PER_DAY))
            % u128::from(NS_PER_DAY);
        self.trusted_offset.store(offset as u64, Ordering::Release);
        true
    }

    fn render(day_ns: u128) -> WallClock {
        let seconds = day_ns as u64 / NS_PER_SECOND;
        WallClock {
            hour: (seconds / 3600) as u8,
            minute: (seconds / 60 % 60) as u8,
            second: (seconds % 60) as u8,
        }
    }
}
