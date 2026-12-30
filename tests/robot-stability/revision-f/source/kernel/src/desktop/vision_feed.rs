//! One virtual RGB sensor, completely internal to the opt-in guest.
//! Camera exposure and best-effort observation run on the BSP. Pixels for
//! the UI must match the exact controller receipt, even during a stall.
use super::onboard_wire::{screen, Stats};
use super::{robot_packet, vision_policy as policy, vision_scene as scene, vision_wire::*};
use alloc::vec::Vec;

// One-way telemetry in the explicit QEMU profile. No receiver, instruction,
// host-buffer mapping or physical device. Never used by an AP or IRQ.
// Preallocate one C/R/P set per camera frame plus the terminal capture.
// A single measured epoch drains only after the measured work has ended.
const MINUTES: usize = super::slide_page::SERVO_COUNT / 60_000;
const TRACE_CAP: usize = MINUTES * 512 * 1024;
const _: () = assert!((MINUTES * 1800 + 1) * (2 * 48 + 8 * (1 + WIDTH)) <= TRACE_CAP);

fn encode_trace(kind: u8, values: &[u64], dst: &mut [u8]) -> Option<usize> {
    if values.len() > WIDTH { return None; }
    let n = 6 + 8 * values.len();
    let msg = dst.get_mut(..n + 2)?;
    msg[..4].copy_from_slice(b"EYE1");
    msg[4] = kind;
    msg[5] = values.len() as u8;
    for (out, v) in msg[6..n].chunks_exact_mut(8).zip(values) {
        out.copy_from_slice(&v.to_le_bytes())
    }
    let check = robot_packet::crc(&msg[..n]);
    msg[n..n + 2].copy_from_slice(&check.to_le_bytes());
    Some(n+2)
}

// The half-hour trace exceeds the normal kernel heap. Reserve ordinary
// zero-filled frames through the existing headroom check. This kernel
// owner is never made into a user grant, mapped for DMA or cloned.
#[cfg(target_os = "uefi")]
struct TracePages {
    id: u64,
    base: usize,
}
#[cfg(target_os = "uefi")]
impl Drop for TracePages {
    fn drop(&mut self) {
        let _ = crate::mm::shared_channel::release_handle_ref(self.id);
    }
}
#[cfg(target_os = "uefi")]
impl TracePages {
    fn reserve() -> Result<Self, &'static str> {
        use crate::mm::shared_channel as shm;
        const PAGES: u64 = TRACE_CAP as u64 / 4096;
        const _: () = assert!(TRACE_CAP % 4096 == 0 && PAGES <= 16384);
        let mut owner = Self { id: shm::create_with_flags(PAGES, 0)?, base: 0 };
        let addr = shm::phys_base(owner.id).ok_or("camera trace backing")?;
        owner.base = usize::try_from(addr).map_err(|_| "camera trace address")?;
        if shm::page_count(owner.id) != Some(PAGES) || owner.base == 0
            || owner.base % 4096 != 0 || owner.base.checked_add(TRACE_CAP).is_none()
        {
            return Err("camera trace extent");
        }
        Ok(owner)
    }
    fn view(&self) -> &[u8] {
        // SAFETY: a single retained contiguous identity-mapped region,
        // never granted. The slice cannot outlive the owning batch.
        unsafe { core::slice::from_raw_parts(self.base as *const u8, TRACE_CAP) }
    }
    fn view_mut(&mut self) -> &mut [u8] {
        // SAFETY: same extent. The BSP owns the only writable reference.
        unsafe { core::slice::from_raw_parts_mut(self.base as *mut u8, TRACE_CAP) }
    }
}

struct TraceBatch {
    storage: Vec<u8>,
    #[cfg(target_os = "uefi")]
    pages: Option<TracePages>,
    used: usize,
    records: u64,
    rejected: u64,
    marker: u64,
    arm_stamp: [u64; 2],
    image_stamp: [u64; 2],
}
impl TraceBatch {
    fn reserve() -> Result<Self, &'static str> {
        let mut storage = Vec::new();
        let paged = cfg!(target_os = "uefi") && MINUTES == 30;
        #[cfg(target_os = "uefi")]
        let pages = if paged { Some(TracePages::reserve()?) } else { None };
        if !paged {
            storage.try_reserve_exact(TRACE_CAP).map_err(|_| "camera trace RAM")?;
            storage.resize(TRACE_CAP, 0);
        }
        Ok(Self { storage,
            #[cfg(target_os = "uefi")]
            pages,
            used:0, records:0, rejected:0, marker:0, arm_stamp:[0;2], image_stamp:[0;2] })
    }
    fn remaining(&mut self) -> &mut [u8] {
        #[cfg(target_os = "uefi")]
        if let Some(owner) = self.pages.as_mut() {
            return &mut owner.view_mut()[self.used..];
        }
        &mut self.storage[self.used..]
    }
    fn push(&mut self, kind:u8, values:&[u64]) -> Option<[u64;2]> {
        let valid = match kind {
            b'C' | b'P' => values.len()==5,
            b'R' => values.len()==WIDTH,
            _ => false,
        };
        // Preserve the complete prefix on any error. A missing marker or
        // a nonzero rejection count invalidates the whole measurement.
        if self.rejected==0 && valid {
            if let Some(n)=encode_trace(kind,values,self.remaining()) {
                self.used+=n;
                self.records+=1;
                if kind==b'C' && self.marker==0 && values[0]>=120 {
                    self.marker=values[0];
                    return Some([values[0],values[1]]);
                }
                return None;
            }
        }
        self.rejected=self.rejected.saturating_add(1);
        None
    }
    fn bytes(&self) -> &[u8] {
        #[cfg(target_os = "uefi")]
        if let Some(owner) = self.pages.as_ref() {
            return &owner.view()[..self.used];
        }
        &self.storage[..self.used]
    }
    fn summary(&self) -> [u64;5] {
        // Order-sensitive transport checksum, computed only after capture.
        let sum=self.bytes().iter().fold(0u64, |v,&b|
            v.rotate_left(7).wrapping_mul(257).wrapping_add(u64::from(b)));
        [self.records,self.used as u64,self.rejected,self.marker,sum]
    }
}

// Sample around the first byte only. The receiver may observe that byte
// before it can see a complete packet, especially for the retired backlog.
// These diagnostics cannot supply credits to any consumer.
fn stamp_first(bytes: &[u8], mut now: impl FnMut() -> u64, mut emit: impl FnMut(&[u8])) -> [u64; 2] {
    let Some((first, rest)) = bytes.split_first() else { return [0; 2] };
    let lo = now();
    core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
    emit(core::slice::from_ref(first));
    core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
    let hi = now();
    if !rest.is_empty() { emit(rest); }
    [lo, hi]
}

pub(super) fn trace(kind: u8, values: &[u64]) {
    let mut msg = [0u8; 8 + WIDTH * 8];
    if let Some(n)=encode_trace(kind,values,&mut msg) {
        emit_trace(&msg[..n]);
    }
}

fn emit_trace(bytes:&[u8]) {
    #[cfg(not(target_os = "uefi"))]
    let _=bytes;
    #[cfg(target_os = "uefi")]
    for &octet in bytes {
        // Opt-in virtual debug console, configured as an output-only file.
        unsafe {
            core::arch::asm!("out dx, al",in("dx")0xe9u16,in("al")octet,options(nomem,nostack,preserves_flags))
        }
    }
}

fn timed_emit_trace(bytes: &[u8]) -> [u64; 2] {
    #[cfg(target_os = "uefi")]
    { stamp_first(bytes, crate::syscall::clock_ns_now, emit_trace) }
    // The host renderer imports this module without the kernel or I/O port.
    // Zero means the clock was unavailable and is never a usable sample.
    #[cfg(not(target_os = "uefi"))]
    { stamp_first(bytes, || 0, emit_trace) }
}

fn timed_trace(kind: u8, values: &[u64], pair: Option<&mut [u64; 2]>) {
    if let Some(slot) = pair {
        let mut msg = [0u8; 8 + WIDTH * 8];
        if let Some(n) = encode_trace(kind, values, &mut msg) {
            *slot = timed_emit_trace(&msg[..n]);
        }
    } else {
        trace(kind, values);
    }
}

fn first_arm(announced:&mut u64, arm:u64) -> bool {
    if *announced!=0 || arm==0 { return false; }
    *announced=arm;
    true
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
    backlog: Option<TraceBatch>,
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
    // A valid picture can be present in the retained client even while
    // another window covers it. Only visible pictures can earn a P record.
    retained: u64,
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
            backlog: None,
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
            retained: 0,
            visible: 0,
        })
    }
    pub(super) fn trace_region(&self) -> Option<u64> {
        #[cfg(target_os = "uefi")]
        { self.backlog.as_ref()?.pages.as_ref().map(|p| p.id) }
        #[cfg(not(target_os = "uefi"))]
        { None }
    }
    pub fn for_servo() -> Result<Self, &'static str> {
        let mut feed=Self::new()?;
        feed.backlog=Some(TraceBatch::reserve()?);
        // Touch the camera renderer in storage that has no published ID.
        // This is prior to the grant and does not advance the sensor.
        let scratch: &mut Rgb=(&mut feed.frames[..PIXELS]).try_into().map_err(|_|"camera geometry")?;
        for seq in [1,19,37] {
            scene::snapshot(scratch,seq,130_000,true);
            let _=core::hint::black_box(&*scratch);
        }
        scratch.fill(0);
        Ok(feed)
    }
    fn record(&mut self,kind:u8,values:&[u64]) {
        if let Some(batch)=self.backlog.as_mut() {
            // A live exposure trigger for the optional software screenshot.
            // Match it to this same exposure in the complete retired stream.
            if let Some(marker)=batch.push(kind,values) { timed_trace(b'L', &marker, Some(&mut batch.image_stamp)); }
        } else {
            trace(kind,values);
        }
    }
    // In the servo profile, send the start marker in the existing
    // lead time, after the lease is fixed. Exposing the first real image
    // still requires the original clock, sequence and freshness checks.
    pub(super) fn announce(&mut self, arm:u64, lab:bool) {
        if first_arm(&mut self.armed_at,arm) {
            timed_trace(b'A', &[arm, PERIOD, TTL, W as u64, H as u64, lab as u64],
                self.backlog.as_mut().map(|batch| &mut batch.arm_stamp));
        }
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
        self.announce(arm,lab);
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
        let visual = super::slide_page::stimulus(seq, lab && self.backlog.is_some());
        if !scene::silent(visual, lab) {
            let idx = seq as usize % FRAME_SLOTS;
            let buffer = &mut self.frames[idx * PIXELS..(idx + 1) * PIXELS];
            if let Ok(out) = <&mut Rgb>::try_from(buffer) {
                self.ids[idx] = Id::default();
                scene::snapshot(out, visual, um, lab);
                if let Some(id) = cam.publish(seq, now, out) {
                    self.last_source = [tick, s[1]];
                    self.captured += 1;
                    self.ids[idx] = id;
                    self.record(b'C', &[seq, now, id.check, tick, um]);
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
            self.record(b'R', &row);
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
        if self.sample[0] != self.retained {
            self.retained = 0;
            self.visible = 0;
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
    // Only a clean prior client can use this cache. Its underlying pixels
    // survive occlusion. Reveal damage is generated by the compositor.
    pub(super) fn retained_picture(&self) -> bool {
        self.retained != 0 && self.retained == self.sample[0] && self.view().is_some()
    }
    // Called only on a complete panel transfer. A fresh client behind a
    // covering window may save drawing work, never a presentation receipt.
    pub fn present_panel(&mut self, tick: u64, ns: u64, visible: bool) -> bool {
        let id = self.view().map(|v| v.reading.id);
        if ns < self.draw || id.is_some_and(|x| !x.unexpired(ns)) {
            self.retained = 0;
            self.visible = 0;
            return false;
        }
        let seq = id.map_or(0, |v| v.seq);
        self.retained = if seq == 0 { 0 } else { self.sample[0] };
        self.visible = if visible { self.retained } else { 0 };
        if !visible || self.sample[0] == 0 || self.sample[0] == self.presented {
            return false;
        }
        self.presented = self.sample[0];
        self.record(b'P', &[self.presented, seq, tick, self.draw, ns]);
        true
    }
    #[cfg(test)]
    pub fn presented(&mut self, tick: u64, ns: u64) {
        self.present_panel(tick, ns, true);
    }
    pub fn finish(&mut self, book: &Journal, state: Option<[u64; 12]>) {
        self.drain(book);
        if let Some(batch)=self.backlog.take() {
            let end_stamp = timed_emit_trace(batch.bytes());
            trace(b'D', &batch.summary());
            #[cfg(not(target_os = "uefi"))]
            let _ = end_stamp;
            #[cfg(target_os = "uefi")]
            crate::kprintln!("[SYNC_MARKS] {} {} {} {} {} {}",
                batch.arm_stamp[0], batch.arm_stamp[1],
                batch.image_stamp[0], batch.image_stamp[1], end_stamp[0], end_stamp[1]);
        }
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
