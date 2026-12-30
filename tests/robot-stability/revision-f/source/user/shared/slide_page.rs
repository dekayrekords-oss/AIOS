//! Data shared by the private virtual slide profile. Every mapped page has one
//! writer. Readers use a bounded snapshot and never spin on a paused writer.
use core::sync::atomic::{
    fence, AtomicU64,
    Ordering::{Acquire, Relaxed, Release},
};

pub const MS: u64 = 1_000_000;
pub const PERIOD: u64 = 4 * MS;
pub const SENSOR_TTL: u64 = 40 * MS;
pub const MODEL_TTL: u64 = 100 * MS;
// The mailbox may retain an older diagnostic. Each simulated control step
// has its own, much shorter validity window measured from the observation.
pub const DECISION_TICKS: u64 = 2;
pub const DECISION_NS: u64 = DECISION_TICKS * PERIOD;
const _: () = assert!(DECISION_NS <= SENSOR_TTL && SENSOR_TTL <= MODEL_TTL);

/// Both limits apply. A delayed release shortens the tick allowance and
/// closely spaced releases cannot extend it by relying on elapsed time.
pub fn usable_at(source: u64, stamp: u64, step: u64, now: u64) -> bool {
    source != 0
        && source < step
        && step - source <= DECISION_TICKS
        && fresh(stamp, now, DECISION_NS)
}
// Report slot 31 is a startup sentinel only when tick == 0. Once the
// releases start it holds the worst age of every decision actually used.
pub const READY: u64 = 0x5245_4144_5931;
// Tail counters 112..127 fit exactly below the independent history.
pub const REPORT_WORDS: usize = 127;

// Separate bounded QEMU experiment. A 1 ms slot at every point in
// [arm,arm+duration), counted even if the process did not get CPU time.
// One lease, one log, no rollover or rearming at a minute boundary.
pub const FIVE_MINUTES: bool = match option_env!("MEOW_OS_M1_LAB_PROFILE") {
    Some(name) => matches!(name.as_bytes(), b"uninterrupted-300-v1"),
    None => false,
};
pub const TEN_MINUTES: bool = match option_env!("MEOW_OS_M1_LAB_PROFILE") {
    Some(name) => matches!(name.as_bytes(), b"uninterrupted-600-v1"),
    None => false,
};
pub const HALF_HOUR: bool = match option_env!("MEOW_OS_M1_LAB_PROFILE") {
    Some(name) => matches!(name.as_bytes(), b"uninterrupted-1800-v1"),
    None => false,
};
pub const SERVO_COUNT: usize = if HALF_HOUR { 1_800_000 } else if TEN_MINUTES { 600_000 } else if FIVE_MINUTES { 300_000 } else { 60_000 };
pub const SERVO_NS: u64 = SERVO_COUNT as u64 * MS;
const CLOCK_BITS: u32 = if HALF_HOUR { 43 } else if FIVE_MINUTES || TEN_MINUTES { 44 } else { 48 };
const _: () = assert!(SERVO_COUNT < (1usize << (64 - CLOCK_BITS))
    && SERVO_COUNT % 1000 == 0 && SERVO_COUNT / 1000 <= 1800
    && SERVO_NS < (1u64 << CLOCK_BITS) && SERVO_COUNT / 100 * 3 + 1 <= u16::MAX as usize);
pub const NETWORK_WORDS: usize = if HALF_HOUR { 236 } else if TEN_MINUTES { 86 } else if FIVE_MINUTES { 46 } else { 16 };
const _: () = assert!((NETWORK_WORDS - 16) % 10 == 0
    && (NETWORK_WORDS - 16) * 8 + 60 >= SERVO_COUNT / 1000);
pub type NetworkCounts = Page<NETWORK_WORDS>;

// One byte per second in each of the ten existing words. Seconds
// 0, 10 and 20 occupy the three low bytes of word 2. The next three bytes hold
// seconds 30, 40 and 50. The top two bytes stay zero.
// Keep full-width totals and tail metadata in their original words.
// Extra seconds start at word 16, packed eight per little-endian word.
// The 10 and 30 minute profiles append 7 and 22 ten-word packets.
// There are 540 and 1740 extra bins respectively plus 20 zero bytes.
#[cfg(not(target_os = "uefi"))]
pub fn record_second(counts: &mut [u64;NETWORK_WORDS], second: u64) -> Option<()> {
    if second >= SERVO_NS / (1000 * MS) { return None; }
    let (word, shift) = if second < 60 {
        (2 + second % 10, (second / 10) * 8)
    } else {
        (16 + (second - 60) / 8, ((second - 60) % 8) * 8)
    };
    let entry = counts.get_mut(word as usize)?;
    if (*entry >> shift) & 255 == 255 { return None; }
    *entry += 1u64 << shift;
    Some(())
}

// Only the visual stimulus cycles. Capture identity, time, state,
// evidence, the servo lease and the model remain continuous.
pub fn stimulus(seq: u64, servo: bool) -> u64 {
    if servo && seq > 0 { (seq - 1) % 300 + 1 } else { seq }
}
const _: () = assert!(core::mem::size_of::<ModelStats>() <= 512
    && 512 + core::mem::size_of::<NetworkCounts>() <= 4096);

// The 600,000 rows end exactly on a page boundary. Allocate a final
// page for the read and poll records and leave its last 2048 bytes unused.
// All other bank sizes fit both records in their last half page.
// A single 30 minute array would exceed the 64 MiB region ceiling.
// The journal has the same writer. Its separate mapping holds rows
// 900001..1800000 after page zero. Only the primary holds peak seals.
pub const BANK_ROWS: usize = if HALF_HOUR { SERVO_COUNT / 2 } else { SERVO_COUNT };
const _: () = assert!((!HALF_HOUR || BANK_ROWS * 2 == SERVO_COUNT)
    && SERVO_PAGES <= 16384);
pub const READ_PEAKS: usize = 16;
#[repr(C)]
// Keep the original count at word zero and use the six spare seal words.
pub struct ServoLog([Page<7>; BANK_ROWS], [Page<7>; READ_PEAKS], Page<7>);
const _: () = assert!(core::mem::size_of::<Page<15>>() == 128
    && core::mem::size_of::<Page<7>>() == 64
    && core::mem::offset_of!(ServoLog, 1) == 64 * BANK_ROWS
    && core::mem::size_of::<ServoLog>() == 64 * BANK_ROWS + 1088
    && SERVO_PAGES == if HALF_HOUR { 14064 } else if TEN_MINUTES { 9377 } else if FIVE_MINUTES { 4689 } else { 939 });

#[cfg(not(target_os = "uefi"))]
#[derive(Default)]
pub struct ReadPeaks {
    wait: [u64; 6],
    elapsed: [u64; READ_PEAKS],
    tick: u64,
    minimum: usize,
}

#[cfg(not(target_os = "uefi"))]
impl ReadPeaks {
    // The timer is diagnostic only. Track the longest real acquisition
    // intervals, not the longest translated TSC component. No sorting,
    // dynamic storage, wall clock reads or retry paths in the controller.
    pub fn note(&mut self, log: &ServoLog, tick: u64, wake: u64, now: u64,
                marks: [u64;4]) -> Option<()> {
        self.record(&log.1,tick,wake,now,marks)
    }

    #[inline(never)]
    fn record(&mut self, cells: &[Page<7>; READ_PEAKS], tick: u64, wake: u64, now: u64,
              marks: [u64;4]) -> Option<()> {
        let elapsed = now.checked_sub(wake)?;
        if tick != self.tick + 1 || tick > SERVO_COUNT as u64 || wake == 0 ||
            marks[0] == 0 || marks[0] > marks[1] || marks[1] > marks[2] || marks[2] > marks[3] {
            return None;
        }
        self.tick = tick;
        let i = if tick <= READ_PEAKS as u64 {
            tick as usize - 1
        } else if elapsed > self.elapsed[self.minimum] {
            self.minimum
        } else {
            return Some(());
        };
        self.elapsed[i] = elapsed;
        cells[i].publish(&[tick,wake,now,marks[0],marks[1],marks[2],marks[3]]);
        if tick <= READ_PEAKS as u64 {
            if elapsed < self.elapsed[self.minimum] { self.minimum = i; }
        } else {
            // The replaced cell can tie an earlier index. Recompute
            // from zero so the next replacement always takes the first
            // minimum, as it does while initially filling the bank.
            self.minimum = 0;
            for j in 1..READ_PEAKS {
                if self.elapsed[j] < self.elapsed[self.minimum] { self.minimum = j; }
            }
        }
        Some(())
    }

    // One completed wait contributes to exactly one three-word subtotal.
    // All accumulation stays in this writer until the existing final seal.
    pub fn note_wait(&mut self, far: bool, groups: u64, reads: u64) {
        let i = if far { 0 } else { 3 };
        self.wait[i] = self.wait[i].saturating_add(1);
        self.wait[i+1] = self.wait[i+1].saturating_add(groups);
        self.wait[i+2] = self.wait[i+2].saturating_add(reads);
    }

    // If any sample was invalid the sequence cannot advance past that
    // gap. The observer rejects a short count. Control keeps running.
    pub fn seal(&self, log: &ServoLog) {
        let [a,b,c,d,e,f] = self.wait;
        log.2.publish(&[self.tick,a,b,c,d,e,f]);
    }
}

// Separate region immediately following ServoLog in the same allocation.
// Each slot holds the two probes straddling a release, plus maxima over
// every call and pacing interval since the preceding completed report.
pub const POLL_PEAKS: usize = 7;
#[repr(C)]
pub struct PollLog([Page<15>; POLL_PEAKS], Page<7>);
const POLL_OFFSET: usize = 4096 + core::mem::size_of::<ServoLog>();
const _: () = assert!(POLL_OFFSET % core::mem::align_of::<PollLog>() == 0
    && core::mem::size_of::<PollLog>() == 960
    && POLL_OFFSET + 960 + if TEN_MINUTES { 2048 } else { 0 } == SERVO_PAGES as usize * 4096);

impl PollLog {
    /// # Safety
    /// Same live backing and exclusivity contract as ServoLog::mapped.
    /// This disjoint suffix must also be initially zero and owned by the
    /// sole controller writer. Readers take snapshots after retirement.
    pub unsafe fn mapped<'a>(base: usize, len: usize) -> Option<&'a Self> {
        if base == 0 || base % 4096 != 0 || len != 4096 * SERVO_PAGES as usize {
            return None;
        }
        base.checked_add(len)?;
        Some(unsafe { &*((base + POLL_OFFSET) as *const Self) })
    }

    #[cfg(any(target_os = "uefi", test))]
    pub fn count(&self) -> Option<u64> { self.1.read().map(|v| v[0]) }
    #[cfg(any(target_os = "uefi", test))]
    pub fn row(&self, i: usize) -> Option<[u64; 15]> { self.0.get(i)?.read() }

    // Six words that were padding in the existing cache-line-sized seal.
    #[cfg(any(target_os = "uefi", test))]
    pub fn delivery(&self) -> Option<[u64;6]> {
        let [_,seen,tick,a,b,c,d] = self.1.read()?;
        Some([seen,tick,a,b,c,d])
    }
}

#[cfg(not(target_os = "uefi"))]
#[derive(Default)]
pub struct PollRank {
    delays: [u64; POLL_PEAKS],
    delivery: [u64;6],
    longest: u64,
    tick: u64,
    minimum: usize,
}

#[cfg(not(target_os = "uefi"))]
impl PollRank {
    // Do not affect the control path on a malformed diagnostic. The seal
    // then stays short and the independent observer rejects the trial.
    #[inline(never)]
    pub fn note(&mut self, log: &PollLog, row: [u64; 15]) -> Option<()> {
        let [tick, due, wake, finished, first, count, a, t, b, c, d, call, gap, total, jump] = row;
        let delay = wake.checked_sub(due)?;
        if tick != self.tick + 1 || tick > SERVO_COUNT as u64 || due == 0 ||
            (finished == 0) != (tick == 1) || first == 0 || finished > first ||
            count == 0 || first > c || c > d || call < d - c || total < call ||
            total > d - first || gap > d - first - total || jump > wake {
            return None;
        }
        if count == 1 {
            if [a, t, b] != [0; 3] || first != c || gap != 0 || call != total { return None; }
        } else if first > a || a > b || b > c || t == 0 || t >= due ||
            gap < c - b || call < b - a || jump < wake - t {
            return None;
        }
        self.tick = tick;
        let i = if tick <= POLL_PEAKS as u64 {
            tick as usize - 1
        } else if delay > self.delays[self.minimum] {
            self.minimum
        } else {
            return Some(());
        };
        log.0[i].publish(&row);
        self.delays[i] = delay;
        // Lowest slot wins equal minima. Equal new values never replace.
        self.minimum = 0;
        for j in 1..POLL_PEAKS.min(tick as usize) {
            if self.delays[j] < self.delays[self.minimum] { self.minimum = j; }
        }
        Some(())
    }

    // Record only after the original end clock. No release, safety
    // decision or wire message depends on a diagnostic stamp.
    #[inline(never)]
    pub fn sent(&mut self, tick:u64, decision:u64, sent:u64, stages:[u64;4]) -> Option<()> {
        let span=sent.checked_sub(decision)?;
        let [a,b,c,d]=stages;
        if decision==0 || tick!=self.tick || tick!=self.delivery[0]+1 || tick>SERVO_COUNT as u64 ||
           a==0 || a>b || b>c || c>d {
            return None;
        }
        if tick==1 || span>self.longest {
            self.longest=span;
            self.delivery=[tick,tick,a,b,c,d];
        } else {
            self.delivery[0]=tick;
        }
        Some(())
    }

    pub fn seal(&self, log: &PollLog) {
        let [seen,tick,a,b,c,d]=self.delivery;
        log.1.publish(&[self.tick,seen,tick,a,b,c,d]);
    }
}

// Exercise both recording paths before the first deadline. This routine
// takes no grants and cannot access or seal the actual evidence banks.
// The inputs are private test vectors, never sensor data or clock reads.
#[cfg(not(target_os = "uefi"))]
#[inline(never)]
pub fn rehearse_timing() -> Option<()> {
    fn blank<const N: usize>() -> Page<N> {
        Page { revision: AtomicU64::new(0), data: core::array::from_fn(|_| AtomicU64::new(0)) }
    }
    let cells=core::array::from_fn(|_| blank());
    let mut reads=ReadPeaks::default();
    let log=PollLog(core::array::from_fn(|_| blank()),blank());
    let mut rank=PollRank::default();
    for tick in 1..=18u64 {
        let due=MS*tick;
        let lag=if tick==18 { 0 } else { tick };
        let wake=due+lag;
        let start=tick*10_000_000;
        let prev=if tick==1 { 0 } else { start-1024 };
        reads.record(&cells,tick,wake,wake+lag,[start,start+1,start+2,start+3])?;
        let row=if tick%2==0 {
            [tick,due,wake,prev,start,1,0,0,0,start,start+5,5,0,5,lag]
        } else {
            [tick,due,wake,prev,start,2,start,due-1,start+5,
             start+8,start+13,5,3,10,lag+1]
        };
        rank.note(&log,row)?;
        rank.sent(tick,wake,wake+lag,[start+14,start+15,start+16,start+17])?;
    }
    rank.seal(&log);
    // Tick 17 must have replaced the first read. The seven
    // retained delays at completion are 11 through 17 in slot order
    // 15,16,17,11,12,13,14. Tick 18 must not displace a peak.
    if cells[0].read()?[0]!=17 || cells[15].read()?[0]!=16 ||
        log.0[0].read()?[0]!=15 || log.0[2].read()?[0]!=17 ||
        log.0[3].read()?[0]!=11 || log.1.read()?[..3]!=[18,18,17] { return None; }
    Some(())
}

pub const SERVO_PAGES:u64 = 1 + (core::mem::size_of::<ServoLog>() as u64).div_ceil(4096);
const _: () = assert!(SERVO_PAGES <= if HALF_HOUR { 14064 } else if TEN_MINUTES { 9377 } else if FIVE_MINUTES { 4689 } else { 1024 });
impl ServoLog {
    // After mapping, before READY, the single controller still owns every
    // revision. A zero read() alone would also accept a busy writer. Test
    // revision words directly so even an odd or already sealed row refuses
    // readiness. This covers all recording pages without writing them.
    #[cfg(not(target_os = "uefi"))]
    pub fn virgin(&self, polls:&PollLog) -> bool {
        self.0.iter().all(|p|p.revision.load(Acquire)==0)
            && self.1.iter().all(|p|p.revision.load(Acquire)==0)
            && self.2.revision.load(Acquire)==0
            && polls.0.iter().all(|p|p.revision.load(Acquire)==0)
            && polls.1.revision.load(Acquire)==0
    }

    #[cfg(any(target_os = "uefi",test))]
    pub fn reads(&self) -> Option<u64> { self.2.read().map(|v| v[0]) }
    #[cfg(any(target_os = "uefi",test))]
    pub fn hint_totals(&self) -> Option<[u64;6]> {
        let [_,a,b,c,d,e,f] = self.2.read()?;
        Some([a,b,c,d,e,f])
    }
    #[cfg(any(target_os = "uefi",test))]
    pub fn peak(&self,i:usize) -> Option<[u64;7]> { self.1.get(i)?.read() }

    /// # Safety
    /// Only an owned contiguous zero-filled RW report backing of the exact
    /// size is valid. Never alias the first page (report/history or journal/startup).
    /// One publisher, immutable readers after retirement. Caller holds the
    /// mapping for at least the borrow lifetime.
    pub unsafe fn mapped<'a>(base: usize, len: usize) -> Option<&'a Self> {
        if base==0 || base%4096 != 0 || len!=4096*SERVO_PAGES as usize { return None; }
        base.checked_add(len)?;
        Some(unsafe { &*((base+4096) as *const Self) })
    }

    #[cfg(not(target_os = "uefi"))]
    pub fn output(&self, tick:u64)->Option<&Page<7>> {
        self.0.get(usize::try_from(tick.checked_sub(1)?).ok()?)
    }
    #[cfg(not(target_os = "uefi"))]
    pub fn put(row: &Page<7>, tick: u64, data: &[u64; 15]) -> Option<()> {
        if tick == 0 || tick > SERVO_COUNT as u64 || data[0] != tick
            || row.revision.load(Relaxed) != 0 {
            return None;
        }
        let packed = Self::encode(data)?;
        row.publish(&packed);
        Some(())
    }

    // Only for this bounded simulated run. Keep the timestamps absolute
    // and exact in nanoseconds. The first three words use 43+21 bits
    // at 30 minutes, 44+20 at 5/10 minutes, 48+16 at 60 seconds.
    // Other clocks keep 48 bits. Refuse any field that would truncate.
    #[cfg(not(target_os = "uefi"))]
    fn encode(data: &[u64; 15]) -> Option<[u64; 7]> {
        let [tick, wake, now, sent, end, pos, speed, flags, src, sensed, finished,
             advice, frame, policy, crc] = *data;
        let signed = i16::try_from(speed as i64).ok()?;
        if (wake | now | sent) >> CLOCK_BITS != 0
            || (end | sensed | finished) >> 48 != 0
            || (tick | src | advice) >> (64 - CLOCK_BITS) != 0
            || (frame | crc) >> 16 != 0
            || pos >> 32 != 0 || flags >> 8 != 0 || policy >> 24 != 0 {
            return None;
        }
        Some([
            wake | (tick << CLOCK_BITS), now | (src << CLOCK_BITS), sent | (advice << CLOCK_BITS),
            end | (frame << 48), sensed | (u64::from(signed as u16) << 48),
            finished | (crc << 48), pos | (flags << 32) | (policy << 40),
        ])
    }

    // A seqlock read must finish before any field is decoded. The port
    // still emits all fifteen original words in their original order.
    pub fn decode(row: &Page<7>) -> Option<[u64; 15]> {
        let [a, b, c, d, e, f, g] = row.read()?;
        let early = (1u64 << CLOCK_BITS) - 1;
        let mask = (1u64 << 48) - 1;
        let velocity = (e >> 48) as i16;
        Some([
            a >> CLOCK_BITS, a & early, b & early, c & early, d & mask, g & 0xffff_ffff,
            i64::from(velocity) as u64, (g >> 32) & 0xff, b >> CLOCK_BITS, e & mask, f & mask,
            c >> CLOCK_BITS, d >> 48, g >> 40, f >> 48,
        ])
    }

    pub fn row(&self, i: usize) -> Option<[u64; 15]> {
        Self::decode(self.0.get(i)?)
    }

    // An index is always lease-relative. Never wrap, reuse a row,
    // or treat a missing continuation as a shorter experiment.
    pub fn layout_ok(&self, other: Option<&Self>) -> bool {
        match (HALF_HOUR, other) {
            (true, Some(b)) => (self as *const Self as usize)
                .abs_diff(b as *const Self as usize) >= SERVO_PAGES as usize * 4096,
            (false, None) => true,
            _ => false,
        }
    }

    fn bank<'a>(&'a self, other: Option<&'a Self>, i: usize) -> Option<(&'a Self, usize)> {
        if i >= SERVO_COUNT || !self.layout_ok(other) { return None; }
        if i < BANK_ROWS { Some((self, i)) } else { Some((other?, i - BANK_ROWS)) }
    }

    #[cfg(not(target_os = "uefi"))]
    pub fn output_at<'a>(&'a self, other: Option<&'a Self>, tick: u64) -> Option<&'a Page<7>> {
        let (bank, offset) = self.bank(other, usize::try_from(tick.checked_sub(1)?).ok()?)?;
        bank.output(offset as u64 + 1)
    }

    pub fn row_at(&self, other: Option<&Self>, i: usize) -> Option<[u64; 15]> {
        let (bank, offset) = self.bank(other, i)?;
        bank.row(offset).filter(|r| r[0] == i as u64 + 1)
    }
}
// The first 24 counters keep their layout. The trailing four occupy
// existing cache-line padding and describe model empty-queue waits.
pub type ModelStats = Page<28>;
const _: () = assert!(core::mem::size_of::<ModelStats>() == core::mem::size_of::<Page<24>>()
    && core::mem::size_of::<ModelStats>() == 256);
pub const HW_BINS: [u64; 15] = [
    50, 100, 200, 350, 500, 750, 1000, 1500, 2000, 3000, 4000, 5000, 6000, 8000, 20000,
];

#[repr(C, align(64))]
pub struct Page<const N: usize> {
    revision: AtomicU64,
    data: [AtomicU64; N],
}
pub type Report = Page<REPORT_WORDS>;
// [arm time, stop time, audit mode, stop requested]. The only writer is the BSP.
pub type Window = Page<4>;
const _: () =
    assert!(core::mem::size_of::<Report>() <= 4096 && core::mem::size_of::<Window>() <= 4096);

impl<const N: usize> Page<N> {
    /// Each region starts zeroed. Keep the mapping alive for the borrow.
    /// Safety: the caller must own an aligned, normal-memory mapping for
    /// this layout, keep all writes atomic and have only one writer.
    pub unsafe fn mapped<'a>(addr: usize, len: usize) -> Option<&'a Self> {
        if addr == 0
            || addr % core::mem::align_of::<Self>() != 0
            || len < core::mem::size_of::<Self>()
        {
            return None;
        }
        Some(unsafe { &*(addr as *const Self) })
    }
    pub fn publish(&self, values: &[u64; N]) {
        let v = self.revision.load(Relaxed);
        self.revision.store(v.wrapping_add(1), Relaxed);
        fence(Release);
        for (w, x) in self.data.iter().zip(values) {
            w.store(*x, Relaxed);
        }
        self.revision.store(v.wrapping_add(2), Release);
    }
    pub fn read(&self) -> Option<[u64; N]> {
        for _ in 0..3 {
            let rev = self.revision.load(Acquire);
            if rev == 0 {
                return None;
            }
            if rev & 1 != 0 {
                continue;
            }
            let out = core::array::from_fn(|i| self.data[i].load(Relaxed));
            fence(Acquire);
            if rev == self.revision.load(Relaxed) {
                return Some(out);
            }
        }
        None
    }
}
pub fn fresh(stamp: u64, now: u64, ttl: u64) -> bool {
    stamp != 0 && stamp <= now && now - stamp <= ttl
}
pub fn bin(ns: u64) -> usize {
    HW_BINS.partition_point(|&us| ns > us * 1000)
}

// The controller owns the entire report mapping. Its first cache lines carry
// the latest observation. Independently versioned rows in the remaining bytes
// are only for catch-up. Only the writer carries the last two
// generations forward. Neither policy nor control depends on a reader.
pub const DEPTH: usize = 48;
pub const ARCHIVE_DEPTH: usize = 3 * DEPTH;
const HISTORY_OFFSET: usize = 1024;
#[repr(C, align(64))]
pub struct History {
    slots: [Page<7>; DEPTH],
}
const _: () = assert!(
    core::mem::size_of::<Report>() == HISTORY_OFFSET
        && HISTORY_OFFSET + core::mem::size_of::<History>() == 4096
);

// Only the bare-metal publisher and its host tests need the write path.
#[cfg(any(target_os = "none", target_os = "linux", test))]
pub fn cdr_check(wire: &[u8]) -> u16 {
    // Same CRC-16/CCITT-FALSE, using a read-only 512-byte byte table.
    // Generate the table at compile time. No initialization race, heap
    // or extra memory grant. The observer still checks the actual bytes.
    const fn table() -> [u16;256] {
        let mut out=[0u16;256];
        let mut i=0;
        while i<256 {
            let x=i as u16;
            let x=x ^ (x >> 4);
            out[i]=(x << 12) ^ (x << 5) ^ x;
            i+=1;
        }
        out
    }
    static STEP:[u16;256]=table();
    let mut crc=0xffffu16;
    for &b in wire {
        crc=(crc << 8) ^ STEP[((crc >> 8) as u8 ^ b) as usize];
    }
    crc
}

impl History {
    /// # Safety
    /// Same mapping requirements as Page. The suffix after byte 1024 is
    /// reserved exclusively for this object and held for the entire borrow.
    pub unsafe fn mapped<'a>(base: usize, len: usize) -> Option<&'a Self> {
        let addr = base.checked_add(HISTORY_OFFSET)?;
        if base == 0
            || addr % core::mem::align_of::<Self>() != 0
            || len.checked_sub(HISTORY_OFFSET)? < core::mem::size_of::<Self>()
        {
            return None;
        }
        addr.checked_add(core::mem::size_of::<Self>())?;
        Some(unsafe { &*(addr as *const Self) })
    }

    // One 64-byte seqlock per bucket. These seven payload words replace
    // the original five plus two words of cache-line padding. Every sample
    // keeps its exact nanosecond stamp. A bucket stores rows for N, N-48
    // and N-96. Missing generations use a zero payload, never a best guess.
    // High bits distinguish this packed layout from a legacy plain position.
    const LAYOUT: u64 = 0xA2401;
    #[cfg(any(target_os = "none", test))]
    pub fn record(&self, tick: u64, stamp: u64, um: u64, speed: i64, wire: &[u8; 80]) {
        self.record_cdr(tick,stamp,um,speed,wire);
    }

    // The writer and its per-release trace must name the same publication.
    // Return the computed checksum, never trust one supplied by a caller.
    #[cfg(any(target_os = "none", target_os = "linux", test))]
    pub fn record_cdr(&self,tick:u64,stamp:u64,um:u64,speed:i64,wire:&[u8;80])->u16 {
        let check=cdr_check(wire);
        let slot = &self.slots[tick as usize % DEPTH];
        let mut next = [0; 7];
        next[0] = tick;
        if tick != 0
            && (20_000..=480_000).contains(&um)
            && (-160..=160).contains(&speed)
            && stamp > 0
            && stamp < (1u64 << 31) * 1_000_000_000
        {
            next[1] = stamp;
            next[2] = (Self::LAYOUT << 44)
                | ((check as u64) << 28)
                | (((speed + 160) as u64) << 19)
                | um;
        }
        // This is the sole publisher. Carry only generations whose full
        // tick can be established without wrapping. An interrupted read
        // or a gap must not relabel a row or inhibit publishing the head.
        if let Some(old) = slot.read() {
            for age in 1..3 {
                if let Some(earlier) = tick.checked_sub((age * DEPTH) as u64) {
                    if let Some(at) = Self::index(old[0], earlier) {
                        next[2 * age + 1] = old[at];
                        next[2 * age + 2] = old[at + 1];
                    }
                }
            }
        }
        slot.publish(&next);
        check
    }

    fn index(newest: u64, tick: u64) -> Option<usize> {
        let delta = newest.checked_sub(tick)?;
        if tick == 0 || delta >= ARCHIVE_DEPTH as u64 || delta % DEPTH as u64 != 0 {
            return None;
        }
        Some(1 + 2 * (delta as usize / DEPTH))
    }
    fn read_at(&self, tick: u64, deep: bool) -> Option<[u64; 5]> {
        let row = self.slots[tick as usize % DEPTH].read()?;
        if !deep && row[0] != tick {
            return None;
        }
        let at = Self::index(row[0], tick)?;
        let (stamp, packed) = (row[at], row[at + 1]);
        let um = packed & 0x7ffff;
        let v = ((packed >> 19) & 511) as i64 - 160;
        if packed >> 44 != Self::LAYOUT
            || stamp == 0
            || stamp >= (1u64 << 31) * 1_000_000_000
            || !(20_000..=480_000).contains(&um)
            || !(-160..=160).contains(&v)
        {
            return None;
        }
        Some([tick, stamp, um, v as u64, (packed >> 28) & 0xffff])
    }

    /// Original one-generation view for legacy packet readers.
    pub fn sample(&self, tick: u64) -> Option<[u64; 5]> {
        self.read_at(tick, false)
    }

    /// Exact historical row for the extended transport only.
    pub fn retained(&self, tick: u64) -> Option<[u64; 5]> {
        self.read_at(tick, true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_and_history_share_one_page_without_aliasing() {
        #[repr(C, align(4096))]
        struct Aligned([u8; 4096]);
        let mut mem = Aligned([0; 4096]);
        let base = mem.0.as_mut_ptr() as usize;
        let r = unsafe { Report::mapped(base, 4096) }.unwrap();
        let hist = unsafe { History::mapped(base, 4096) }.unwrap();
        for (p, n) in [
            (0, 4096),
            (base + 1, 4096),
            (base, 4095),
            (base, 1023),
            (usize::MAX - 2047, 4096),
        ] {
            assert!(unsafe { History::mapped(p, n) }.is_none());
        }
        assert_eq!(hist.sample(1), None);
        r.publish(&[99; REPORT_WORDS]);
        assert_eq!(cdr_check(b"123456789"), 0x29b1);
        for i in 1..=96 {
            let bytes = [i as u8; 80];
            hist.record(i, i * PERIOD, 20000 + i, -160, &bytes);
            assert_eq!(
                hist.sample(i),
                Some([
                    i,
                    i * PERIOD,
                    20000 + i,
                    (-160i64) as u64,
                    cdr_check(&bytes) as u64
                ])
            );
            if i > 48 {
                assert_eq!(hist.sample(i - 48), None);
                assert_eq!(hist.sample(i - 47).unwrap()[0], i - 47);
            }
        }
        hist.slots[0].revision.store(3, Release);
        assert_eq!(hist.sample(96), None);
        assert!(hist.sample(95).is_some());
        assert_eq!(r.read(), Some([99; REPORT_WORDS]));
    }

    #[test]
    fn running_writer_cannot_alias_old_sequence_numbers() {
        let table = History {
            slots: core::array::from_fn(|_| Page {
                revision: AtomicU64::new(0),
                data: core::array::from_fn(|_| AtomicU64::new(0)),
            }),
        };
        std::thread::scope(|s| {
            let h = &table;
            for _ in 0..2 {
                s.spawn(move || {
                    for t in 1..=24000 {
                        if let Some(x) = h.sample(t) {
                            assert_eq!(
                                x,
                                [
                                    t,
                                    t * PERIOD,
                                    20000 + t,
                                    (-(t as i64 % 160)) as u64,
                                    cdr_check(&[t as u8; 80]) as u64
                                ]
                            )
                        }
                    }
                });
            }
            for t in 1..=24000 {
                table.record(t, t * PERIOD, 20000 + t, -(t as i64 % 160), &[t as u8; 80]);
            }
        });
        assert!(table.sample(24000).is_some());
        assert!(table.sample(23952).is_none());
    }

    #[test]
    fn stopped_writer_is_not_a_lock() {
        let p = Window {
            revision: AtomicU64::new(0),
            data: core::array::from_fn(|_| AtomicU64::new(0)),
        };
        assert_eq!(p.read(), None);
        p.publish(&[10, 20, 1, 0]);
        assert_eq!(p.read(), Some([10, 20, 1, 0]));
        p.revision.store(3, Release);
        assert_eq!(p.read(), None);
        assert!(unsafe { Page::<4>::mapped((&p as *const Window) as usize, 8) }.is_none());
        assert!(!fresh(1, 0, u64::MAX));
        assert!(!fresh(0, 1, 100));
        assert!(fresh(1, 1 + MODEL_TTL, MODEL_TTL));
        assert!(!fresh(1, 2 + MODEL_TTL, MODEL_TTL));
        assert_eq!(bin(500_000), 4);
        assert_eq!(bin(500_001), 5);
        assert_eq!(bin(u64::MAX), 15);
    }
    #[test]
    fn multi_reader_no_torn_frames() {
        let p = Page::<16> {
            revision: AtomicU64::new(0),
            data: core::array::from_fn(|_| AtomicU64::new(0)),
        };
        std::thread::scope(|s| {
            for _ in 0..3 {
                s.spawn(|| {
                    for _ in 0..60000 {
                        if let Some(x) = p.read() {
                            assert!(x.iter().all(|v| *v == x[0]))
                        }
                    }
                });
            }
            for i in 1..=60000 {
                p.publish(&[i; 16]);
            }
        });
        assert_eq!(p.read(), Some([60000; 16]));
    }
}

#[cfg(test)]
mod retention {
    use super::*;
    fn ring() -> History {
        History {
            slots: core::array::from_fn(|_| Page {
                revision: AtomicU64::new(0),
                data: core::array::from_fn(|_| AtomicU64::new(0)),
            }),
        }
    }
    fn inputs(t: u64) -> (u64, u64, i64, [u8; 80]) {
        let stamp = 1_999_999_300 + t * PERIOD + t % 19;
        let p = match t % 5 {
            0 => 20_000,
            1 => 480_000,
            _ => 20000 + t % 460001,
        };
        let v = match t % 4 {
            0 => 160,
            1 => -160,
            _ => (t % 321) as i64 - 160,
        };
        let raw = crate::slide_cdr::encode(stamp, p, v).unwrap();
        (stamp, p, v, raw)
    }
    fn publish(h: &History, t: u64) {
        let (s, p, v, c) = inputs(t);
        h.record(t, s, p, v, &c);
    }
    fn expected(t: u64) -> [u64; 5] {
        let (s, p, v, c) = inputs(t);
        [t, s, p, v as u64, cdr_check(&c) as u64]
    }
    #[test]
    fn three_generations_do_not_expand_the_mapping_or_legacy_reader() {
        let h = ring();
        assert_eq!(core::mem::size_of::<History>(), 3072);
        assert_eq!(core::mem::size_of::<Report>(), 1024);
        assert_eq!(core::mem::align_of::<History>(), 64);
        assert_eq!(ARCHIVE_DEPTH, 144);
        assert!(h.retained(0).is_none());
        for t in 1u64..=481 {
            publish(&h, t);
            for k in t.saturating_sub(151).max(1)..=t + 1 {
                assert_eq!(h.retained(k), (k <= t && k + 144 > t).then(|| expected(k)));
                assert_eq!(h.sample(k), (k <= t && k + 48 > t).then(|| expected(k)));
            }
        }
        assert_eq!(h.retained(0), None);
        assert_eq!(h.retained(u64::MAX), None);
    }
    #[test]
    fn no_fabrication_on_skips_reuse_invalid_bits_or_an_interrupted_writer() {
        let h = ring();
        for t in [1, 97, 97, 145] {
            publish(&h, t);
        }
        assert_eq!(h.retained(49), None);
        assert_eq!(h.retained(97), Some(expected(97)));
        assert_eq!(h.retained(145), Some(expected(145)));
        assert_eq!(h.retained(1), None);
        publish(&h, 193);
        let slot = &h.slots[1];
        let row = slot.read().unwrap();
        for i in 0..3 {
            let t = 193 - 48 * i;
            assert_eq!(h.retained(t), Some(expected(t)));
            let ix = 1 + 2 * i as usize;
            for (idx, bad) in [
                (ix, 0),
                (ix, 1u64 << 62),
                (ix + 1, 0),
                (ix + 1, row[ix + 1] ^ (1 << 56)),
                (ix + 1, row[ix + 1] | 0x7ffff),
                (ix + 1, row[ix + 1] | (511 << 19)),
            ] {
                let mut copy = row;
                copy[idx] = bad;
                slot.publish(&copy);
                assert!(h.retained(t).is_none());
                slot.publish(&row);
            }
        }
        slot.revision.store(11, Release);
        for t in [97, 145, 193] {
            assert!(h.retained(t).is_none());
        }
        let k = u64::MAX;
        for d in [96, 48, 0] {
            h.record(k - d, 200 - d, 20000, -160, &[0; 80]);
        }
        for d in [96, 48, 0] {
            assert_eq!(h.retained(k - d).unwrap()[0], k - d);
        }
    }
    #[test]
    fn two_independent_readers_match_concurrent_cdr_and_full_timestamps() {
        let h = ring();
        for t in 1..=144 {
            publish(&h, t);
        }
        let start = std::sync::Barrier::new(3);
        std::thread::scope(|scope| {
            for age in [48, 96] {
                let (h, start) = (&h, &start);
                scope.spawn(move || {
                    assert_eq!(h.retained(144 - age), Some(expected(144 - age)));
                    start.wait();
                    for t in 145..=24000 {
                        if let Some(row) = h.retained(t - age) {
                            assert_eq!(row, expected(t - age));
                        }
                    }
                });
            }
            start.wait();
            for t in 145..=24000 {
                publish(&h, t);
            }
        });
        assert_eq!(h.retained(24000 - 144), None);
        for t in 24000 - 143..=24000 {
            assert_eq!(h.retained(t), Some(expected(t)));
        }
    }
}
