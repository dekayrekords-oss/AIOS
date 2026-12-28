//! One virtual RGB sensor, completely internal to the opt-in guest.
//! Camera exposure and best-effort observation run on the BSP. Pixels for
//! the UI must match the exact controller receipt, even during a stall.
use super::onboard_wire::{screen, Stats};
use super::{robot_packet, vision_policy as policy, vision_scene as scene, vision_wire::*};
use alloc::vec::Vec;

// One-way telemetry in the explicit QEMU profile. No receiver, instruction,
// host-buffer mapping or physical device. Never used by an AP or IRQ.
pub(super) fn trace(kind: u8, values: &[u64]) {
    if values.len() > WIDTH {
        return;
    }
    let mut msg = [0u8; 8 + WIDTH * 8];
    msg[..4].copy_from_slice(b"EYE1");
    msg[4] = kind;
    msg[5] = values.len() as u8;
    let n = 6 + 8 * values.len();
    for (out, v) in msg[6..n].chunks_exact_mut(8).zip(values) {
        out.copy_from_slice(&v.to_le_bytes())
    }
    let check = robot_packet::crc(&msg[..n]);
    msg[n..n + 2].copy_from_slice(&check.to_le_bytes());
    #[cfg(target_os = "uefi")]
    for &octet in &msg[..n + 2] {
        // Opt-in virtual debug console, configured as an output-only file.
        unsafe {
            core::arch::asm!("out dx, al",in("dx")0xe9u16,in("al")octet,options(nomem,nostack,preserves_flags))
        }
    }
}

pub struct Display<'a> {
    pub reading: Reading,
    pub cap: u64,
    pub why: u64,
    pub tick: u64,
    pub age: u64,
    pub pixels: &'a Rgb,
}
pub struct Feed {
    frames: Vec<u16>,
    ids: [Id; FRAME_SLOTS],
    armed_at: u64,
    last_source: [u64; 2],
    slot: u64,
    captured: u64,
    missed: u64,
    sent: u64,
    dropped: u64,
    sample: Entry,
    draw: u64,
    presented: u64,
    // Serial of the photograph in the most recently transferred panel.
    // A visible gap, invalid receipt or expired exposure clears it.
    visible: u64,
}
impl Feed {
    pub fn new() -> Result<Self, &'static str> {
        let mut frames = Vec::new();
        frames
            .try_reserve_exact(FRAME_SLOTS * PIXELS)
            .map_err(|_| "camera RAM")?;
        frames.resize(FRAME_SLOTS * PIXELS, 0);
        Ok(Self {
            frames,
            ids: [Id::default(); FRAME_SLOTS],
            armed_at: 0,
            last_source: [0; 2],
            slot: 0,
            captured: 0,
            missed: 0,
            sent: 0,
            dropped: 0,
            sample: [0; WIDTH],
            draw: 0,
            presented: 0,
            visible: 0,
        })
    }
    pub fn service(
        &mut self,
        cam: &Camera,
        book: &Journal,
        arm: u64,
        lab: bool,
        now: u64,
        source: Option<&Stats>,
    ) {
        if arm == 0 || now < arm {
            return;
        }
        if self.armed_at == 0 {
            // Receipts can be ready before the first joint publication.
            // Start the trace independently of the first valid exposure.
            self.armed_at = arm;
            trace(b'A', &[arm, PERIOD, TTL, W as u64, H as u64, lab as u64]);
        }
        if self.armed_at == arm {
            self.expose(cam, source, now, lab);
        }
        self.drain(book);
    }
    fn expose(&mut self, cam: &Camera, source: Option<&Stats>, now: u64, lab: bool) {
        let seq = (now - self.armed_at) / PERIOD + 1;
        if seq <= self.slot {
            return;
        }
        // A successful seqlock read can still be the startup sentinel.
        // Do not consume this slot until a fresh, distinct report exists.
        let Some(s) = source else { return };
        if s[0] <= self.last_source[0]
            || s[1] <= self.last_source[1]
            || s[1] < self.armed_at
            || screen(s, 0, now).is_none()
        {
            return;
        }
        let [tick, um] = [s[0], s[2]];
        self.missed += seq - self.slot - 1;
        self.slot = seq;
        if !scene::silent(seq, lab) {
            let idx = seq as usize % FRAME_SLOTS;
            let buffer = &mut self.frames[idx * PIXELS..(idx + 1) * PIXELS];
            if let Ok(out) = <&mut Rgb>::try_from(buffer) {
                self.ids[idx] = Id::default();
                scene::snapshot(out, seq, um, lab);
                if let Some(id) = cam.publish(seq, now, out) {
                    self.last_source = [tick, s[1]];
                    self.captured += 1;
                    self.ids[idx] = id;
                    trace(b'C', &[seq, now, id.check, tick, um]);
                }
            }
        }
    }
    pub fn drain(&mut self, book: &Journal) {
        if self.armed_at == 0 {
            return;
        }
        let total = book.total();
        if total <= self.sent {
            return;
        }
        if total - self.sent > RECEIPTS as u64 {
            self.dropped += total - self.sent - RECEIPTS as u64;
            self.sent = total - RECEIPTS as u64;
        }
        for i in self.sent + 1..=total {
            let Some(row) = book.get(i) else { break };
            trace(b'R', &row);
            self.sent = i;
        }
    }
    pub fn select(&mut self, book: &Journal, tick: u64, now: u64) {
        // Bound the display by the accepted motion tick. A receipt may have
        // just been published ahead of the corresponding report.
        self.draw = now;
        self.sample = [0; WIDTH];
        let latest = book.total().min(self.sent);
        for i in (latest.saturating_sub(RECEIPTS as u64 - 1).max(1)..=latest).rev() {
            if let Some(row) = book.get(i).filter(|r| r[11] <= tick && r[12] <= now) {
                self.sample = row;
                break;
            }
        }
    }
    pub fn view(&self) -> Option<Display<'_>> {
        let r = self.sample;
        if r[0] == 0 || matches!(r[10], policy::BOOT | policy::INVALID | policy::STALE) {
            return None;
        }
        let reading = Reading::decode(core::array::from_fn(|i| r[i + 1]))?;
        let (limit, kind) = policy::limit(reading.pred);
        // Never mix an untrusted label or a decision from another release
        // with the retained image. A warming-up gate may only be tighter.
        let matches_policy = if r[9] == limit {
            r[10] == kind
        } else {
            r[9] < limit && matches!(r[9], 0 | policy::CRAWL) && r[10] == policy::ARMING
        };
        if !matches_policy
            || reading.end > r[12]
            || !reading.id.unexpired(r[12])
            || (r[16] as i64).unsigned_abs() > r[9]
        {
            return None;
        }
        let idx = reading.id.seq as usize % FRAME_SLOTS;
        if self.ids[idx] != reading.id || !reading.id.unexpired(self.draw) {
            return None;
        }
        let pixels = <&Rgb>::try_from(&self.frames[idx * PIXELS..(idx + 1) * PIXELS]).ok()?;
        Some(Display {
            reading,
            cap: r[9],
            why: r[10],
            tick: r[11],
            age: self.draw - reading.id.ns,
            pixels,
        })
    }
    pub fn status(&self) -> &'static str {
        match self.sample[10] {
            policy::STALE => "Camera expired",
            policy::INVALID => "Check failed",
            policy::BOOT => "Starting",
            _ => "No fresh view",
        }
    }
    // Do not assume a selected or painted frame reached the display. The
    // caller also requires a clean acknowledged panel and a newer motion tick.
    pub(super) fn repeats_picture(&self) -> bool {
        self.visible != 0 && self.visible == self.sample[0] && self.view().is_some()
    }
    pub fn presented(&mut self, tick: u64, ns: u64) {
        let seq = self.view().map_or(0, |v| v.reading.id.seq);
        self.visible = if seq == 0 { 0 } else { self.sample[0] };
        if self.sample[0] == 0 || self.sample[0] == self.presented {
            return;
        }
        self.presented = self.sample[0];
        trace(b'P', &[self.presented, seq, tick, self.draw, ns])
    }
    pub fn finish(&mut self, book: &Journal, state: Option<[u64; 12]>) {
        self.drain(book);
        let s = state.unwrap_or([0; 12]);
        trace(
            b'Z',
            &[
                self.slot,
                self.captured,
                self.missed,
                self.sent,
                self.dropped,
                s[8],
                s[9],
                s[10],
            ],
        );
    }
}
