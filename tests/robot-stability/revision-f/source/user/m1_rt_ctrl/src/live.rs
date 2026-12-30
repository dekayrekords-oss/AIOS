//! Standalone simulation. All runtime handles are supplied by the desktop
//! bootstrap. Publication never waits for a display, subscriber or reply.
use crate::{
    slide_bus as bus, slide_cdr,
    slide_control::{Advice, Grid, Pace, Rail, ReleaseWatch},
    slide_page::{bin, History, Report, PERIOD, READY},
};
use aios_bus::sys::{clock_ns, Mapping};
use userlib::{sleep_ticks, SHM_PROT_RW};

// The kernel computes ns = floor(tsc * 1e9 / hz), then applies its
// global monotonic floor. Pair an earlier local counter with a later
// canonical read to estimate a pacing rate. Round elapsed time up by one
// nanosecond to cover kernel rounding. A delayed calibration can only shorten this hint.
fn poll_ratio(counter: u64, ns: u64) -> u64 {
    if ns == 0 {
        return 0;
    }
    let hz = counter as u128 * 1_000_000_000 / (ns as u128 + 1);
    if (100_000_000..=10_000_000_000).contains(&hz) { hz as u64 } else { 0 }
}

// No issue timestamp, deadline or lease is derived from the hint.
fn poll_wait_cycles(hz: u64, left: u64) -> u64 {
    if !(100_000_000..=10_000_000_000).contains(&hz) {
        return 0;
    }
    let nanos = left.saturating_sub(60_000).min(128_000);
    hz * nanos / 1_000_000_000
}

// The dedicated servo lane can spend the final 12 us checking its
// read-only lease in user mode too. The caller takes the initial counter
// before clock_ns and must reenter clock_ns even after exhausting this
// hint. Same cycle cap, same group cap, no synthetic release timestamp.
fn servo_wait_cycles(hz:u64, remaining:u64) -> u64 {
    if !(100_000_000..=10_000_000_000).contains(&hz) { return 0; }
    hz * remaining.min(128_000) / 1_000_000_000
}

// In the software machine a counter read can serialize the virtual CPUs.
// Only space out these optional hints far from the release. Every group
// continues to inspect the lease 16 times. A delayed hint cannot release a
// command. The next canonical clock check still makes that decision.
#[inline(always)]
fn servo_probe_group(groups:u64, left:u64, hz:u64) -> u64 {
    let stride = if !(100_000_000..=10_000_000_000).contains(&hz) {
        1
    } else if left >= (hz * 96).div_ceil(1_000_000) {
        4
    } else if left >= (hz * 48).div_ceil(1_000_000) {
        2
    } else {
        1
    };
    groups.saturating_add(stride).min(128)
}

// Only space optional counter reads in waits which start at least two
// complete 128 us hints before the release. The lease is still checked
// sixteen times per group. Near release keep the original probe cadence.
fn distant_hint(remaining: u64, hz: u64) -> bool {
    remaining >= 256_000 && (100_000_000..=10_000_000_000).contains(&hz)
}

#[inline(always)]
fn next_hint_group(far: bool, groups: u64, left: u64, hz: u64) -> u64 {
    if !far || !(100_000_000..=10_000_000_000).contains(&hz) {
        return servo_probe_group(groups, left, hz);
    }
    let stride = if left >= (hz * 64).div_ceil(1_000_000) {
        16
    } else if left >= (hz * 32).div_ceil(1_000_000) {
        8
    } else if left >= (hz * 16).div_ceil(1_000_000) {
        4
    } else if left >= (hz * 8).div_ceil(1_000_000) {
        2
    } else {
        1
    };
    groups.saturating_add(stride).min(128)
}

// Number of estimated cycles until release. Truncate long distances to
// two hint windows. The window itself still ends at its original budget.
#[inline(always)]
fn hint_runway(hz: u64, ns: u64) -> u64 {
    if !(100_000_000..=10_000_000_000).contains(&hz) { return 0; }
    hz * ns.min(256_000) / 1_000_000_000
}

// Highest rounded-up interval average in this segment. This is a pacing
// estimate only. It cannot bound a host stall or time any single group.
// A counter anomaly disables wider spacing for the rest of this hint.
#[inline(always)]
fn hint_group_cost(peak: u64, before: u64, after: u64, width: u64) -> u64 {
    if after <= before || !(1..=16).contains(&width) { return u64::MAX; }
    peak.max((after-before).div_ceil(width))
}

// Keep the near-release tail at one group. Otherwise require more than
// twice the measured cost of a whole stride. If the widest stride does
// not fit, use the original shorter one only if it also has clearance.
#[inline(always)]
fn paced_probe(far: bool, groups: u64, base: u64, left: u64, peak: u64, hz: u64) -> u64 {
    let single=groups.saturating_add(1).min(128);
    if groups>=128 || peak==0 || !(100_000_000..=10_000_000_000).contains(&hz)
        || left <= (hz*16).div_ceil(1_000_000) { return single; }
    let wide=if far { 16u64 } else { 4u64 };
    if base<=groups || base-groups>wide || base>128 { return single; }
    let cost=peak.saturating_mul(2);
    if left>cost.saturating_mul(wide) { (groups+wide).min(128) }
    else if left>cost.saturating_mul(base-groups) { base }
    else { single }
}

fn poll_again(start: u64, counter: u64, cycles: u64, groups: u64) -> bool {
    groups < 128 && counter >= start && counter - start < cycles
}

// Keep the already dedicated control lane busy only in a calibrated
// virtual vision mission. Interrupts, kernel preemption and revocation
// continue normally. Other clients use the established timer policy.
fn controller_can_sleep(vision: bool, lab: bool, rate: u64, retry: bool, slack: bool) -> bool {
    retry && slack && !(vision && lab && (100_000_000..=10_000_000_000).contains(&rate))
}

// x86-64 guarantees SSE2/LFENCE. Keep both the compiler and this vCPU
// from moving a sampled read across the counter. No frequency conversion
// or release decisions are made from the profiler values.
#[inline(always)]
fn read_stamp() -> u64 {
    let (lo,hi): (u32,u32);
    // SAFETY: same unprivileged TSC as userlib::rdtsc. No address or
    // privileged register is accessed. Use a memory clobber on purpose.
    unsafe {
        core::arch::asm!("lfence", "rdtsc", "lfence",
            out("eax") lo, out("edx") hi, options(nostack, preserves_flags));
    }
    (u64::from(hi)<<32) | u64::from(lo)
}

// Keep the last quarter of a delayed slot for the mandatory vision
// gate and a stationary publication. This is the original scheduled due,
// never rounded forward after a late wake. Do not use profiling cycles.
fn reserve_due(wake: u64, due: u64) -> bool {
    !matches!(wake.checked_sub(due), Some(ns) if ns < 750_000)
}

fn optional_advice<T,E>(reserve: bool, fetch: impl FnOnce() -> Result<Option<T>,E>)
    -> Result<Option<T>,E> {
    if reserve { Ok(None) } else { fetch() }
}

// The extra bit belongs only to retired, simulated K rows. The live
// packet, screen snapshot and safety journal retain HOLD and VETO.
fn diagnostic_flags(flags: u64, speed: i64, reserve: bool) -> Option<u64> {
    if flags > 3 || (flags & 1 != 0 && speed != 0) || (reserve && flags & 1 == 0) {
        return None;
    }
    Some(flags | (u64::from(reserve) << 2))
}

// The remote pages are read-only. Preflight can exercise the same
// acquire path while the model is still waiting for the common arm.
#[inline(never)]
fn receive_step(v: &crate::vision::Input<'_>, rx: &aios_bus::sys::LatestSubscriber,
    wake:u64, reserve:bool, buf:&mut [u8;40], marks:&mut [u64;4])
    -> Result<(Option<[u64;12]>,Option<aios_bus::SampleInfo>,u64),isize> {
    let start=read_stamp();
    let sample=v.observation();
    let vision=read_stamp();
    let next=optional_advice(reserve,||bus::newest(rx,wake,buf))?;
    let advice=read_stamp();
    let now=clock_ns();
    *marks=[start,vision,advice,read_stamp()];
    Ok((sample,next,now))
}

// Keep one machine-code path for startup verification and real releases.
// The clock and the caller's destination pages remain distinct.
#[inline(never)]
fn publish_step(
    v: &mut crate::vision::Input<'_>, rail: &mut Rail, tx: &mut aios_bus::LatestPublisher,
    page: &Report, history: &History, row: &crate::slide_page::Page<7>,
    sample: Option<[u64;12]>, wake: u64, now: u64, skipped: u64, polls: [u64;5], lost: u64, reserve: bool,
) -> Result<(u64,u64,[u64;3]),isize> {
    // Nonzero inhibits motion through the same safety gate. The real
    // cumulative count stays in skipped, independent of a reserve hold.
    let inhibit=lost | u64::from(reserve);
    v.step(sample,rail,now,skipped,polls,Some(inhibit));
    let flags=diagnostic_flags(rail.data[5],rail.speed,reserve).ok_or(64isize)?;
    let wire=slide_cdr::encode(now,rail.um as u64,rail.speed).ok_or(39isize)?;
    let encoded=read_stamp();
    if tx.publish_polled(&wire,now,rail.tick)!=Ok(rail.tick) { return Err(40); }
    let delivered=read_stamp();
    let sent=clock_ns();
    let confirmed=read_stamp();
    if sent<now { return Err(51); }
    let check=history.record_cdr(rail.tick,now,rail.um as u64,rail.speed,&wire);
    for (slot,src) in rail.data[16..26].iter_mut().zip(wire.chunks_exact(8)) {
        *slot=u64::from_le_bytes(core::array::from_fn(|i|src[i]));
    }
    rail.data[29]=rail.data[29].max(sent-now);
    page.publish(&rail.data);
    let end=clock_ns();
    let (frame,cap,why)=v.servo_state();
    let d=&rail.data;
    crate::slide_page::ServoLog::put(row,rail.tick,&[rail.tick,wake,now,sent,end,d[2],d[3],flags,d[6],d[7],d[8],d[9],
                    frame,cap|(why<<16),check as u64]).ok_or(52isize)?;
    Ok((end,sent,[encoded,delivered,confirmed]))
}

// The lab opens its stage with 1000 ms left on the unarmed grant.
// Avoid a full tick sleep near that edge on the dedicated controller CPU.
// A group never authorizes a release. Return to Lease for every recheck.
fn lead_idle(now: u64, pending: Option<u64>, used: &mut u64, mut stamp: impl FnMut() -> u64) -> bool {
    use crate::slide_page::MS;
    let Some(left) = pending.and_then(|end| end.checked_sub(now)) else { return false };
    if now == 0 || *used >= 1536 || !(865 * MS..=1040 * MS).contains(&left) {
        return false;
    }
    *used += 1;
    let mut previous = now;
    for _ in 0..2048 {
        let t = stamp();
        if t < previous {
            return false;
        }
        if t - now >= 100_000 {
            return true;
        }
        previous = t;
    }
    previous > now
}

// Rehearsal is never a release. Spending the lead-in is optional,
// but missing any part of the fixed mission still fails the trial.
fn has_lead(arm: u64, now: u64, margin: u64) -> bool {
    now != 0 && arm.checked_sub(now).is_some_and(|left| left >= margin && left != 0)
}

// The ordinary no-frame preflight never confirms camera provenance.
// Exercise the first image and duplicate paths before READY. No lease,
// live grant, subscriber, report or counter is passed to this routine.
#[inline(never)]
fn frame_preflight() -> Result<(), isize> {
    use crate::slide_page::{Page, SENSOR_TTL};
    use crate::vision_policy::{ARMING, BLOCKED, INVALID};
    use crate::vision_wire::{Box2, Camera, Journal, Prediction, Reading, ResultPage, PIXELS};
    use aios_bus::{Config, LatestPublisher, Region};

    #[repr(C, align(64))]
    struct Rig {
        topic: [u8; 8192],
        image: [u8; 16384],
        decision: [u8; 4096],
        journal: [u8; 4096],
        report: [u8; 4096],
        rows: [[u8; 128]; 4],
    }
    const _: () = assert!(core::mem::size_of::<Rig>() <= 40960);
    let mut rig = Rig {
        topic: [0; 8192], image: [0; 16384], decision: [0; 4096],
        journal: [0; 4096], report: [0; 4096], rows: [[0; 128]; 4],
    };
    // SAFETY: All views use disjoint, zeroed, 64-byte aligned memory
    // owned by this stack frame. History uses the separate report tail.
    // No concurrent reader or second writer exists. Nothing escapes.
    let (camera, result, journal, page, history, mut tx) = unsafe {
        let p = rig.report.as_mut_ptr() as usize;
        let cfg = Config::latest(bus::CDR, 1, 128).with_max_age_ns(SENSOR_TTL);
        let bank = Region::init(rig.topic.as_mut_ptr(), 8192, cfg).map_err(|_| 67isize)?;
        (
            Camera::mapped(rig.image.as_mut_ptr() as usize, 16384).ok_or(67isize)?,
            ResultPage::mapped(rig.decision.as_mut_ptr() as usize, 4096).ok_or(67isize)?,
            Journal::mapped(rig.journal.as_mut_ptr() as usize, 4096).ok_or(67isize)?,
            Report::mapped(p, 4096).ok_or(67isize)?,
            History::mapped(p, 4096).ok_or(67isize)?,
            LatestPublisher::new(bank).map_err(|_| 67isize)?,
        )
    };
    let arm = clock_ns();
    if arm == 0 || camera.sequence() != 0 || result.read().is_some() || journal.total() != 0 {
        return Err(68);
    }
    let mut v = crate::vision::Input::loopback(camera, result, journal, arm);
    let mut rail = Rail::new();
    let mut last = arm;
    let mut raw = [0; 12];
    for (i, bytes) in rig.rows.iter_mut().enumerate() {
        // Clear once, repeat it, tighten to a central obstacle, then
        // submit a well-formed reading without matching camera provenance.
        let (seq, why, count) = [(1, ARMING, 1), (1, ARMING, 1),
                                 (2, BLOCKED, 2), (2, INVALID, 3)][i];
        if i != 1 {
            let ns = clock_ns();
            if ns < last { return Err(68); }
            let mut id = camera.publish((i as u64).max(1), ns, &[0; PIXELS]).ok_or(69isize)?;
            if i == 3 { id.check ^= 1; }
            let pred = if i == 0 {
                Prediction { score: 100, ..Prediction::default() }
            } else {
                Prediction { label: 1, rect: Box2 { x: 40, y: 8, w: 16, h: 16 }, score: 87 }
            };
            raw[..8].copy_from_slice(&Reading { id, start: ns, end: ns, pred }.words());
            raw[8] = id.seq;
            result.publish(&raw);
        }
        let wake = clock_ns();
        let sample = v.observation();
        let now = clock_ns();
        if wake < last || now < wake || sample != Some(raw) { return Err(70); }
        // SAFETY: Use the first cache line of each separate 128-byte scratch row.
        let row = unsafe { Page::<7>::mapped(bytes.as_mut_ptr() as usize, 64) }
            .ok_or(67isize)?;
        let (stop, sent, _) = publish_step(&mut v, &mut rail, &mut tx, page, history, row,
            sample, wake, now, 0, [0; 5], 0, false)?;
        let tick = i as u64 + 1;
        let record = crate::slide_page::ServoLog::decode(row).ok_or(71isize)?;
        let receipt = journal.get(count).ok_or(71isize)?;
        if sent < now || stop < sent || record[..5] != [tick, wake, now, sent, stop]
            || record[6] != 0 || record[7] & 1 == 0 || record[12] != seq || record[13] != why << 16
            || journal.total() != count || receipt[1] != seq || receipt[9] != 0 || receipt[10] != why
            || receipt[21] != seq || rail.speed != 0 || rail.um != 130_000
            || page.read() != Some(rail.data)
        {
            return Err(72);
        }
        last = stop;
    }
    Ok(())
}

// Boot-time loopback. It has its own channel, state, safety journal and
// report. It cannot access the real transmitter or publish a live sample.
#[inline(never)]
fn preflight(input: &crate::vision::Input<'_>, rx:&aios_bus::sys::LatestSubscriber,
             refresh: Option<&bus::Lease>) -> Result<(),isize> {
    use aios_bus::{Region,Config,LatestPublisher};
    use crate::slide_page::{Page, SENSOR_TTL};
    use crate::vision_wire::Journal;
    #[repr(C,align(64))]
    struct Scratch {
        topic: [u8;8192],
        report: [u8;4096],
        receipts: [u8;4096],
        rows: [[u8;128];16],
    }
    let mut local = Scratch {
        topic:[0;8192], report:[0;4096], receipts:[0;4096], rows:[[0;128];16],
    };
    // All fields are exclusive, initialized and 64-byte aligned. History
    // occupies the disjoint final 3072 bytes of the report, as in operation.
    let region = unsafe { Region::init(local.topic.as_mut_ptr(),8192,
        Config::latest(bus::CDR,1,128).with_max_age_ns(SENSOR_TTL)) }.map_err(|_|53isize)?;
    let mut shadow=unsafe { LatestPublisher::new(region) }.map_err(|_|54isize)?;
    let base=local.report.as_mut_ptr() as usize;
    let page=unsafe { Report::mapped(base,4096) }.ok_or(55isize)?;
    let hist=unsafe { History::mapped(base,4096) }.ok_or(56isize)?;
    let journal=unsafe { Journal::mapped(local.receipts.as_mut_ptr() as usize,4096) }.ok_or(57isize)?;
    let mut buf=[0;40];
    let mut rail=Rail::new();
    let mut raw=[0u64;12];
    raw[11]=crate::vision_wire::READY;
    let start=clock_ns();
    let mut v=input.rehearsal(journal,start);
    let mut previous=start;
    for (index, emit) in local.rows.iter_mut().enumerate() {
        // Distinct, previously zeroed, 64-byte aligned storage per write.
        let row=unsafe { Page::<7>::mapped(emit.as_mut_ptr() as usize,64) }.ok_or(58isize)?;
        let wake=clock_ns();
        if let Some(lease)=refresh {
            if !lease.live(wake) || !has_lead(lease.arm,wake,4*crate::slide_page::MS) {
                break;
            }
        }
        let mut scratch=[0;4];
        let reserve=index%2==1;
        let (_, seen, now)=receive_step(input,rx,wake,reserve,&mut buf,&mut scratch)?;
        if start==0 || wake<previous || now<wake || seen.is_some() { return Err(63); }
        let tick=index as u64+1;
        if tick>1 && !reserve {
            let hint=Advice { seq:tick-1,tick:tick-1,sensed:previous,finished:previous,offset:0 };
            // Acceptance is deliberately subject to the real age bound.
            // The no-frame gate keeps the private rail stopped either way.
            rail.accept_servo(Advice::parse(&hint.bytes()),now);
        }
        let (stop,_,_)=publish_step(&mut v,&mut rail,&mut shadow,page,hist,row,
                               Some(raw),wake,now,0,[0;5],0,reserve)?;
        let r=crate::slide_page::ServoLog::decode(row).ok_or(59isize)?;
        let sealed=page.read().ok_or(60isize)?;
        if stop<now || r[..3]!=[tick,wake,now] || r[4]!=stop ||
            r[6]!=0 || (r[7]&4!=0)!=reserve || (tick==1 && r[7]&1==0) || r[12]!=0 || sealed!=rail.data ||
            sealed[0]!=tick || sealed[1]!=now || sealed[3]!=0 { return Err(61); }
        previous=now;
    }
    Ok(())
}

pub(super) fn init(argc: isize, argv: *const *const u8) -> Result<(), isize> {
    let [observation, advice] = bus::args(argc, argv)?;
    bus::initialize(observation, bus::CDR)?;
    bus::initialize(advice, bus::ADVICE)
}
pub(super) fn run(argc: isize, argv: *const *const u8, vision: bool) -> Result<(), isize> {
    let ([observation, advice, report, window], extra) = if vision {
        let [a, b, c, d, e, f, g] = bus::args(argc, argv)?;
        ([a, b, c, d], Some(crate::vision::Maps::new([e, f, g])?))
    } else {
        (bus::args(argc, argv)?, None)
    };
    let mut input = extra
        .as_ref()
        .map(crate::vision::Maps::borrow)
        .transpose()?;
    let mut tx = bus::Tx::attach(observation, bus::CDR)?;
    let rx = bus::subscriber(advice, bus::ADVICE)?;
    let map = Mapping::map(report, SHM_PROT_RW).map_err(|_| 36isize)?;
    // Dedicated writable report. This process is the only publisher and
    // the mapping stays live for the full loop.
    let page = unsafe { Report::mapped(map.base() as usize, map.mapped_len()) }.ok_or(37isize)?;
    let continuation = match extra.as_ref() {
        Some(maps) => maps.continuation(map.mapped_len() == 4096 * crate::slide_page::SERVO_PAGES as usize)?,
        None => None,
    };
    // The history occupies only the disjoint tail of the report mapping.
    let history =
        unsafe { History::mapped(map.base() as usize, map.mapped_len()) }.ok_or(37isize)?;
    if vision && map.mapped_len()==4096*crate::slide_page::SERVO_PAGES as usize {
        // The two log extents are disjoint from each other and from
        // Report + History. Both stay borrowed under the same live map.
        let base=map.base() as usize;
        let len=map.mapped_len();
        let book=unsafe {crate::slide_page::ServoLog::mapped(base,len)}.ok_or(47isize)?;
        let polls=unsafe {crate::slide_page::PollLog::mapped(base,len)}.ok_or(47isize)?;
        if !book.virgin(polls) { return Err(66); }
        if !book.layout_ok(continuation) { return Err(66); }
        preflight(input.as_ref().ok_or(62isize)?, &rx,None)?;
        frame_preflight()?;
        crate::slide_page::rehearse_timing().ok_or(65isize)?;
    }
    let mut rail = Rail::new();
    rail.data[31] = READY;
    let mut startup = [0u64; 7];
    let lease = if vision && map.mapped_len()==4096*crate::slide_page::SERVO_PAGES as usize {
        startup[0] = clock_ns();
        let mut used = 0;
        let grant = bus::Lease::open_with_wait(window, || page.publish(&rail.data), |now, pending| {
            startup[1] = now;
            if !lead_idle(now, pending, &mut used, clock_ns) {
                sleep_ticks(1);
            }
        })?;
        startup[2] = clock_ns();
        startup[6] = used;
        grant
    } else {
        bus::Lease::open(window, || page.publish(&rail.data))?
    };
    if let Some(v) = input.as_mut() {
        v.arm(lease.arm)
    }
    let mut pace = Pace::new();
    let mut watch = ReleaseWatch::new(lease.arm);
    let mut grid = Grid {
        next: lease.arm,
        missed: 0,
    };
    let mut buf = [0; 40];
    let mut previous_poll = 0;
    let mut publication = 0;
    let mut resume = 0;
    let mut peak = None;
    // Rate, canonical polls, budgeted waits, additional groups, caps hit.
    let mut polls = [0u64; 5];
    if vision && lease.lab {
        let counter = userlib::rdtsc();
        core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
        polls[0] = poll_ratio(counter, clock_ns());
    }
    if lease.servo() {
        use crate::{slide_page::{ServoLog,MS},timing::{Release,PERIOD_NS}};
        const _: () = assert!(PERIOD_NS==MS);
        // This grant has an integral page-aligned recording area after the
        // existing report. No other writer and no I/O from this loop.
        let log=unsafe { ServoLog::mapped(map.base() as usize,map.mapped_len()) }.ok_or(47isize)?;
        let v=input.as_mut().ok_or(48isize)?;
        // The initial loopback preceded the last peer's address-space
        // setup. Revisit code on this vCPU only in the existing lead-in.
        // No access to the live sender, diagnostic pages or camera writer.
        let before=clock_ns();
        startup[3] = before;
        if has_lead(lease.arm,before,12*MS) && lease.live(before) {
            preflight(v,&rx,Some(&lease))?;
            let check=clock_ns();
            startup[4] = check;
            if has_lead(lease.arm,check,8*MS) && lease.live(check) {
                crate::slide_page::rehearse_timing().ok_or(65isize)?;
            }
        }
        let mut due=lease.arm;
        let mut skipped=0;
        let mut overrun=false;
        let mut peaks=crate::slide_page::ReadPeaks::default();
        // SAFETY: same primary grant as log. PollLog covers only
        // the final 960 bytes, disjoint from the report, K and read peaks.
        let polls_log=unsafe {
            crate::slide_page::PollLog::mapped(map.base() as usize,map.mapped_len())
        }.ok_or(47isize)?;
        let mut rank=crate::slide_page::PollRank::default();
        let mut finished=0;
        let mut previous_end=0;
        startup[5] = clock_ns();
        'ticks: while due<lease.end {
            // Bracket each real probe. Diagnostics never select a clock,
            // release, lease, command or pacing budget.
            let mut first=0;
            let mut count=0u64;
            let mut last=[0u64;3];
            let (mut slow,mut gap,mut total,mut jump)=(0u64,0u64,0u64,0u64);
            let (wake,enter,exit)=loop {
                let start=userlib::rdtsc();
                let a=read_stamp();
                let t=clock_ns();
                let b=read_stamp();
                if !lease.live(t) { break 'ticks; }
                if count==0 {
                    first=a;
                    if previous_end!=0 { jump=t.saturating_sub(previous_end); }
                } else {
                    gap=gap.max(a.saturating_sub(last[2]));
                    jump=jump.max(t.saturating_sub(last[1]));
                }
                count=count.saturating_add(1);
                let cost=b.saturating_sub(a);
                slow=slow.max(cost);
                total=total.saturating_add(cost);
                if t>=due { break (t,a,b); }
                last=[a,t,b];
                let cycles=servo_wait_cycles(polls[0],due-t);
                let mut groups=0;
                let far=distant_hint(due-t,polls[0]);
                let mut reads=0;
                let runway=hint_runway(polls[0],due-t);
                let mut peak_cost=0;
                let mut last_read=start;
                let mut at_group=0;
                let mut probe=next_hint_group(far,0,cycles,polls[0]);
                loop {
                    for _ in 0..16 {
                        if !lease.live(t) { break 'ticks; }
                    }
                    groups+=1;
                    if groups<probe { continue; }
                    let counter=userlib::rdtsc();
                    reads+=1;
                    if !poll_again(start,counter,cycles,groups) { break; }
                    // poll_again proves a forward, strictly in-budget sample.
                    peak_cost=hint_group_cost(peak_cost,last_read,counter,groups-at_group);
                    at_group=groups;
                    last_read=counter;
                    probe=next_hint_group(far,groups,cycles-(counter-start),polls[0]);
                    let left=runway.saturating_sub(counter-start);
                    probe=paced_probe(far,groups,probe,left,peak_cost,polls[0]);
                }
                peaks.note_wait(far,groups,reads);
                polls[2]=polls[2].saturating_add(u64::from(cycles!=0));
                polls[3]=polls[3].saturating_add(groups-1);
                polls[4]=polls[4].saturating_add(u64::from(groups==128));
            };
            polls[1]=polls[1].saturating_add(count);
            let mut marks=[0;4];
            let reserve=reserve_due(wake,due);
            let (sample,next,now)=receive_step(v,&rx,wake,reserve,&mut buf,&mut marks)?;
            if !lease.live(now) { break; }
            if now<wake { return Err(49); }
            // Start is the actual decision instant. If taking the sensor
            // snapshot crosses a release boundary, that window was lost.
            let edge=Release::at(due,now).ok_or(50isize)?;
            skipped+=edge.skipped;
            if let Some(i)=next {
                let a=Advice::parse(&buf);
                if i.trace_id!=a.tick || i.stamp_ns!=a.sensed || i.seq!=a.seq { return Err(38); }
                rail.accept_servo(a,now);
            }
            let row=log.output_at(continuation,rail.tick+1).ok_or(52isize)?;
            let (end,sent,stages)=publish_step(v,&mut rail,&mut tx.socket,page,history,row,
                sample,wake,now,skipped,polls,edge.skipped+u64::from(overrun),reserve)?;
            let after=read_stamp();
            overrun=end>=edge.next_ns;
            let expected=due;
            due=edge.next_ns;
            let _=peaks.note(log,rail.tick,wake,now,marks);
            let _=rank.note(polls_log,[rail.tick,expected,wake,finished,first,count,
                last[0],last[1],last[2],enter,exit,slow,gap,total,jump]);
            let _=rank.sent(rail.tick,now,sent,[marks[3],stages[0],stages[1],stages[2]]);
            finished=after;
            previous_end=end;
        }
        peaks.seal(log);
        rank.seal(polls_log);
        tx.socket.close();
        if let Some(maps) = &extra {
            maps.seal_startup(&startup);
        }
        return Ok(());
    }
    'run: loop {
        let start = if polls[0] != 0 { userlib::rdtsc() } else { 0 };
        let now = clock_ns();
        polls[1] += 1;
        if !lease.live(now) {
            break;
        }
        let due = grid.next;
        if now < due {
            previous_poll = now;
            if controller_can_sleep(
                vision, lease.lab, polls[0], watch.allow_timer(now), pace.can_park(due - now),
            ) {
                sleep_ticks(1);
                let finish = clock_ns();
                let delayed = finish.saturating_sub(now);
                resume = finish;
                watch.resumed(now, finish, due);
                pace.observed(delayed);
                rail.data[30] = rail.data[30].max(delayed);
            } else {
                // This short wait runs on the isolated virtual slide CPU.
                // Probe revocation in guest memory instead of yielding the
                // vCPU with PAUSE. This timestamp can only stop the loop.
                // Re-read both clock and lease above before any release.
                let cycles = poll_wait_cycles(polls[0], due - now);
                let mut groups = 0;
                loop {
                    for _ in 0..16 {
                        if !lease.live(now) {
                            break 'run;
                        }
                    }
                    groups += 1;
                    if cycles == 0 || !poll_again(start, userlib::rdtsc(), cycles, groups) {
                        break;
                    }
                }
                polls[2] += (cycles != 0) as u64;
                polls[3] += groups - 1;
                polls[4] += (groups == 128) as u64;
            }
            continue;
        }
        // Sample before the release timestamp. A publication racing the
        // snapshot will be considered at the next release, never backdated.
        let sensed = input.as_ref().and_then(|v| v.observation());
        let polled = now;
        let now = if vision { clock_ns() } else { polled };
        if vision && !lease.live(now) {
            break;
        }
        let Some(late) = grid.release_after_sample(&mut watch, polled, now) else {
            // A reversed clock cannot support another safe release.
            tx.socket.close();
            return Err(41);
        };
        pace.next_cycle();
        rail.data[80 + bin(late)] += 1;
        let prior = rail.data[1];
        if prior != 0 {
            rail.data[96 + bin(now.saturating_sub(prior).abs_diff(PERIOD))] += 1;
        }
        if let Some(i) = bus::newest(&rx, now, &mut buf)? {
            let a = Advice::parse(&buf);
            if i.trace_id != a.tick || i.stamp_ns != a.sensed || i.seq != a.seq {
                return Err(38);
            }
            // A producer may have published after the timestamp at the top
            // of this loop. Leaving such a result until next tick is safe.
            rail.accept(a, now);
        }
        if let Some(v) = input.as_mut() {
            v.step(sensed, &mut rail, now, grid.missed, polls, None);
        } else {
            rail.step(now, grid.missed);
        }
        let wire = slide_cdr::encode(now, rail.um as u64, rail.speed).ok_or(39isize)?;
        // The only CDR subscriber polls independently on CPU 2.
        if tx.socket.publish_polled(&wire, now, rail.tick) != Ok(rail.tick) {
            return Err(40);
        }
        history.record(rail.tick, now, rail.um as u64, rail.speed, &wire);
        for (slot, src) in rail.data[16..26].iter_mut().zip(wire.chunks_exact(8)) {
            *slot = u64::from_le_bytes(core::array::from_fn(|i| src[i]));
        }
        rail.data[29] = rail.data[29].max(clock_ns().saturating_sub(now));
        rail.data[112..127].copy_from_slice(&watch.counters());
        page.publish(&rail.data);
        if lease.lab && peak.is_none_or(|high| late > high) {
            if let Some(source) = input.as_ref() {
                source.note_delay(&[rail.tick, due, publication, previous_poll, resume, polled, now]);
                peak = Some(late);
            }
        }
        publication = clock_ns();
        watch.published(now, publication);
        previous_poll = 0;
        resume = 0;
    }
    tx.socket.close();
    Ok(())
}
