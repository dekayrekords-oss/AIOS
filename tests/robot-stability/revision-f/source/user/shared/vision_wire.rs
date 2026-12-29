//! Private virtual camera transport. One publisher per mapping. No heap, no
//! blocking, no pointers, no labels in the input. Consumers can miss a frame.
use super::slide_page::Page;
use core::sync::atomic::{
    fence, AtomicU64,
    Ordering::{Acquire, Relaxed, Release},
};
pub const W: usize = 96;
pub const H: usize = 64;
pub const PIXELS: usize = W * H;
pub type Rgb = [u16; PIXELS]; // tightly packed, little-endian RGB565
pub const PERIOD: u64 = 33_333_333;
pub const TTL: u64 = 90_000_000;
pub const FRAME_PAGES: u64 = 4;
pub const FRAME_SLOTS: usize = 4;
pub const READY: u64 = 0xa105_cafe;
pub const NAMES: [&str; 13] = [
    "Clear belt",
    "Lucky cat",
    "Red car",
    "Toy truck",
    "Green frog",
    "Glue bottle",
    "Wood house",
    "Orange mug",
    "Telephone",
    "Soda can",
    "Rubber duck",
    "Pear",
    "Blue ring",
];
pub const UNKNOWN: u64 = 13;
pub const BLIND: u64 = 14;

// Half-open columns. The classifier must prove the same area clear that
// the controller tests against the visible bounding box.
pub const TRAVEL_LANE: (usize, usize) = (36, 60);
pub const fn protected_lane(label: u64) -> (usize, usize) {
    if matches!(label, 2 | 3) {
        (TRAVEL_LANE.0 - 5, TRAVEL_LANE.1 + 5)
    } else {
        TRAVEL_LANE
    }
}

pub const fn rgb(r: u16, g: u16, b: u16) -> u16 {
    (r << 11) | (g << 5) | b
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Id {
    pub seq: u64,
    pub ns: u64,
    pub check: u64,
}
impl Id {
    pub fn values(self) -> [u64; 3] {
        [self.seq, self.ns, self.check]
    }
    pub fn valid(self) -> bool {
        self.seq != 0 && self.seq < (1u64 << 62) && self.ns > 0
    }
    pub fn unexpired(self, now: u64) -> bool {
        self.valid() && self.ns <= now && now - self.ns < TTL
    }
}
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Box2 {
    pub x: u8,
    pub y: u8,
    pub w: u8,
    pub h: u8,
}
impl Box2 {
    pub fn outside(self, (start, end): (usize, usize)) -> bool {
        let left = usize::from(self.x);
        left >= end || left + usize::from(self.w) <= start
    }
    pub fn pack(self) -> u64 {
        u32::from_le_bytes([self.x, self.y, self.w, self.h]) as u64
    }
    pub fn unpack(x: u64) -> Self {
        let [x, y, w, h] = (x as u32).to_le_bytes();
        Self { x, y, w, h }
    }
    pub fn valid(self) -> bool {
        self.w >= 3
            && self.h >= 3
            && self.x >= 2
            && self.y >= 2
            && self.x as usize + self.w as usize <= W - 2
            && self.y as usize + self.h as usize <= H - 2
    }
}
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Prediction {
    pub label: u64,
    pub rect: Box2,
    pub score: u64,
}
impl Prediction {
    #[cfg(not(target_os = "uefi"))]
    pub fn blind() -> Self {
        Self {
            label: BLIND,
            ..Self::default()
        }
    }
    pub fn valid(self) -> bool {
        match self.label {
            0 => self.rect.pack() == 0 && self.score == 100,
            BLIND => self.rect.pack() == 0 && self.score == 0,
            UNKNOWN => self.score == 0 && (self.rect.pack() == 0 || self.rect.valid()),
            k => k < NAMES.len() as u64 && self.rect.valid() && (1..=100).contains(&self.score),
        }
    }
}
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reading {
    pub id: Id,
    pub start: u64,
    pub end: u64,
    pub pred: Prediction,
}
impl Reading {
    pub fn words(self) -> [u64; 8] {
        [
            self.id.seq,
            self.id.ns,
            self.id.check,
            self.start,
            self.end,
            self.pred.label,
            self.pred.rect.pack(),
            self.pred.score,
        ]
    }
    pub fn decode(v: [u64; 8]) -> Option<Self> {
        let x = Self {
            id: Id {
                seq: v[0],
                ns: v[1],
                check: v[2],
            },
            start: v[3],
            end: v[4],
            pred: Prediction {
                label: v[5],
                rect: Box2::unpack(v[6]),
                score: v[7],
            },
        };
        (x.id.valid() && x.id.ns <= x.start && x.start <= x.end && x.pred.valid() && x.words() == v)
            .then_some(x)
    }
}

pub fn pixel_check(image: &Rgb) -> u64 {
    // Diagnostic integrity over every pixel, independent of the frame number.
    let mut t = 0xcbf29ce484222325u64;
    for &x in image {
        t = (t ^ u64::from(x)).wrapping_mul(0x100000001b3);
    }
    t
}
#[repr(C, align(64))]
pub struct Camera {
    version: AtomicU64,
    stamp: AtomicU64,
    check: AtomicU64,
    history: [Page<3>; FRAME_SLOTS],
    pixels: [AtomicU64; PIXELS / 4],
}
const _: () = assert!(core::mem::size_of::<Camera>() <= FRAME_PAGES as usize * 4096);
impl Camera {
    /// # Safety
    /// This must be live, aligned, zero-initialized normal RAM shared only
    /// through this atomic layout, with the BSP as the sole writer.
    pub unsafe fn mapped<'a>(p: usize, n: usize) -> Option<&'a Self> {
        unsafe { at(p, n) }
    }
    pub fn publish(&self, seq: u64, ns: u64, src: &Rgb) -> Option<Id> {
        let id = Id {
            seq,
            ns,
            check: pixel_check(src),
        };
        if !id.valid() || seq <= self.sequence() || ns <= self.stamp.load(Relaxed) {
            return None;
        }
        self.version.store(2 * seq + 1, Relaxed);
        fence(Release);
        self.stamp.store(ns, Relaxed);
        self.check.store(id.check, Relaxed);
        for (z, p) in self.pixels.iter().zip(src.chunks_exact(4)) {
            z.store(
                p[0] as u64 | ((p[1] as u64) << 16) | ((p[2] as u64) << 32) | ((p[3] as u64) << 48),
                Relaxed,
            )
        }
        self.history[seq as usize % FRAME_SLOTS].publish(&id.values());
        self.version.store(2 * seq, Release);
        Some(id)
    }
    pub fn sequence(&self) -> u64 {
        self.version.load(Acquire) >> 1
    }
    #[cfg(not(target_os = "uefi"))]
    pub fn confirms(&self, id: Id) -> bool {
        id.valid() && self.history[id.seq as usize % FRAME_SLOTS].read() == Some(id.values())
    }
    #[cfg(not(target_os = "uefi"))]
    pub fn newer(&self, last: u64, dst: &mut Rgb) -> Option<Id> {
        let rev = self.version.load(Acquire);
        if rev & 1 != 0 || rev >> 1 <= last {
            return None;
        }
        let id = Id {
            seq: rev >> 1,
            ns: self.stamp.load(Relaxed),
            check: self.check.load(Relaxed),
        };
        for (z, p) in self.pixels.iter().zip(dst.chunks_exact_mut(4)) {
            let w = z.load(Relaxed);
            p[0] = w as u16;
            p[1] = (w >> 16) as u16;
            p[2] = (w >> 32) as u16;
            p[3] = (w >> 48) as u16;
        }
        fence(Acquire);
        (self.version.load(Relaxed) == rev && self.confirms(id) && pixel_check(dst) == id.check)
            .then_some(id)
    }
}
unsafe fn at<'a, T>(p: usize, n: usize) -> Option<&'a T> {
    if p == 0
        || p % core::mem::align_of::<T>() != 0
        || n < core::mem::size_of::<T>()
        || p.checked_add(n).is_none()
    {
        return None;
    }
    Some(unsafe { &*(p as *const T) })
}
// One camera worker publishes a result. Readers must never wait on a
// preempted writer. Build the next result in the inactive bank and commit
// its publication number only after the entire bank is stable. The prior
// observation retains its original ID and timestamp, so it neither votes
// again nor postpones the controller's expiry check.
#[repr(C, align(64))]
pub struct ResultPage {
    published: AtomicU64,
    banks: [Page<12>; 2],
}
const _: () = assert!(core::mem::size_of::<ResultPage>() <= 4096);

impl ResultPage {
    /// # Safety
    /// The caller holds a live, aligned, zero-initialized normal-memory
    /// page. All access uses this atomic layout and only one writer exists.
    pub unsafe fn mapped<'a>(p: usize, n: usize) -> Option<&'a Self> {
        unsafe { at(p, n) }
    }

    #[cfg(not(target_os = "uefi"))]
    pub fn publish(&self, values: &[u64; 12]) {
        // Never reuse the empty sentinel or an earlier publication number.
        // Exhaustion cannot refresh the last observation.
        let Some(next) = self.published.load(Relaxed).checked_add(1) else {
            return;
        };
        self.banks[(next & 1) as usize].publish(values);
        self.published.store(next, Release);
    }

    pub fn read(&self) -> Option<[u64; 12]> {
        for _ in 0..3 {
            let n = self.published.load(Acquire);
            if n == 0 {
                return None;
            }
            let sample = self.banks[(n & 1) as usize].read();
            fence(Acquire);
            if self.published.load(Relaxed) == n {
                // Never fall back to an older bank if the committed one
                // is unreadable. Validation and the hold remain with Gate.
                return sample;
            }
        }
        None
    }
}

// Each controller receipt is self-contained. A paused display can lose
// receipts but can never block a release or modify the result.
pub const RECEIPTS: usize = 16;
pub const WIDTH: usize = 23;
pub type Entry = [u64; WIDTH];
#[repr(C, align(64))]
pub struct Journal {
    // The receipt number stays in word zero. Snapshot controller poll
    // counters alongside it in the same cache line.
    head: Page<6>,
    slots: [Page<WIDTH>; RECEIPTS],
    // Separate from all sixteen camera receipts. Used only after the run.
    timing: Page<7>,
}
const _: () = assert!(core::mem::size_of::<Journal>() <= 4096);
const _: () = assert!(core::mem::size_of::<Page<6>>() == core::mem::size_of::<Page<1>>());
impl Journal {
    /// # Safety
    /// As for Camera::mapped. Only the isolated controller may write.
    pub unsafe fn mapped<'a>(p: usize, n: usize) -> Option<&'a Self> {
        unsafe { at(p, n) }
    }
    #[cfg(not(target_os = "uefi"))]
    pub fn push(&self, data: &Entry) {
        self.push_observed(data, [0; 5]);
    }
    #[cfg(not(target_os = "uefi"))]
    pub fn push_observed(&self, data: &Entry, [hz, polls, waits, extra, caps]: [u64; 5]) {
        self.slots[data[0] as usize % RECEIPTS].publish(data);
        self.head.publish(&[data[0], hz, polls, waits, extra, caps]);
    }
    #[cfg(any(target_os = "uefi", test))]
    pub fn poll_snapshot(&self) -> Option<[u64; 6]> {
        self.head.read().filter(|row| row[0] != 0)
    }
    #[cfg(not(target_os = "uefi"))]
    pub fn note_delay(&self, row: &[u64; 7]) {
        self.timing.publish(row);
    }
    #[cfg(any(target_os = "uefi", test))]
    pub fn peak_delay(&self) -> Option<[u64; 7]> {
        self.timing.read().filter(|row| row[0] != 0)
    }
    pub fn total(&self) -> u64 {
        self.head.read().map_or(0, |v| v[0])
    }
    pub fn get(&self, index: u64) -> Option<Entry> {
        self.slots[index as usize % RECEIPTS]
            .read()
            .filter(|r| r[0] == index && index != 0)
    }
}

// The last cache line in the journal grant is a separate, single-writer
// record. It is never consulted for lease validation or motor decisions.
#[repr(C, align(64))]
pub struct Startup(Page<7>);
const _: () = assert!(core::mem::size_of::<Journal>() <= 4032);
const _: () = assert!(core::mem::size_of::<Startup>() == 64);
impl Startup {
    /// # Safety
    /// Same as Journal::mapped, for the entire 4096-byte grant.
    pub unsafe fn mapped<'a>(p: usize, n: usize) -> Option<&'a Self> {
        if p == 0 || n < 4096 || p.checked_add(n).is_none() {
            return None;
        }
        unsafe { at(p.checked_add(4032)?, 64) }
    }
    #[cfg(not(target_os = "uefi"))]
    pub fn seal(&self, row: &[u64; 7]) -> bool {
        if self.0.read().is_some() {
            return false;
        }
        self.0.publish(row);
        true
    }
    #[cfg(any(target_os = "uefi", test))]
    pub fn snapshot(&self) -> Option<[u64; 7]> {
        self.0.read()
    }
}
