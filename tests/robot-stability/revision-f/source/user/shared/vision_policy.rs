//! The vision process reports facts only. This policy runs on the virtual
//! controller, using the controller's clock and a read-only sensor receipt.
//! No code here selects a direction, starts a slide or changes the M1 lease.
#[cfg(not(target_os = "uefi"))]
use super::vision_wire::{Camera, Reading, TTL};
use super::vision_wire::{Prediction, BLIND, UNKNOWN};
pub const OPEN: u64 = 160;
pub const CRAWL: u64 = 48;
pub const BOOT: u64 = 0;
pub const CLEAR: u64 = 1;
pub const SIDE: u64 = 2;
pub const BLOCKED: u64 = 3;
pub const UNFAMILIAR: u64 = 4;
pub const LOST: u64 = 5;
pub const STALE: u64 = 6;
pub const INVALID: u64 = 7;
pub const ARMING: u64 = 8;
pub const fn action(reason: u64) -> &'static str {
    match reason {
        BOOT => "Starting",
        CLEAR => "Clear",
        SIDE => "Slow",
        BLOCKED => "Obstacle",
        UNFAMILIAR => "Unknown",
        LOST => "No image",
        STALE => "Expired",
        ARMING => "Checking",
        _ => "Invalid",
    }
}
pub fn limit(pred: Prediction) -> (u64, u64) {
    if !pred.valid() {
        return (0, INVALID);
    }
    match pred.label {
        BLIND => (0, LOST),
        UNKNOWN => (0, UNFAMILIAR),
        0 => (OPEN, CLEAR),
        _ => {
            // The middle 24 px are always protected, even under a wrong name.
            // Use a wider caution margin for the two toy vehicles.
            let extra = if matches!(pred.label, 2 | 3) { 5 } else { 0 };
            let left = u16::from(pred.rect.x);
            if left < 60 + extra && left + u16::from(pred.rect.w) > 36 - extra {
                (0, BLOCKED)
            } else {
                (CRAWL, SIDE)
            }
        }
    }
}
#[cfg(not(target_os = "uefi"))]
pub struct Gate {
    arm: u64,
    lo: u64,
    last: Reading,
    last_check: u64,
    // Exposure time and proposed limit for the previous two accepted frames.
    window: [(u64, u64); 2],
    pub cap: u64,
    pub reason: u64,
    pub frames: u64,
    pub skipped: u64,
}
#[cfg(not(target_os = "uefi"))]
impl Gate {
    pub fn new(arm: u64) -> Self {
        Self {
            arm,
            lo: arm,
            last: Reading::default(),
            last_check: 0,
            window: [(0, 0); 2],
            cap: 0,
            reason: BOOT,
            frames: 0,
            skipped: 0,
        }
    }
    pub fn latest(&self) -> Reading {
        self.last
    }
    fn stop(&mut self, now: u64, why: u64) {
        if self.reason != why {
            self.lo = self.lo.max(now)
        }
        self.window = [(0, 0); 2];
        self.cap = 0;
        self.reason = why;
    }
    /// True iff a new frame or policy transition needs a receipt. No loop
    /// depends on the producer. Reading never grants motion when invalid.
    pub fn check(&mut self, raw: Option<[u64; 12]>, camera: &Camera, now: u64) -> bool {
        let was = (self.reason, self.last.id.seq, self.cap);
        self.update(raw, camera, now);
        was != (self.reason, self.last.id.seq, self.cap)
    }
    fn update(&mut self, raw: Option<[u64; 12]>, camera: &Camera, now: u64) {
        if now < self.arm || now < self.last_check {
            self.stop(self.last_check, INVALID);
            return;
        }
        self.last_check = now;
        let Some(raw) = raw else {
            self.stop(now, INVALID);
            return;
        };
        if raw[0] == 0 && raw[11] == super::vision_wire::READY && self.last.id.seq == 0 {
            if now - self.arm >= TTL {
                self.stop(now, STALE)
            }
            return;
        }
        let Some(r) = Reading::decode(core::array::from_fn(|i| raw[i])) else {
            self.stop(now, INVALID);
            return;
        };
        if r.id == self.last.id && r == self.last {
            if !r.id.unexpired(now) {
                self.stop(now, STALE)
            }
            return;
        }
        if r.id.seq <= self.last.id.seq
            || r.id.ns <= self.last.id.ns
            || r.end > now
            || r.id.ns < self.arm
            || r.id.ns < self.lo
            || !camera.confirms(r.id)
        {
            self.stop(now, INVALID);
            return;
        }
        if !r.id.unexpired(now) {
            self.stop(now, STALE);
            return;
        }
        if r.id.seq != self.last.id.seq + 1
            || r.id.ns - self.last.id.ns >= TTL
            || !self.last.id.unexpired(now)
        {
            self.window = [(0, 0); 2]
        }
        self.skipped += r.id.seq - self.last.id.seq - 1;
        self.last = r;
        self.frames += 1;
        let (proposal, kind) = limit(r.pred);
        // A tightening is immediate. To relax, all three distinct, consecutive
        // observations must permit at least the new ceiling. Duplicates never vote.
        let [(first_ns, first), (_, second)] = self.window;
        let ceiling = proposal.min(first).min(second);
        // A delayed third frame can arrive while its predecessor is fresh
        // but the first vote has expired. Never raise on that old vote.
        // Accepted exposure times increase strictly and never exceed now.
        if ceiling <= self.cap || now - first_ns < TTL {
            self.cap = ceiling;
        }
        self.window = [self.window[1], (r.id.ns, proposal)];
        self.reason = if self.cap < proposal { ARMING } else { kind };
    }
}
