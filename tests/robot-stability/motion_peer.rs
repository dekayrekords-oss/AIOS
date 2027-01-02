//! Duplicate only still-unanswered inference, never a controller release.
//! Each pinned worker owns an output page. The servo reads one immutable
//! winner index and one bounded page snapshot, without waiting for either.
use super::*;
use std::sync::atomic::AtomicU8;

const GUARD_NS: u64 = if cfg!(motion_hour) { 40_000 } else { 220_000 };
const WITHHOLD: std::ops::RangeInclusive<u64> = 20_001..=20_003;
fn withhold(tick: u64) -> bool {
    // Repeat only the injected AI fault pattern. Never reset the live grid.
    #[cfg(motion_two_hour)]
    let tick = if tick > 3_600_000 { tick - 3_600_000 } else { tick };
    WITHHOLD.contains(&tick) || (cfg!(motion_endurance) && matches!(tick,
        500_001..=500_003 | 1_000_001..=1_000_003 | 1_500_001..=1_500_003 |
        1_999_997..=1_999_999)) || (cfg!(motion_hour) && matches!(tick,
        2_500_001..=2_500_003 | 3_000_001..=3_000_003 | 3_599_997..=3_599_999))
}
const _: () = assert!(GUARD_NS < PERIOD_NS && cfg!(servo_soak) && !cfg!(servo_watch));
type Record = [u64; 10];

// Only retire this period's watch after a snapshot of THIS period is available.
// A late observation is still eligible up to its original deadline. Never replay.
fn next_watch(start: u64, now: u64, sensed: u64) -> Option<u64> {
    let due = start + now.checked_sub(start)? / PERIOD_NS * PERIOD_NS;
    (now >= due + GUARD_NS && sensed >= due && sensed <= now)
        .then_some(due + PERIOD_NS + GUARD_NS)
}

pub(super) fn reserve_cpu(lanes: &[usize]) -> usize {
    assert_eq!(lanes.len(), 3);
    let mut mask = [0u64; 16];
    // SAFETY: current thread only, writable 1024-bit CPU set.
    assert_eq!(unsafe {
        sched_getaffinity(0, std::mem::size_of_val(&mask), mask.as_mut_ptr())
    }, 0);
    let cpu = (0..1024usize).find(|n| !lanes.contains(n) &&
        mask[n / 64] & (1u64 << (n % 64)) != 0).expect("four allowed logical CPUs");
    controls();
    println!("PEER_CPU reserve={cpu} threshold_ns={GUARD_NS}");
    #[cfg(not(motion_endurance))]
    println!("PEER_INJECT primary_withheld=20001..20003 live=true");
    #[cfg(all(motion_endurance, not(motion_hour)))]
    println!("PEER_INJECT starts=20001,500001,1000001,1500001,1999997 length=3 live=true");
    #[cfg(motion_two_hour)]
    println!("PEER_INJECT starts=20001,500001,1000001,1500001,1999997,2500001,3000001,3599997,3620001,4100001,4600001,5100001,5599997,6100001,6600001,7199997 length=3 live=true");
    #[cfg(all(motion_hour, not(motion_two_hour)))]
    println!("PEER_INJECT starts=20001,500001,1000001,1500001,1999997,2500001,3000001,3599997 length=3 live=true");
    cpu
}

pub(super) struct Pair<'a> {
    pages: [&'a ResultPage; 2],
    // Entry k belongs exclusively to control tick k+1, never reused.
    winner: Vec<AtomicU8>,
}

pub(super) struct Worker {
    records: Vec<Record>,
    confirmed: Vec<[u64; 1]>,
    completed: usize,
    conflicts: usize,
    max_read_gap: u64,
}

impl<'a> Pair<'a> {
    pub(super) fn new(primary: &'a ResultPage, reserve: &'a ResultPage) -> Self {
        Self {
            pages: [primary, reserve],
            winner: (0..WINDOWS).map(|_| AtomicU8::new(0)).collect(),
        }
    }

    fn publish(&self, lane: usize, msg: Words) -> bool {
        let tick = msg[1] as usize;
        assert!((1..=WINDOWS).contains(&tick) && msg[0] == msg[1]);
        // No competing writes to either page. Publish the whole result
        // before making its lane visible. A stopped worker cannot reserve
        // a slot and prevent another worker from finishing it.
        self.pages[lane].publish(&msg);
        self.winner[tick-1].compare_exchange(0, lane as u8 + 1,
            Ordering::Release, Ordering::Relaxed).is_ok()
    }

    pub(super) fn read(&self, tick: usize) -> Option<Words> {
        let tag = self.winner.get(tick.checked_sub(1)?)?.load(Ordering::Acquire);
        let page = self.pages.get(tag.checked_sub(1)? as usize)?;
        page.read().filter(|r| r[0] == tick as u64 && r[1] == tick as u64)
    }

    pub(super) fn run(&self, clock: &Clock, cpu: usize, topic: &ResultPage, lane: usize,
                      #[cfg(motion_relief)] relay: &motion_relief::Relay<'_>) -> Worker {
        pin(cpu);
        let mut model = Inference::new();
        std::hint::black_box(model.propose(1, (1, 1, 130_000, 0)));
        let mut stats = Worker {
            records: ready_rows(WINDOWS), confirmed: ready_rows(WINDOWS),
            completed: 0, conflicts: 0, max_read_gap: 0,
        };
        let start = clock.start();
        let end = start + DURATION;
        let mut previous = start;
        let mut last = 0;
        let mut alarm = start + GUARD_NS;
        loop {
            let now = clock.now();
            if now >= end { break; }
            // Assist only a due, still-unclaimed release. The exclusive
            // controller guard is dropped before any inference begins.
            #[cfg(motion_relief)]
            relay.poll(start, now, lane + 1, self);
            if lane == 1 && cfg!(motion_hour) {
                // Already pinned to the fourth allowed CPU. Avoid depending on
                // a single timed sleep or assuming that the servo woke first.
                if now < alarm {
                    std::hint::spin_loop();
                    continue;
                }
            } else if lane == 1 {
                if now < alarm {
                    thread::sleep(Duration::from_nanos(alarm - now));
                    continue;
                }
                // One alarm per absolute period. A delayed service wake
                // consults only the current state, never past observations.
                let index = (now - start) / PERIOD_NS;
                let target = start + index * PERIOD_NS + GUARD_NS;
                alarm = target + PERIOD_NS;
                if now < target {
                    alarm = target;
                    continue;
                }
            } else if now < start {
                std::hint::spin_loop();
                continue;
            }
            stats.max_read_gap = stats.max_read_gap.max(now - previous);
            previous = now;
            let Some(packet) = topic.read().filter(|r| r[0] > last) else {
                std::hint::spin_loop();
                continue;
            };
            let state = observation(packet).unwrap();
            if lane == 1 && cfg!(motion_hour) {
                let Some(next) = next_watch(start, clock.now(), state.1) else {
                    std::hint::spin_loop();
                    continue;
                };
                alarm = next;
            }
            last = state.0;
            // Exercise the actual standby input path at predeclared ticks.
            // The reserve gets no signal and no special wake-up.
            if lane == 0 && withhold(last) { continue; }
            let i = last as usize - 1;
            if self.winner[i].load(Ordering::Acquire) != 0 { continue; }
            let begun = clock.now();
            if begun >= end || (lane == 1 && (state.1 < alarm - PERIOD_NS - GUARD_NS ||
                    (cfg!(motion_hour) && begun >= alarm - GUARD_NS))) {
                continue;
            }
            let (mut a, votes) = model.propose(last, state);
            a.finished = clock.now();
            let chosen = self.publish(lane, pack(a));
            let confirmed = clock.now();
            stats.completed += 1;
            if chosen {
                stats.records[i] = [a.seq, last, a.sensed, begun, a.finished, a.offset as u64,
                    votes[0] as u64, votes[1] as u64, votes[2] as u64, votes[3] as u64];
                stats.confirmed[i] = [confirmed];
            } else {
                stats.conflicts += 1;
            }
        }
        stats
    }

    pub(super) fn retire(&self, start: u64, ctrl: &[[u64; 19]], a: Worker, b: Worker)
        -> (Vec<Record>, Watch)
    {
        let mut rows = Vec::with_capacity(ctrl.len());
        let mut receipts = Vec::with_capacity(ctrl.len());
        let mut counts = [0usize; 3];
        let mut late = 0;
        let mut peak = 0;
        let mut worst = (0usize, 0usize);
        for (i, r) in ctrl.iter().enumerate() {
            let tag = self.winner[i].load(Ordering::Acquire) as usize;
            counts[tag] += 1;
            if tag == 0 { continue; }
            let (elected, other) = if tag == 1 { (&a, &b) } else { (&b, &a) };
            let row = elected.records[i];
            let observed = elected.confirmed[i][0];
            assert_eq!(other.records[i][0], 0);
            assert_eq!((row[0], row[1], row[2]), (i as u64 + 1, r[5], r[2]));
            assert!(row[4] <= observed);
            let due = start + (r[1] - start) / PERIOD_NS * PERIOD_NS;
            if observed >= due + PERIOD_NS { late += 1; }
            if observed - due > peak {
                peak = observed - due;
                worst = (i + 1, tag);
            }
            rows.push(row);
            receipts.push([row[0], tag as u64, observed]);
        }
        assert_eq!(rows.len() + a.conflicts + b.conflicts, a.completed + b.completed);
        println!("PEER_RESULT primary={} reserve={} absent={} duplicates_discarded={} confirmed_late={} peak_ns={} primary_gap_ns={} reserve_gap_ns={}",
            counts[1], counts[2], counts[0], a.conflicts+b.conflicts, late, peak,
            a.max_read_gap, b.max_read_gap);
        if cfg!(motion_hour) {
            println!("PEER_MARGIN tick={} lane={} worst_ns={} slack_ns={}",
                worst.0, worst.1, peak, PERIOD_NS as i128 - peak as i128);
        }
        save("servo-choices.bin", &receipts);
        (rows, Watch::prepare())
    }
}

fn controls() {
    if cfg!(motion_hour) {
        let t = 17 * PERIOD_NS + 71;
        let g = GUARD_NS;
        let p = PERIOD_NS;
        assert_eq!(g, 40_000);
        assert_eq!(next_watch(t, t-1, t-1), None);
        assert_eq!(next_watch(t, t+g-1, t), None);
        assert_eq!(next_watch(t, t+g, t), Some(t+p+g));
        assert_eq!(next_watch(t, t+g, t+g+1), None);
        assert_eq!(next_watch(t, t+p+g, t+p-1), None);
        assert_eq!(next_watch(t, t+p+300_000, t+p+290_000), Some(t+2*p+g));
        assert_eq!(next_watch(t, t+2*p-1, t+p), Some(t+2*p+g));
        assert_eq!(next_watch(t, t+2*p, t+p), None);
        assert_eq!(next_watch(t, t+8*p+g, t+8*p), Some(t+9*p+g));
        let withheld = if cfg!(motion_two_hour) { 48 } else { 24 };
        assert_eq!((1..=WINDOWS as u64).filter(|&i| withhold(i)).count(), withheld);
        println!("PEER_WATCH_CONTROLS windows=9 withheld={withheld} guard_ns=40000");
    }
    let (mut a, mut b) = (Ram::new(), Ram::new());
    let p = Pair::new(a.page(), b.page());
    let msg = |tick: u64, value: u64| {
        let mut w = [0; 12];
        w[0] = tick;
        w[1] = tick;
        w[4] = value;
        w
    };
    assert!(p.read(0).is_none() && p.read(1).is_none());
    assert!(p.publish(0, msg(1, 7)));
    assert!(!p.publish(1, msg(1, 8)));
    assert_eq!(p.read(1), Some(msg(1, 7)));
    // Withhold the primary for the three states missing in the old case.
    for tick in 2..=4 {
        assert!(p.publish(1, msg(tick, 9)));
        assert_eq!(p.read(tick as usize), Some(msg(tick, 9)));
    }
    assert!(!p.publish(0, msg(4, 10)));
    assert_eq!(p.read(4), Some(msg(4, 9)));
    assert!(p.read(1).is_none() && p.read(2).is_none());
    assert!(p.publish(0, msg(5, 11)));
    assert_eq!(p.read(5), Some(msg(5, 11)));
    assert!(p.read(6).is_none());
    println!("PEER_CONTROLS isolated=true primary_gap=3 duplicates_refused=2 stale_refused=2");
}
