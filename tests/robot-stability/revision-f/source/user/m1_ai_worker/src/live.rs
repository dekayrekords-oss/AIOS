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

// The only publisher runs on an absolute 4 ms grid. On the first
// permitted park after consumption, combine empty turns only while the
// next possible publication is still at least 2 ms beyond the wake target.
// This is a hint. It never creates an observation or authorizes inference.
fn model_wait_ticks(lab: bool, arm: u64, seen: u64, now: u64) -> u64 {
    let period = crate::slide_page::PERIOD;
    if !lab || arm == 0 || seen < arm || now < seen
        || (seen - arm) / period != (now - arm) / period
    {
        return 1;
    }
    let remaining = period - (now - arm) % period;
    if now.checked_add(remaining).is_none() {
        return 1;
    }
    (remaining.saturating_sub(2_000_000) / 200_000).clamp(1, 6)
}

// A completed CDR command owns one absolute slot. Never add 1 ms to a
// delayed sensed stamp. At least 800 us must still remain before the
// next possible slot. The two 200 us ticks are a scheduling hint only.
fn servo_idle_edge(arm: u64, stamp: u64, now: u64, cooldown: u64) -> Option<u64> {
    use crate::slide_page::MS;
    if arm == 0 || stamp < arm || now < stamp || now < cooldown {
        return None;
    }
    let edge = stamp.checked_add(MS - (stamp - arm) % MS)?;
    (edge.checked_sub(now)? >= 800_000).then_some(edge)
}

fn servo_resume(begin: u64, end: u64, edge: u64) -> (bool, u64) {
    if end < begin || end >= edge {
        (true, begin.max(end).saturating_add(64_000_000))
    } else {
        (false, 0)
    }
}

// Notifications only shorten an idle scan. Stay out of the scheduler
// while there is no new CDR data. The caller rechecks clock, lease and
// the injection window before reading any message, including on change.
fn wait_notification(mut changed:impl FnMut()->bool, mut live:impl FnMut()->bool) -> u64 {
    for group in 1..=8 {
        for _ in 0..512 {
            if changed() { return group; }
        }
        if !live() { return group; }
    }
    8
}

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
    let mut progress = [0u64; 28];
    progress[0] = READY;
    let lease = bus::Lease::open(window, || page.publish(&progress))?;
    let fast=lease.servo();
    // The ordinary brake model already has a startup test. Also exercise
    // the full int8 path before the first scheduled observation. Never
    // lend its scratch output, state, or timing credit to the live stream.
    if fast {
        let before=clock_ns();
        if before>=lease.arm || !lease.live(before) { return Err(48); }
        let mut scratch=crate::servo_infer::Inference::new();
        let (trial,_)=core::hint::black_box(scratch.propose(1,(1,1,130_000,0)));
        let after=clock_ns();
        if after<before || after>=lease.arm || !lease.live(after) ||
            (trial.seq,trial.tick,trial.sensed,trial.finished)!=(1,1,1,0) ||
            !(0..=10).contains(&trial.offset) {
            return Err(49);
        }
    }
    let mut inference=crate::servo_infer::Inference::new();
    let mut counts=[0u64;16];
    let extra=if fast {
        // ModelStats occupies only the first 256 bytes. Region and grant
        // remain unchanged. This task is the only writer of the suffix.
        let base=(map.base() as usize).checked_add(512).ok_or(47isize)?;
        let len=map.mapped_len().checked_sub(512).ok_or(47isize)?;
        Some(unsafe { crate::slide_page::NetworkCounts::mapped(base,len) }.ok_or(47isize)?)
    } else { None };
    let mut due=lease.arm;
    let window = Window::new(lease.lab, lease.arm);
    let mut schedule = PollCadence::new(lease.arm);
    let mut seen = 0;
    let mut first_empty = None;
    let mut nap_sample = None;
    let mut cooldown = 0;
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
            // The servo has a new decision every millisecond. Do not
            // predict its next sample with the ordinary 4 ms schedule.
            if fast {
                // Spend this opportunity once, only after a validated
                // reply to a real input. Even on a slow wake the next
                // iteration starts at clock, lease and outage validation.
                if let Some(stamp) = nap_sample.take() {
                    if let Some(edge) = servo_idle_edge(lease.arm, stamp, now, cooldown) {
                        let begin = clock_ns();
                        if !lease.live(begin) { break; }
                        if begin >= now && window.permits(stamp, begin)
                            && servo_idle_edge(lease.arm, stamp, begin, cooldown) == Some(edge)
                            && rx.latest_seq() == seen && rx.region().notify() == hint
                        {
                            sleep_ticks(2);
                            let end = clock_ns();
                            let (late, until) = servo_resume(begin, end, edge);
                            cooldown = until;
                            progress[2] += 1;
                            progress[4] += late as u64;
                            progress[24] += 1;
                            progress[25] += 2;
                            progress[26] += late as u64;
                            progress[27] = progress[27].max(end.saturating_sub(begin));
                            if end < begin || !lease.live(end) { break; }
                            continue;
                        }
                        // Discard any stale snapshot. The outer loop
                        // checks a new publication and the current time.
                        continue;
                    }
                }
                // A read of the notification word is enough to end this
                // bounded idle scan. Do not enter the kernel every 64
                // loads while this dedicated worker waits. Recheck the
                // actual clock and lease before inspecting any payload.
                progress[3]+=wait_notification(||rx.region().notify()!=hint, ||lease.live(now));
                continue;
            }
            if schedule.park(now) {
                let (begin, ticks) = if let Some(stamp) = first_empty.take() {
                    let check = clock_ns();
                    if !lease.live(check) {
                        break;
                    }
                    if rx.latest_seq() > seen || !schedule.park(check) {
                        continue;
                    }
                    (check, model_wait_ticks(lease.lab, lease.arm, stamp, check))
                } else {
                    (now, 1)
                };
                progress[2] += 1;
                sleep_ticks(ticks);
                let end = clock_ns();
                let late = schedule.resumed(begin, end);
                if late {
                    progress[4] += 1;
                }
                if ticks > 1 {
                    progress[24] += 1;
                    progress[25] += ticks;
                    progress[26] += late as u64;
                    progress[27] = progress[27].max(end.saturating_sub(begin));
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
        if fast { nap_sample = None; }
        schedule.consumed(sensed);
        if lease.lab {
            first_empty = Some(sensed);
        }
        // A notification may race the clock sampled at the loop entrance.
        // Exclude observations from the pause even on the first poll after it.
        let started = clock_ns();
        if !fresh(sensed, started, SENSOR_TTL) || !window.permits(sensed, started) {
            continue;
        }
        // Every state gets the braking model. Also run the 256 x 1024 x 4
        // int8 network at 25 Hz on fresh CDR input. Network predictions
        // never grant actuator access or override the per-step CBF.
        let offset = if let Some(log)=extra.filter(|_|started>=due) {
            let (proposal,y)=inference.propose(count+1,(seen,sensed,p,v));
            let when=clock_ns();
            if !lease.live(when) || when<started { break; }
            due=started+(40*MS-(started-lease.arm)%(40*MS));
            counts[0]+=1;
            counts[1]=counts[1].max(when-started);
            let second=(when-lease.arm)/(1000*MS);
            if second<10 { counts[2+second as usize]+=1; }
            counts[12]=counts[12].rotate_left(7)^(y[0] as u64)^seen;
            counts[13]+=u64::from(when-sensed<=2*MS);
            counts[14]=seen;
            counts[15]=when;
            log.publish(&counts);
            proposal.offset
        } else { m.infer(seen,p,v) };
        let finished = clock_ns();
        // Inference itself may cross the start of the injection. No advice
        // sequence is allocated until both freshness and this fence pass.
        if !fresh(sensed, finished, if fast { 2 * MS } else { SENSOR_TTL })
            || !window.permits(sensed, finished) || (fast && !lease.live(finished)) {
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
        if fast { nap_sample = Some(sensed); }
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
