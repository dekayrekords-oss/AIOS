//! Pinned inference. Use the latest distinct CDR observation and drop
//! superseded work. No IPC wait on the desktop, COM2 or natural language.
use crate::{
    slide_bus as bus, slide_cdr,
    slide_control::{Advice, Model, PollCadence},
    slide_page::{bin, fresh, ModelStats, MS, READY, SENSOR_TTL},
};
use aios_bus::sys::{clock_ns, Mapping};
use userlib::sleep_ticks;

#[path = "observation_window.rs"]
mod observation_window;
use observation_window::Window;

pub(super) fn run(argc: isize, argv: *const *const u8) -> Result<(), isize> {
    let [observation, advice, window, report] = bus::args(argc, argv)?;
    let rx = bus::subscriber(observation, bus::CDR)?;
    let mut tx = bus::Tx::attach(advice, bus::ADVICE)?;
    let mut wire = [0; slide_cdr::BYTES];
    let mut m = Model::new();
    // Warm the parameter and scratch pages before the epoch. This output
    // has no sensor sample and must never enter the advice bus.
    let warm = core::hint::black_box(m.infer(1, 130_000, 0));
    if !(-10..=10).contains(&warm) {
        return Err(46);
    }
    let map = Mapping::map(report, userlib::SHM_PROT_RW).map_err(|_| 44isize)?;
    // Only this process may write model statistics. The map outlives page.
    let page =
        unsafe { ModelStats::mapped(map.base() as usize, map.mapped_len()) }.ok_or(45isize)?;
    let mut progress = [0u64; 24];
    progress[0] = READY;
    let lease = bus::Lease::open(window, || page.publish(&progress))?;
    let window = Window::new(lease.lab, lease.arm);
    let mut schedule = PollCadence::new(lease.arm);
    let mut seen = 0;
    let mut count = 0;
    loop {
        let now = clock_ns();
        if !lease.live(now) {
            break;
        }
        // Deterministic fault injection in the bounded audit profile ONLY.
        // The controller and desktop are unaware of this window.
        if now < lease.arm || !window.permits(now, now) {
            sleep_ticks(2);
            continue;
        }
        // Only this process reads the CDR topic. Never register a wait
        // that could require the controller to enter the kernel to wake us.
        // The slot carries its own sequence and the full sample is always
        // validated below. A hint cannot authorize an inference.
        let hint = rx.region().notify();
        if rx.latest_seq() <= seen {
            if schedule.park(now) {
                progress[2] += 1;
                sleep_ticks(1);
                if schedule.resumed(now, clock_ns()) {
                    progress[4] += 1;
                }
            } else {
                progress[3] += 1;
                // Bounded group, then sample clock and lease again.
                for _ in 0..32 {
                    if rx.region().notify() != hint {
                        break;
                    }
                }
            }
            continue;
        }
        let Some(i) = bus::newest(&rx, now, &mut wire)? else {
            sleep_ticks(1);
            continue;
        };
        if i.seq <= seen {
            sleep_ticks(1);
            continue;
        }
        let (sensed, p, v) = slide_cdr::decode(&wire).ok_or(41isize)?;
        if i.stamp_ns != sensed || i.trace_id != i.seq {
            return Err(42);
        }
        seen = i.seq;
        schedule.consumed(sensed);
        // A notification may race the clock sampled at the loop entrance.
        // Exclude observations from the pause even on the first poll after it.
        let started = clock_ns();
        if !fresh(sensed, started, SENSOR_TTL) || !window.permits(sensed, started) {
            continue;
        }
        let offset = m.infer(seen, p, v);
        let finished = clock_ns();
        // Inference itself may cross the start of the injection. No advice
        // sequence is allocated until both freshness and this fence pass.
        if !fresh(sensed, finished, SENSOR_TTL) || !window.permits(sensed, finished) {
            continue;
        }
        count += 1;
        let a = Advice {
            seq: count,
            tick: seen,
            sensed,
            finished,
            offset,
        };
        // Advice is only sampled at the next real controller release.
        if tx.socket.publish_polled(&a.bytes(), sensed, seen) != Ok(count) {
            return Err(43);
        }
        progress[1] = count;
        progress[6] = progress[6].max(finished - sensed);
        progress[7] = seen;
        progress[8 + bin(finished - sensed)] += 1;
        page.publish(&progress);
    }
    page.publish(&progress);
    tx.socket.close();
    Ok(())
}
