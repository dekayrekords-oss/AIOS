//! Standalone simulation. All runtime handles are supplied by the desktop
//! bootstrap. Publication never waits for a display, subscriber or reply.
use crate::{
    slide_bus as bus, slide_cdr,
    slide_control::{Advice, Grid, Pace, Rail, ReleaseWatch},
    slide_page::{bin, History, Report, PERIOD, READY},
};
use aios_bus::sys::{clock_ns, Mapping};
use userlib::{sleep_ticks, SHM_PROT_RW};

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
    // The history occupies only the disjoint tail of the report mapping.
    let history =
        unsafe { History::mapped(map.base() as usize, map.mapped_len()) }.ok_or(37isize)?;
    let mut rail = Rail::new();
    rail.data[31] = READY;
    let lease = bus::Lease::open(window, || page.publish(&rail.data))?;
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
    'run: loop {
        let now = clock_ns();
        if !lease.live(now) {
            break;
        }
        let due = grid.next;
        if now < due {
            previous_poll = now;
            if watch.allow_timer(now) && pace.can_park(due - now) {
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
                for _ in 0..16 {
                    if !lease.live(now) {
                        break 'run;
                    }
                }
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
            v.step(sensed, &mut rail, now, grid.missed);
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
