//! Virtual rail. No motor output and no path from language-model text.
//! The model proposes an inward goal correction of at most 10 mm. The
//! supervisor owns the approach speed, stops, direction and bounds.
use crate::slide_page::{bin, fresh, usable_at, MODEL_TTL, MS, PERIOD, REPORT_WORDS, SENSOR_TTL};
use aios_bus::m1::{self, AdvisorTarget, PlantState};

pub const HOLD: u64 = 1;
pub const VETO: u64 = 2;
const SPEED: i64 = 160;
const _: () = assert!(MODEL_TTL == m1::ADVISOR_MAX_AGE_NS);

/// A virtual periodic timer may coalesce ticks under load. Park at most
/// one local tick, and only when it fits the measured wake envelope.
pub struct Pace {
    guard: u64,
}
impl Pace {
    pub fn new() -> Self {
        Self { guard: 2_600_000 }
    }
    pub fn can_park(&self, until: u64) -> bool {
        until > self.guard
    }
    pub fn observed(&mut self, dt: u64) {
        self.guard = self
            .guard
            .saturating_sub(35_000)
            .max(dt.saturating_add(450_000))
            .clamp(1_500_000, PERIOD);
    }
    pub fn next_cycle(&mut self) {
        self.guard = self.guard.saturating_sub(8_000).max(1_500_000);
    }
}

/// The model reads a dedicated Latest topic with no blocking subscribers.
/// Predict the *next* grid edge from the last real sample, not from when
/// the model finished. Late or missed releases never shift the grid.
/// This predicts a time to look. Only an actual newer CDR can start work.
pub struct PollCadence {
    arm: u64,
    due: u64,
    pace: Pace,
    cool_until: u64,
}
impl PollCadence {
    const LATE_BACKOFF: u64 = 700_000;
    pub fn new(arm: u64) -> Self {
        Self {
            arm,
            due: arm,
            pace: Pace::new(),
            cool_until: arm,
        }
    }
    pub fn consumed(&mut self, stamp: u64) {
        if stamp >= self.arm {
            let phase = (stamp - self.arm) % PERIOD;
            let next = stamp.saturating_add(PERIOD - phase);
            if next > self.due {
                self.due = next;
                self.pace.next_cycle();
            }
        }
    }
    /// Called only when the shared slot has no new sequence. A delayed
    /// or absent producer must not cause indefinite busy polling.
    pub fn park(&self, now: u64) -> bool {
        now.saturating_sub(self.due) >= Self::LATE_BACKOFF
            || (now >= self.cool_until && self.pace.can_park(self.due.saturating_sub(now)))
    }
    pub fn resumed(&mut self, begin: u64, end: u64) -> bool {
        if begin >= self.due {
            return false;
        }
        self.pace.observed(end.saturating_sub(begin));
        if end > self.due {
            self.cool_until = end.saturating_add(250 * MS);
            return true;
        }
        false
    }
}

/// Timing of one isolated virtual controller. This never changes the
/// release grid, authorization, safety envelope or stale-data decisions.
/// After a slow timer wake, avoid another sleep briefly, then probe again.
/// The lease check still runs between every bounded group of pause hints.
pub struct ReleaseWatch {
    arm: u64,
    probe_after: u64,
    last_publish: u64,
    last_resume: u64,
    pub parks: u64,
    pub parked_ns: u64,
    pub delayed: u64,
    pub work_losses: u64,
    pub sleep_losses: u64,
    pub other_losses: u64,
    pub no_park: u64,
    pub no_park_losses: u64,
    pub launch: u64,
    pub launch_losses: u64,
    pub max_work: u64,
    pub max_resume_late: u64,
    pub worst_late: u64,
    pub worst_at: u64,
    pub parked_releases: u64,
}
impl ReleaseWatch {
    const INITIAL: u64 = 1500 * MS;
    const RETRY: u64 = 500 * MS;
    pub fn new(arm: u64) -> Self {
        Self {
            arm,
            probe_after: arm.saturating_add(Self::INITIAL),
            last_publish: 0,
            last_resume: 0,
            parks: 0,
            parked_ns: 0,
            delayed: 0,
            work_losses: 0,
            sleep_losses: 0,
            other_losses: 0,
            no_park: 0,
            no_park_losses: 0,
            launch: 0,
            launch_losses: 0,
            max_work: 0,
            max_resume_late: 0,
            worst_late: 0,
            worst_at: 0,
            parked_releases: 0,
        }
    }
    pub fn allow_timer(&self, now: u64) -> bool {
        now >= self.probe_after
    }
    pub fn resumed(&mut self, start: u64, finish: u64, due: u64) {
        let elapsed = finish.saturating_sub(start);
        self.last_resume = finish;
        self.parks += 1;
        self.parked_ns = self.parked_ns.saturating_add(elapsed);
        self.max_resume_late = self.max_resume_late.max(finish.saturating_sub(due));
        if finish > due && elapsed >= 2 * MS {
            self.delayed += 1;
            self.probe_after = finish.saturating_add(if elapsed > 2 * PERIOD {
                2 * Self::RETRY
            } else {
                Self::RETRY
            });
        }
    }
    pub fn published(&mut self, started: u64, finish: u64) {
        self.last_publish = finish;
        self.max_work = self.max_work.max(finish.saturating_sub(started));
    }
    /// Count the release boundaries already crossed at each measurement.
    /// "work" includes time descheduled during publication, "sleep" time
    /// inside the timer call. These are measured intervals, not root causes.
    pub fn release(&mut self, due: u64, now: u64) {
        let late = now.saturating_sub(due);
        let missed = late / PERIOD;
        let work = self.last_publish.saturating_sub(due) / PERIOD;
        let park = self.last_resume.saturating_sub(due) / PERIOD;
        self.work_losses += work;
        self.sleep_losses += park;
        self.other_losses += missed.saturating_sub(work + park);
        if self.last_resume != 0 {
            self.parked_releases += 1;
        } else if due < self.probe_after {
            self.no_park += 1;
            self.no_park_losses += missed;
            // A late timer alone earns the full guard. If the guarded
            // controller then loses a whole release outside publication,
            // continued busy polling is already failing to hold the grid.
            // Allow one wake probe sooner, without extending any cooldown.
            // Pace::can_park still requires sufficient measured slack.
            if due.saturating_sub(self.arm) >= Self::INITIAL && missed > work {
                self.probe_after = self.probe_after.min(now.saturating_add(8 * PERIOD));
            }
        }
        if due.saturating_sub(self.arm) < 5000 * MS {
            self.launch += 1;
            self.launch_losses += missed;
        }
        if late > self.worst_late {
            self.worst_late = late;
            self.worst_at = due.saturating_sub(self.arm);
        }
        self.last_resume = 0;
        self.last_publish = 0;
    }
    pub fn counters(&self) -> [u64; 15] {
        [
            self.parks,
            self.parked_ns,
            self.delayed,
            self.work_losses,
            self.sleep_losses,
            self.other_losses,
            self.no_park,
            self.no_park_losses,
            self.launch,
            self.launch_losses,
            self.max_work,
            self.max_resume_late,
            self.worst_late,
            self.worst_at,
            self.parked_releases,
        ]
    }
}

pub struct Grid {
    pub next: u64,
    pub missed: u64,
}
impl Grid {
    /// The early poll only decides whether to sample. A camera snapshot can
    /// cross multiple slots. Consume them at the timestamp used for motion
    /// and for release accounting so a later poll cannot replay those slots.
    pub fn release_after_sample(
        &mut self,
        watch: &mut ReleaseWatch,
        polled: u64,
        release: u64,
    ) -> Option<u64> {
        let due = self.next;
        if polled < due || release < polled {
            return None;
        }
        let late = release - due;
        // Neither the next deadline nor the loss count may wrap. Check
        // before touching the grid or consuming this cycle's diagnostics.
        release.checked_add(PERIOD - late % PERIOD)?;
        self.missed.checked_add(late / PERIOD)?;
        if !self.due(release) {
            return None;
        }
        watch.release(due, release);
        Some(late)
    }

    pub fn due(&mut self, now: u64) -> bool {
        if now < self.next {
            return false;
        }
        let lost = (now - self.next) / PERIOD;
        self.missed += lost;
        self.next = self.next.saturating_add((lost + 1).saturating_mul(PERIOD));
        true
    }
}

#[derive(Default, Copy, Clone)]
pub struct Advice {
    pub seq: u64,
    pub tick: u64,
    pub sensed: u64,
    pub finished: u64,
    pub offset: i64,
}
impl Advice {
    pub fn bytes(&self) -> [u8; 40] {
        let mut b = [0u8; 40];
        for (dst, x) in b.chunks_exact_mut(8).zip([
            self.seq,
            self.tick,
            self.sensed,
            self.finished,
            self.offset as u64,
        ]) {
            dst.copy_from_slice(&x.to_le_bytes());
        }
        b
    }
    pub fn parse(b: &[u8; 40]) -> Self {
        let word = |i: usize| u64::from_le_bytes(core::array::from_fn(|k| b[8 * i + k]));
        Self {
            seq: word(0),
            tick: word(1),
            sensed: word(2),
            finished: word(3),
            offset: word(4) as i64,
        }
    }
}

/// Ordinal model for this simulated slide only. Ten ordered splits fit the
/// braking envelope v² = 50² + 2·950·distance_mm, rounded to one of eleven
/// requested speeds (50..160 mm/s). Fit each split halfway between the last
/// positive and first negative example on the 0..16 mm grid, step 25 µm.
/// The signed level is also the existing inward goal correction in mm.
/// Do not depend on the time, random numbers, dialogue, or a previous call.
pub struct Model;
impl Model {
    const CUTS_UM: [i64; 10] = [11237, 9512, 7912, 6462, 5112, 3887, 2812, 1837, 1012, 312];

    pub fn new() -> Self {
        Self
    }
    pub fn infer(&mut self, _tick: u64, position: u64, vel_mm_s: i64) -> i64 {
        let centered = position.clamp(20_000, 480_000) as i64 - 250_000;
        let side = centered.signum();
        let outward = (side * vel_mm_s.clamp(-SPEED, SPEED)).max(0);
        // The reading can be up to two releases old. Project outward travel
        // over that interval (mm/s × ms = µm), without extending its lease.
        let gap = 166_000 - centered.abs() - outward * 8;
        let mut level = 0;
        for split in Self::CUTS_UM {
            level += (gap <= split) as i64;
        }
        -side * level
    }
}

/// Only the local supervisor chooses when a correction can lower the
/// requested cap. Ignore opposite-side or outward suggestions, including
/// any old-side advice still fresh immediately after a direction switch.
/// The actual speed still follows the original slew, veto and hold rules.
fn inward_offset(right: bool, offset: i64) -> i64 {
    if right {
        offset.clamp(-10, 0)
    } else {
        offset.clamp(0, 10)
    }
}

fn approach_cap(um: i64, right: bool, offset: i64) -> i64 {
    // A legitimate inward adjustment can shift the target during cruise.
    // It may only request slower travel near the destination.
    if (right && um >= 398_000) || (!right && um <= 102_000) {
        SPEED - 11 * inward_offset(right, offset).abs()
    } else {
        SPEED
    }
}

pub struct Rail {
    pub tick: u64,
    pub um: i64,
    pub speed: i64,
    right: bool,
    last: u64,
    stamp: [u64; 32],
    resume_from: u64,
    advice: Advice,
    pub data: [u64; REPORT_WORDS],
}
impl Rail {
    pub fn new() -> Self {
        Self {
            tick: 0,
            um: 130000,
            speed: 0,
            right: true,
            last: 0,
            stamp: [0; 32],
            resume_from: 1,
            advice: Advice::default(),
            data: [0; REPORT_WORDS],
        }
    }
    // A fast result is admissible only for a sample that this exact
    // controller actually published, even if a fresh but wrong ID arrives.
    pub fn accept(&mut self, a: Advice, now: u64) -> bool {
        if a.seq <= self.advice.seq
            || a.tick <= self.advice.tick
            || a.tick > self.tick
            || self.tick - a.tick >= 32
            || self.stamp[(a.tick % 32) as usize] != a.sensed
            || a.sensed <= self.advice.sensed
            || !fresh(a.sensed, a.finished, SENSOR_TTL)
            || a.tick < self.resume_from
            || !usable_at(a.tick, a.sensed, self.tick.saturating_add(1), now)
            || a.finished > now
            || !(-10..=10).contains(&a.offset)
        {
            return false;
        }
        self.advice = a;
        self.data[26] += 1;
        self.data[48 + bin(a.finished - a.sensed)] += 1;
        self.data[64 + bin(now - a.sensed)] += 1;
        self.data[13] = self.data[13].max(a.finished - a.sensed);
        self.data[15] = self.data[15].max(now - a.sensed);
        true
    }
    pub fn step(&mut self, now: u64, missed: u64) {
        let _ = self.step_with_limit(now, missed, SPEED);
    }
    /// Final restrictive-only magnitude clamp for the virtual slide.
    /// Returns the unmodified same-step supervisor output for the audit.
    pub fn step_with_limit(&mut self, now: u64, missed: u64, ceiling: i64) -> i64 {
        self.step_bounded(now, missed, ceiling, crate::slide_page::DECISION_NS)
    }

    /// Faster mode keeps both the observation count and its absolute
    /// lifetime bounded. A lost release never extends a decision's life.
    pub fn accept_servo(&mut self, a: Advice, now: u64) -> bool {
        fresh(a.sensed, now, 2 * MS) && self.accept(a, now)
    }

    pub fn step_servo(&mut self, now: u64, missed: u64, ceiling: i64) -> i64 {
        self.step_bounded(now, missed, if missed == 0 { ceiling } else { 0 }, 2 * MS)
    }

    fn step_bounded(&mut self, now: u64, missed: u64, ceiling: i64, lifetime: u64) -> i64 {
        let limit = match ceiling {
            0 | 48 | SPEED => ceiling,
            _ => 0,
        };
        let mut unrestricted = 0;
        let dt = now.saturating_sub(self.last);
        self.tick += 1;
        if self.last != 0 {
            self.data[32 + bin(dt)] += 1;
            self.data[12] = self.data[12].max(dt);
        } else {
            self.data[14] = now;
        }
        self.last = now;
        if self.tick == 1 {
            self.data[31] = 0;
        }
        let pos = (self.um + 500) / 1000;
        if pos >= 416 {
            self.right = false;
        } else if pos <= 84 {
            self.right = true;
        }
        let goal;
        let mut flags = 0;
        // Recheck at the actual step, including ticks with no new model
        // publication. A hold invalidates all decisions based on earlier
        // observations, even after a clock anomaly or a short pause.
        if self.advice.tick < self.resume_from
            || !usable_at(self.advice.tick, self.advice.sensed, self.tick, now)
            || !fresh(self.advice.sensed, now, lifetime)
            || self.advice.finished > now
            || dt == 0
            || dt > 20 * MS
        {
            self.resume_from = self.tick;
            goal = pos;
            self.speed = 0;
            flags |= HOLD;
            self.data[11] += 1;
            if self.tick > 1 && dt > 20 * MS {
                self.data[27] += 1;
            }
        } else {
            self.data[31] = self.data[31].max(now - self.advice.sensed);
            let correction = inward_offset(self.right, self.advice.offset);
            goal = if self.right { 448 } else { 52 } + correction;
            let p = PlantState {
                tick: self.tick,
                pos_mm: pos,
                vel_mm_s: self.speed,
                obs_dist_mm: 500 - pos,
            };
            let target = AdvisorTarget {
                inference_seq: self.advice.seq,
                target_pos_mm: goal,
                max_vel_mm_s: approach_cap(self.um, self.right, self.advice.offset),
                confidence_bp: 10_000,
                phase_flags: 0,
            };
            let (safe, veto) = m1::apply_cbf_supervisor(&p, &target, 20, 6);
            let delta = (dt * 1800 / 1_000_000_000) as i64;
            self.speed = safe
                .clamp(self.speed - delta, self.speed + delta)
                .clamp(-SPEED, SPEED);
            if veto {
                self.speed = self.speed.min(safe);
                flags |= VETO;
            }
            unrestricted = self.speed;
            self.speed = self.speed.clamp(-limit, limit);
            if limit == 0 {
                self.resume_from = self.tick;
                flags |= HOLD;
                self.data[11] += 1;
            } else if unrestricted != self.speed {
                flags |= VETO;
            }
            let next = self.um + self.speed * dt as i64 / 1_000_000;
            self.um = next.clamp(20_000, 480_000);
            if self.um != next {
                self.speed = 0;
                flags |= VETO;
            }
            if self.speed != 0 {
                self.data[28] += 1;
            }
        }
        self.stamp[(self.tick % 32) as usize] = now;
        self.data[..11].copy_from_slice(&[
            self.tick,
            now,
            self.um as u64,
            self.speed as u64,
            goal as u64,
            flags,
            self.advice.tick,
            self.advice.sensed,
            self.advice.finished,
            self.advice.seq,
            missed,
        ]);
        unrestricted
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn after_late_timer(arm: u64, late: u64) -> (ReleaseWatch, u64, u64) {
        let mut w = ReleaseWatch::new(arm);
        let due = arm + 1504 * MS;
        let now = due + late;
        assert!(w.allow_timer(due - 3 * MS));
        w.resumed(due - 3 * MS, now, due);
        w.release(due, now);
        let next = due + (1 + late / PERIOD) * PERIOD;
        let full = now.saturating_add(if late + 3 * MS > 2 * PERIOD {
            1000 * MS
        } else {
            500 * MS
        });
        assert_eq!(w.probe_after, full);
        (w, next, full)
    }

    #[test]
    fn late_timer_gets_its_original_guard_until_unparked_loss() {
        for late in [1, MS, 4 * MS, 5 * MS, 5 * MS + 1, 17 * MS] {
            let (mut w, due, end) = after_late_timer(99, late);
            w.release(due, due + PERIOD - 1);
            assert!(!w.allow_timer(end - 1));
            assert!(w.allow_timer(end));
            let next = due + PERIOD;
            let now = next + PERIOD;
            w.release(next, now);
            assert!(!w.allow_timer(now + 32 * MS - 1));
            assert!(w.allow_timer(now + 32 * MS));
            assert_eq!(
                (w.sleep_losses, w.other_losses, w.no_park_losses),
                (late / PERIOD, 1, 1)
            );
            assert_eq!((w.parked_releases, w.no_park), (1, 2));
        }
    }

    #[test]
    fn no_shortcut_through_startup_work_or_a_second_timer() {
        let arm = 31 * MS;
        let mut startup = ReleaseWatch::new(arm);
        startup.release(arm, arm + 40 * MS);
        assert_eq!(startup.probe_after, arm + 1500 * MS);
        let (mut w, due, end) = after_late_timer(arm, MS);
        w.published(due - PERIOD, due + 7 * MS);
        w.release(due, due + 7 * MS);
        assert_eq!(w.probe_after, end);
        assert_eq!((w.work_losses, w.other_losses), (1, 0));
        let t = due + 8 * MS;
        w.published(due + 7 * MS, t + PERIOD);
        w.release(t, t + 2 * PERIOD);
        assert_eq!((w.work_losses, w.other_losses), (2, 1));
        assert_eq!(w.probe_after, t + 2 * PERIOD + 32 * MS);
        // A delayed *new* sleep must earn its own full envelope.
        let target = w.probe_after + 4 * MS;
        w.resumed(target - 3 * MS, target + 9 * MS, target);
        w.release(target, target + 9 * MS);
        assert_eq!(w.probe_after, target + 1009 * MS);
    }

    #[test]
    fn recovery_never_slides_or_overrides_a_wake_estimate() {
        let (mut w, due, _) = after_late_timer(11, MS);
        w.release(due, due + PERIOD);
        let boundary = w.probe_after;
        for i in [2, 4, 6, 8] {
            let next = due + i * PERIOD;
            w.release(next, next + PERIOD);
            assert_eq!(w.probe_after, boundary);
        }
        let mut pace = Pace::new();
        pace.observed(40 * MS);
        assert!(w.allow_timer(boundary));
        assert!(!pace.can_park(PERIOD));
        let (mut soon, due, end) = after_late_timer(55, MS);
        let last = due + 121 * PERIOD;
        assert!(last + PERIOD < end);
        soon.release(last, last + PERIOD);
        assert_eq!(soon.probe_after, end);
        let (mut near, _, end) = after_late_timer(u64::MAX - 1600 * MS, 1);
        near.release(u64::MAX - 12 * MS, u64::MAX - 7 * MS);
        assert_eq!(end, u64::MAX);
        assert_eq!(near.probe_after, end);
    }

    #[test]
    fn recovery_matches_an_absolute_deadline_oracle_without_catch_up() {
        let arm = 100_000_003;
        let mut seed = 103u64;
        let mut probes = 0;
        for _ in 0..30_000 {
            let mut next = || {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(123);
                seed >> 9
            };
            let late = 1 + next() % 20_000_000;
            let (mut w, due, end) = after_late_timer(arm, late);
            let due = due + PERIOD * (next() % 110);
            let mut grid = Grid {
                next: due,
                missed: 0,
            };
            let cost = next() % 14_000_000;
            let now = due + cost + next() % 17_000_000;
            let reached = (now - due) / 4_000_000;
            let last_work = cost / 4_000_000;
            w.published(due - 1000, due + cost);
            assert!(grid.due(now));
            w.release(due, now);
            let expected = if reached > last_work && end > now + 32_000_000 {
                probes += 1;
                now + 32_000_000
            } else {
                end
            };
            assert_eq!(w.probe_after, expected);
            assert_eq!(grid.missed, reached);
            assert_eq!(w.sleep_losses, late / 4_000_000);
            assert_eq!(w.work_losses, last_work);
            assert_eq!(w.other_losses, reached - last_work);
            assert_eq!(grid.next, due + 4_000_000 * (reached + 1));
            assert!(!grid.due(now));
        }
        assert!(probes > 20_000 && probes < 30_000);
    }

    #[test]
    fn polling_uses_the_source_phase_even_after_missing_releases() {
        let arm = 376119291;
        let mut p = PollCadence::new(arm);
        assert_eq!(p.due, arm);
        assert!(!p.park(arm));
        p.consumed(arm - 1);
        assert_eq!(p.due, arm);
        for i in 0..10000u64 {
            let phase = (i * 672389) % PERIOD;
            let stamp = arm + (i * 3) * PERIOD + phase;
            p.consumed(stamp);
            let edge = arm + (i * 3 + 1) * PERIOD;
            assert_eq!(p.due, edge);
            assert!(!p.park(edge - 100_000));
            assert!(!p.park(edge));
            assert!(!p.park(edge + 699_999));
            assert!(p.park(edge + 700_000));
            assert!(p.park(edge + 900 * MS));
            p.consumed(arm);
            assert_eq!(p.due, edge);
        }
        p.consumed(u64::MAX);
        assert_eq!(p.due, u64::MAX);
    }

    #[test]
    fn model_poll_sleeps_early_and_backs_off_after_a_delayed_timer() {
        let mut p = PollCadence::new(MS);
        p.consumed(MS);
        assert!(p.park(MS));
        assert!(!p.resumed(MS, 2 * MS));
        assert!(!p.park(5 * MS - 1));
        assert!(p.resumed(2 * MS, 5 * MS + 1));
        for k in 1..60 {
            let t = MS + k * PERIOD;
            p.consumed(t);
            assert!(!p.park(t));
            assert!(p.park(t + PERIOD + MS));
            assert!(!p.resumed(t + PERIOD + MS, t + PERIOD + 2 * MS));
        }
        p.consumed(301 * MS);
        assert!(p.park(301 * MS));
        assert!(!p.park(305 * MS));
    }

    #[test]
    fn early_wake_and_recovery_expire_on_real_time() {
        let mut d = ReleaseWatch::new(50 * MS);
        assert!(!d.allow_timer(1550 * MS - 1));
        assert!(d.allow_timer(1550 * MS));
        d.resumed(1550 * MS, 1552 * MS, 1553 * MS);
        assert!(d.allow_timer(1552 * MS));
        d.resumed(1552 * MS, 1555 * MS, 1553 * MS);
        assert!(!d.allow_timer(2055 * MS - 1));
        assert!(d.allow_timer(2055 * MS));
        d.release(1553 * MS, 1555 * MS);
        d.resumed(2060 * MS, 2073 * MS, 2064 * MS);
        assert!(!d.allow_timer(3073 * MS - 1));
        assert!(d.allow_timer(3073 * MS));
        d.release(2064 * MS, 2073 * MS);
        assert_eq!(
            (
                d.parks,
                d.parked_ns,
                d.delayed,
                d.sleep_losses,
                d.parked_releases
            ),
            (3, 18 * MS, 2, 2, 2)
        );
        assert_eq!(d.max_resume_late, 9 * MS);
    }
    #[test]
    fn counted_once_per_grid_crossing_with_real_stalls_and_fine_wait() {
        let mut grid = Grid {
            next: 100 * MS,
            missed: 0,
        };
        let mut d = ReleaseWatch::new(grid.next);
        let mut seed = 9u64;
        let mut end = grid.next;
        for i in 0..20000 {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let due = grid.next;
            if end < due && d.allow_timer(end) && seed % 3 != 0 {
                let resume = end + seed % 12_000_000;
                d.resumed(end, resume, due);
                end = resume;
            }
            let now = due.max(end) + ((seed >> 21) % 12_000_000);
            assert!(grid.due(now));
            d.release(due, now);
            assert_eq!(d.work_losses + d.sleep_losses + d.other_losses, grid.missed);
            assert!(d.no_park + d.parked_releases <= i + 1);
            assert!(d.no_park_losses <= grid.missed && d.launch_losses <= grid.missed);
            end = now + (seed >> 33) % 11_000_000;
            d.published(now, end);
        }
        assert!(d.work_losses > 0 && d.sleep_losses > 0 && d.other_losses > 0);
        assert!(d.parked_releases > 0 && d.no_park > 0 && d.no_park_losses > 0);
        assert_eq!(d.counters()[13], d.worst_at);
    }

    #[test]
    fn long_timer_wake_protects_next_release() {
        let mut p = Pace::new();
        assert!(p.can_park(PERIOD));
        assert!(!p.can_park(500_000));
        p.observed(u64::MAX);
        assert!(!p.can_park(PERIOD));
        for _ in 0..300 {
            p.next_cycle();
            p.observed(50_000);
        }
        assert!(p.can_park(2_000_000));
        assert!(!p.can_park(1_500_000));
        p.observed(2_999_000);
        assert!(!p.can_park(3_000_000));
    }
    #[test]
    fn no_burst_no_drift() {
        let mut g = Grid {
            next: 11,
            missed: 0,
        };
        assert!(!g.due(10));
        assert!(g.due(11));
        assert!(!g.due(12));
        assert!(g.due(11 + 7 * PERIOD + 2));
        assert!(!g.due(11 + 7 * PERIOD + 2));
        assert_eq!(g.missed, 6);
        assert_eq!(g.next, 11 + 8 * PERIOD);
    }
    #[test]
    fn stale_future_and_misbound_advice_never_moves_the_slide() {
        let mut r = Rail::new();
        r.step(MS, 0);
        let ok = Advice {
            seq: 1,
            tick: 1,
            sensed: MS,
            finished: MS + 500,
            offset: -5,
        };
        for a in [
            Advice { tick: 0, ..ok },
            Advice { tick: 2, ..ok },
            Advice {
                finished: MS - 1,
                ..ok
            },
            Advice { seq: 0, ..ok },
            Advice {
                sensed: MS + 1,
                ..ok
            },
            Advice { offset: 11, ..ok },
            Advice {
                offset: i64::MIN,
                ..ok
            },
            Advice {
                finished: MS + PERIOD + 1,
                ..ok
            },
        ] {
            assert!(!r.accept(Advice::parse(&a.bytes()), MS + PERIOD));
        }
        assert!(!r.accept(ok, MS + MODEL_TTL + 1));
        assert!(r.accept(ok, MS + PERIOD));
        assert!(!r.accept(ok, MS + PERIOD));
        r.step(MS + PERIOD, 0);
        assert_eq!(r.data[4], 443);
        assert!(r.speed > 0);
        for i in 2..=25 {
            r.step(MS + PERIOD * i, 0);
        }
        let p = r.um;
        r.step(MS + PERIOD * 26, 0);
        assert_eq!((r.um, r.speed, r.data[5]), (p, 0, HOLD));
        r.step(MS + PERIOD * 36, 9);
        assert_eq!(r.data[27], 1);
        assert_eq!(r.data[32..48].iter().sum::<u64>(), r.tick - 1);
    }
    fn estimate(tick: u64, stamp: u64) -> Advice {
        Advice {
            seq: tick,
            tick,
            sensed: stamp,
            finished: stamp + 50_000,
            offset: 7,
        }
    }

    #[test]
    fn admission_and_use_enforce_both_edges() {
        let start = 500 * MS;
        let mut r = Rail::new();
        r.data[31] = crate::slide_page::READY;
        r.step(start, 0);
        assert_eq!((r.data[31], r.data[4], r.data[5]), (0, 130, HOLD));
        let a = estimate(1, start);
        assert!(!r.accept(a, start + 8 * MS + 1));
        assert!(r.accept(a, start + 8 * MS));
        r.step(start + 8 * MS, 1);
        assert_eq!((r.data[31], r.data[5]), (8 * MS, 0));
        assert!(r.speed > 0);
        let p = r.um;
        r.step(start + 8 * MS + 1, 1);
        assert_eq!((r.um, r.speed, r.data[5]), (p, 0, HOLD));
        assert_eq!(r.data[4], ((p + 500) / 1000) as u64);
        assert!(!r.accept(estimate(2, start + 8 * MS), start + 9 * MS));
        let next = estimate(3, start + 8 * MS + 1);
        assert!(r.accept(next, start + 10 * MS));
        r.step(start + 12 * MS, 1);
        assert!(r.speed > 0);
        assert_eq!(r.data[31], 8 * MS);

        let mut r = Rail::new();
        r.step(start, 0);
        assert!(r.accept(a, start + MS));
        r.step(start + MS, 0);
        r.step(start + 2 * MS, 0);
        assert_eq!(r.data[5], 0);
        let p = r.um;
        r.step(start + 3 * MS, 0);
        assert_eq!((r.um, r.speed, r.data[5], r.data[31]), (p, 0, HOLD, 2 * MS));
    }

    #[test]
    fn decision_cannot_reappear_after_a_clock_fault() {
        let mut r = Rail::new();
        let t = 800 * MS;
        r.step(t, 0);
        assert!(r.accept(estimate(1, t), t + MS));
        // An apparent step before completion and a repeated timestamp.
        r.step(t + 5, 0);
        assert_eq!(r.data[5], HOLD);
        r.step(t + 2 * MS, 0);
        assert_eq!(r.data[5], HOLD);
        assert!(r.accept(estimate(3, t + 2 * MS), t + 3 * MS));
        r.step(t + 2 * MS, 0);
        assert_eq!(r.data[5], HOLD);
        r.step(t + MS, 0);
        r.step(t + 3 * MS, 0);
        assert_eq!((r.um, r.data[11], r.data[31]), (130_000, 6, 0));
        assert!(!r.accept(estimate(5, t + MS), t + 4 * MS));
        assert!(r.accept(estimate(6, t + 3 * MS), t + 4 * MS));
        r.step(t + 7 * MS, 0);
        assert_eq!((r.data[5], r.data[31]), (0, 4 * MS));
    }

    #[test]
    fn freeze_from_either_direction_and_resume_with_new_reading() {
        for sign in [-1, 1] {
            let mut r = Rail::new();
            r.um = 250000;
            r.right = sign > 0;
            for k in 1..=26 {
                let t = k * PERIOD;
                r.step(t, 0);
                if k < 26 {
                    assert!(r.accept(estimate(k, t), t + PERIOD));
                }
            }
            assert_eq!(r.speed, sign * 160);
            r.step(27 * PERIOD, 0);
            assert_eq!(r.speed, sign * 160);
            let pos = r.um;
            for k in 28..=228 {
                r.step(k * PERIOD, 0);
                assert_eq!((r.um, r.speed, r.data[5]), (pos, 0, HOLD));
                assert_eq!(r.data[4], ((pos + 500) / 1000) as u64);
            }
            assert!(!r.accept(estimate(227, 227 * PERIOD), 229 * PERIOD));
            assert!(r.accept(estimate(228, 228 * PERIOD), 229 * PERIOD));
            r.step(229 * PERIOD, 0);
            assert_eq!((r.speed, r.data[5], r.data[31]), (sign * 7, 0, 8 * MS));
        }
    }

    #[test]
    fn jitter_and_missing_updates_match_independent_window() {
        let mut r = Rail::new();
        let mut t = MS;
        let mut previous = 0;
        let mut last = 0;
        let mut source = 0;
        let mut worst = 0;
        let mut holds = 0;
        for k in 1..=20_000_u64 {
            let dt = [
                4_000_000, 3_900_000, 4_100_000, 8_000_001, 900_000, 4_000_000, 3_700_000,
                7_999_999, 21_000_000, 4_000_000,
            ][(k % 10) as usize];
            t += dt;
            if k > 1 && k % 7 < 4 {
                let ok = r.accept(estimate(k - 1, previous), t);
                assert_eq!(ok, dt <= 8_000_000);
                if ok {
                    last = k - 1;
                    source = previous;
                }
            }
            let use_it = last != 0 && k - last <= 2 && t - source <= 8_000_000;
            let before = r.um;
            r.step(t, 0);
            if use_it {
                worst = worst.max(t - source);
                assert_eq!(r.data[5] & HOLD, 0);
            } else {
                last = 0;
                holds += 1;
                assert_eq!((r.um, r.speed, r.data[5]), (before, 0, HOLD));
            }
            assert_eq!((r.data[31], r.data[11]), (worst, holds));
            previous = t;
        }
        assert!(holds > 1000 && holds < 19_000);
    }

    #[test]
    fn live_round_trip_both_directions() {
        let mut r = Rail::new();
        let mut m = Model::new();
        let mut extrema = (i64::MAX, i64::MIN);
        for i in 1..=9000 {
            let now = PERIOD * i;
            r.step(now, 0);
            let w = crate::slide_cdr::encode(now, r.um as u64, r.speed).unwrap();
            let (s, p, v) = crate::slide_cdr::decode(&w).unwrap();
            let a = Advice {
                seq: i,
                tick: i,
                sensed: s,
                finished: s + 10_000,
                offset: m.infer(i, p, v),
            };
            assert!(r.accept(Advice::parse(&a.bytes()), now + PERIOD));
            assert!((20_000..=480_000).contains(&r.um) && r.speed.abs() <= 160);
            extrema = (extrema.0.min(v), extrema.1.max(v));
        }
        assert_eq!(extrema, (-160, 160));
        assert_eq!(r.data[11], 1);
        assert_eq!(r.data[26], 9000);
        assert_eq!(r.data[48..64].iter().sum::<u64>(), 9000);
    }
}

#[cfg(test)]
mod braking {
    use super::*;

    // The prior benchmark was insensitive to position on this slide.
    // Exercise the real feature packer, not an algebraic substitute.
    fn prior_input(tick: u64, pos_mm: i64, vel_mm_s: i64) -> [i8; m1_infer::IN_DIM] {
        let mut x = [0; m1_infer::IN_DIM];
        m1_infer::features(
            m1_infer::PlantView {
                tick,
                pos_mm,
                vel_mm_s,
                obs_dist_mm: 500 - pos_mm,
            },
            &mut x,
        );
        x
    }

    #[test]
    fn legacy_position_cancels_and_all_offsets_saturate() {
        for t in [1, 8192, u64::MAX] {
            for v in [-160, -1, 0, 1, 160] {
                let same = prior_input(t, 250, v);
                for pos in 20..=480 {
                    assert_eq!(same, prior_input(t, pos, v));
                }
            }
        }
        for right in [true, false] {
            for pos in 20..=480 {
                if (right && pos >= 416) || (!right && pos <= 84) {
                    continue;
                }
                let p = PlantState {
                    tick: 3,
                    pos_mm: pos,
                    vel_mm_s: 0,
                    obs_dist_mm: 500 - pos,
                };
                for offset in -10..=10 {
                    let target = AdvisorTarget {
                        inference_seq: 2,
                        target_pos_mm: if right { 448 } else { 52 } + offset,
                        max_vel_mm_s: 160,
                        confidence_bp: 10_000,
                        phase_flags: 0,
                    };
                    assert_eq!(
                        m1::apply_cbf_supervisor(&p, &target, 20, 6),
                        (if right { 160 } else { -160 }, false)
                    );
                }
            }
        }
    }

    #[test]
    fn integer_splits_track_continuous_envelope_without_timing_signal() {
        let mut m = Model::new();
        assert_eq!(core::mem::size_of_val(&m), 0);
        let mut used = [0u32; 11];
        for d in -2_000i64..=18_000 {
            let level = m.infer(0, (84_000 + d) as u64, 0);
            let expected = (2500.0 + 1.9 * d.max(0) as f64).sqrt().min(160.0);
            assert!((0..=10).contains(&level));
            used[level as usize] += 1;
            assert!(((160 - 11 * level) as f64 - expected).abs() < 5.8);
            assert_eq!(m.infer(u64::MAX, (416_000 - d) as u64, 0), -level);
        }
        assert!(used.into_iter().all(|n| n > 0));
        assert_eq!(m.infer(3, 250_000, i64::MAX), 0);
        assert_eq!(m.infer(3, 0, i64::MIN), 10);
        assert_eq!(m.infer(3, u64::MAX, i64::MAX), -10);
        assert_ne!(m.infer(5, 405_000, 160), m.infer(5, 250_000, 160));
        assert!(m.infer(5, 415_000, 160) < m.infer(5, 415_000, -160));
    }

    #[test]
    fn mirrored_observations_respond_monotonically_to_approach() {
        let mut model = Model::new();
        for i in 0..=320 {
            let v = i - 160;
            let mut prev = 0;
            for p in (250_000..=480_000).step_by(83) {
                let off = model.infer(2, p, v);
                assert_eq!(model.infer(9000, 500_000 - p, -v), -off);
                assert!(off <= prev && off >= -10);
                assert_eq!(off, model.infer(19, p, v));
                if v < 160 {
                    assert!(model.infer(3, p, v + 1) <= off);
                }
                if v <= 0 {
                    assert_eq!(model.infer(4, p, 0), off);
                }
                prev = off;
            }
            assert_eq!(prev, -10);
        }
    }

    #[test]
    fn advice_never_raises_speed_and_applies_only_at_the_approaching_end() {
        for o in [i64::MIN, -11, -10, -1, 0, 1, 10, 11, i64::MAX] {
            for x in [
                20_000, 84_000, 102_000, 102_001, 250_000, 397_999, 398_000, 416_000, 480_000,
            ] {
                for right in [true, false] {
                    let y = approach_cap(x, right, o);
                    assert!((50..=160).contains(&y));
                    if (right && (x < 398_000 || o >= 0)) || (!right && (x > 102_000 || o <= 0)) {
                        assert_eq!(y, 160);
                    } else {
                        assert_eq!(y, 160 - 11 * o.clamp(-10, 10).abs());
                    }
                }
            }
        }
    }

    // The previous controller's response equals offset zero, proven above
    // for every allowable offset and reachable rounded position. Compare
    // it with real inference through admission, CDR and the local guard.
    fn trace(period: u64, learned: bool, alternate: bool) -> ([i64; 2], usize, usize) {
        let mut r = Rail::new();
        let mut m = Model::new();
        let mut peaks = [i64::MIN; 2];
        let mut turns = 0;
        let mut cruise = 0;
        for i in 1..=9000 {
            let t = i * period;
            let (dir, before, speed) = (r.right, r.um, r.speed);
            r.step(t, 0);
            if r.right != dir {
                turns += 1;
            }
            if i > 1 {
                assert_eq!(r.data[5], 0);
                assert!((r.speed - speed).abs() <= (period * 1800 / 1_000_000_000) as i64);
                assert!(r.speed.abs() <= 160);
                assert_eq!(r.um, before + r.speed * period as i64 / 1_000_000);
            }
            if r.speed.abs() == 160 {
                cruise += 1;
            }
            peaks[0] = peaks[0].max(84_000 - r.um);
            peaks[1] = peaks[1].max(r.um - 416_000);
            let c = crate::slide_cdr::encode(t, r.um as u64, r.speed).unwrap();
            let (stamp, p, v) = crate::slide_cdr::decode(&c).unwrap();
            let a = Advice {
                seq: i,
                tick: i,
                sensed: stamp,
                finished: t + 1000,
                offset: if learned { m.infer(i, p, v) } else { 0 },
            };
            if !alternate || i % 2 == 1 {
                assert!(r.accept(Advice::parse(&a.bytes()), t + period));
            }
        }
        assert_eq!(r.data[11], 1);
        (peaks, turns, cruise)
    }

    #[test]
    fn both_ends_brake_with_fresh_and_delayed_decisions() {
        for (ms, alternate) in [
            (3, false),
            (4, false),
            (5, false),
            (6, false),
            (3, true),
            (4, true),
        ] {
            let (old, n, fast) = trace(ms * MS, false, alternate);
            let (new, k, cruise) = trace(ms * MS, true, alternate);
            println!("slide ms={ms} alternate={alternate} old_um={old:?} new_um={new:?} turns={n}/{k} cruise={fast}/{cruise}");
            assert!(n >= 10 && k >= n && cruise > 6500 && fast > 6500);
            for i in 0..2 {
                assert!(old[i] >= 6000 && (0..2000).contains(&new[i]) && new[i] * 5 < old[i] * 2);
            }
        }
    }

    #[test]
    fn stale_or_superseded_braking_cannot_restart_motion() {
        for right in [true, false] {
            let mut r = Rail::new();
            r.um = if right { 415_000 } else { 85_000 };
            r.right = right;
            r.step(PERIOD, 0);
            let mut m = Model::new();
            let a = Advice {
                seq: 1,
                tick: 1,
                sensed: PERIOD,
                finished: PERIOD + 10_000,
                offset: m.infer(1, r.um as u64, 0),
            };
            assert!(a.offset.abs() > 0);
            assert!(r.accept(a, 2 * PERIOD));
            r.step(2 * PERIOD, 0);
            assert_eq!(r.speed.abs(), 7);
            r.step(3 * PERIOD, 0);
            assert_eq!(r.speed.abs(), 14);
            let p = r.um;
            r.step(3 * PERIOD + 1, 0);
            assert_eq!((r.um, r.speed, r.data[5]), (p, 0, HOLD));
            assert!(!r.accept(Advice { seq: 2, ..a }, 4 * PERIOD));
            r.step(4 * PERIOD, 0);
            assert_eq!((r.um, r.speed, r.data[5]), (p, 0, HOLD));
            let fresh = Advice {
                seq: 3,
                tick: r.tick,
                sensed: 4 * PERIOD,
                finished: 4 * PERIOD + 600,
                offset: m.infer(r.tick, p as u64, 0),
            };
            assert!(r.accept(fresh, 5 * PERIOD));
            r.step(5 * PERIOD, 0);
            assert_eq!(r.speed.abs(), 7);
        }
    }
    #[test]
    fn fresh_previous_side_offset_cannot_shift_the_new_destination() {
        for right in [true, false] {
            for offer_new in [false, true] {
                let mut r = Rail::new();
                r.right = right;
                r.um = if right { 415_420 } else { 84_580 };
                r.step(PERIOD, 0);
                let mut model = Model::new();
                let old_sign = if right { 1 } else { -1 };
                r.speed = 56 * old_sign;
                let offset = model.infer(1, r.um as u64, r.speed);
                assert_eq!(offset, -10 * old_sign);
                assert!(r.accept(
                    Advice {
                        seq: 1,
                        tick: 1,
                        sensed: PERIOD,
                        finished: PERIOD + 1,
                        offset
                    },
                    2 * PERIOD
                ));
                r.step(2 * PERIOD, 0);
                assert_eq!(r.right, right);
                assert_eq!(r.data[4], if right { 438 } else { 62 });
                assert_eq!((r.speed, r.data[5]), (50 * old_sign, 0));
                if offer_new {
                    let now = 2 * PERIOD;
                    let offset = model.infer(2, r.um as u64, r.speed);
                    assert!(r.accept(
                        Advice {
                            seq: 2,
                            tick: 2,
                            sensed: now,
                            finished: now + 1,
                            offset
                        },
                        3 * PERIOD
                    ));
                }
                r.step(3 * PERIOD, 0);
                assert_eq!(r.right, !right);
                assert_eq!((r.speed, r.data[5]), (43 * old_sign, 0));
                assert_eq!(r.data[6], if offer_new { 2 } else { 1 });
                assert_eq!(r.data[4], if right { 52 } else { 448 });
            }
        }
    }

    #[test]
    fn goal_and_cap_always_reflect_the_same_effective_decision() {
        for right in [true, false] {
            for start in [
                84_501, 88_000, 102_000, 102_001, 250_000, 397_999, 398_000, 405_000, 415_499,
            ] {
                for offset in -10..=10 {
                    let mut r = Rail::new();
                    r.um = start;
                    r.right = right;
                    r.step(PERIOD, 0);
                    let sign = if right { 1 } else { -1 };
                    r.speed = sign * 160;
                    assert!(r.accept(
                        Advice {
                            seq: 1,
                            tick: 1,
                            sensed: PERIOD,
                            finished: PERIOD + 1,
                            offset
                        },
                        2 * PERIOD
                    ));
                    r.step(2 * PERIOD, 0);
                    let active = if (right && start >= 398_000 && offset < 0)
                        || (!right && start <= 102_000 && offset > 0)
                    {
                        offset
                    } else {
                        0
                    };
                    let goal = if right { 448 } else { 52 };
                    let inward = if sign * offset < 0 { offset } else { 0 };
                    assert_eq!(r.data[4] as i64, goal + inward);
                    if active != 0 {
                        assert_eq!(active, inward);
                    }
                    assert_eq!(r.speed, sign * (if active != 0 { 153 } else { 160 }));
                    assert_eq!(r.data[5], 0);
                }
            }
        }
    }
}
