//! Host characterization of the real M1 loop. The runner extracts the
//! production function, limits, stats and publication code without edits.
//! Time and transport are simulated. There is no guest or actuator here.
#![forbid(unsafe_code)]

#[path = "../../user/m1_rt_ctrl/src/timing.rs"]
pub mod timing;
#[path = "../../user/m1_rt_ctrl/src/trace.rs"]
pub mod trace;
#[path = "../../xtask/examples/edge_replay/analysis.rs"]
pub mod analysis;

use aios_bus::m1::*;
use aios_bus::{LatestSample as Sample, SampleInfo};
use m1_infer::{infer, PlantView, TICK_DONE, TICK_STALL_END, TICK_UNSAFE_END};
use std::cell::{Cell, RefCell};
use timing::{wait_release, Grid, Totals, PERIOD_NS as RT_PERIOD_NS};

include!(env!("EDGE_LOOP_SOURCE"));

const BASE: u64 = 1_000_000_000;
thread_local! {
    static NOW: Cell<u64> = const { Cell::new(BASE) };
    static DIAGNOSTICS: RefCell<String> = const { RefCell::new(String::new()) };
}

fn clock_ns() -> u64 {
    NOW.with(Cell::get)
}

// Model a scheduler which returns at the next release. The production
// wait_release still decides when to park and how to advance its grid.
// The separate timing tests inject early, late and stalled clocks.
fn sleep_ticks(ticks: u64) {
    assert_eq!(ticks, 1);
    let due = clock_ns() + RT_PERIOD_NS;
    observations::pace(due);
    assert_eq!(due, clock_ns() + 1_000_000);
    NOW.with(|now| now.set(due));
}

fn write(fd: u64, bytes: &[u8]) -> i64 {
    assert_eq!(fd, 1);
    DIAGNOSTICS.with(|out| out.borrow_mut().push_str(std::str::from_utf8(bytes).unwrap()));
    bytes.len() as i64
}

struct Publication {
    data: Vec<u8>,
    trace_id: u64,
    stamp: u64,
}

#[derive(Default)]
struct LatestPublisher<'a> {
    writes: Vec<Publication>,
    tap: Option<&'a mut dyn FnMut(&[u8])>,
}
type RingPublisher<'a> = LatestPublisher<'a>;

impl LatestPublisher<'_> {
    fn publish(&mut self, raw: &[u8], stamp: u64, id: u64) -> Result<u64, ()> {
        assert_eq!(stamp, clock_ns());
        self.writes.push(Publication { data: raw.to_vec(), trace_id: id, stamp });
        if let Some(tap) = self.tap.as_mut() {
            tap(raw);
        }
        Ok(self.writes.len() as u64)
    }
}

// Retain the last reply exactly as a latest-value transport would. A worker
// that stops publishing does not immediately remove the last valid target.
#[derive(Default)]
struct LatestSubscriber(Cell<Option<(AdvisorTarget, u64)>>);

impl LatestSubscriber {
    fn latest(&self, now: u64, out: &mut [u8]) -> Result<Sample, ()> {
        let Some((target, stamp_ns)) = self.0.get() else {
            return Ok(Sample::None);
        };
        target.to_bytes(out).unwrap();
        let info = SampleInfo {
            seq: target.inference_seq + 1,
            trace_id: target.inference_seq,
            stamp_ns,
            len: AdvisorTarget::BYTES,
            flags: 0,
        };
        Ok(match freshness(&|| now, stamp_ns, ADVISOR_MAX_AGE_NS) {
            Freshness::Fresh { .. } => Sample::Fresh(info),
            Freshness::Stale { age_ns } => Sample::Stale { info, age_ns },
        })
    }
}

struct Outcome {
    result: Result<LoopStats, isize>,
    records: Vec<M1TelemetryRecord>,
    attempts: [u32; TICK_DONE as usize],
}

// Withhold responses for 'absent' consecutive releases at the indicated
// plant tick, or from then onward if the worker never comes back.
fn exercise(at: u64, absent: u32) -> Outcome {
    exercise_with_tap(at, absent, None)
}

fn exercise_with_tap(
    at: u64, absent: u32, tap: Option<&mut dyn FnMut(&[u8])>,
) -> Outcome {
    exercise_mode(at, absent, tap, false)
}

fn exercise_mode(
    at: u64, absent: u32, tap: Option<&mut dyn FnMut(&[u8])>, disk: bool,
) -> Outcome {
    NOW.with(|now| now.set(BASE));
    DIAGNOSTICS.with(|out| out.borrow_mut().clear());
    let mut state = LatestPublisher::default();
    let mut commands = LatestPublisher::default();
    let mut ring = RingPublisher { tap, ..Default::default() };
    let advisor = LatestSubscriber::default();
    let mut attempts = [0; TICK_DONE as usize];
    let result = run_rt_loop(
        &mut state, &advisor, &mut commands, &mut ring, disk,
        |tick, plant, now| {
            let count = &mut attempts[tick as usize];
            *count += 1;
            if (tick == at && *count <= absent) || (tick >= at && absent == u32::MAX) {
                return Ok(());
            }
            // In the existing M1 stall phase infer intentionally publishes
            // nothing. Model it once for the unchanged plant, then keep silence.
            if (TICK_UNSAFE_END..TICK_STALL_END).contains(&tick) && *count > 1 {
                return Ok(());
            }
            let target = infer(PlantView {
                tick, pos_mm: plant.pos_mm, vel_mm_s: plant.vel_mm_s,
                obs_dist_mm: plant.obs_dist_mm,
            });
            if target.publish {
                advisor.0.set(Some((AdvisorTarget {
                    inference_seq: tick,
                    target_pos_mm: target.target_pos_mm,
                    max_vel_mm_s: target.max_vel_mm_s,
                    confidence_bp: target.confidence_bp,
                    phase_flags: target.phase_flags,
                }, now)));
            }
            Ok(())
        },
    );
    assert_eq!(state.writes.len(), ring.writes.len() + 1);
    assert_eq!(state.writes[0].stamp, BASE);
    // Account for every write independently of the loop counters. Each
    // completed plant step has one final decision. All preceding releases
    // and the entire failed step must publish neutral commands only.
    let mut decisions = Vec::new();
    let mut slot = 0usize;
    let mut last_target = 0;
    let active_slots = attempts.iter().map(|&n| n as usize).sum::<usize>();
    let expected = if disk && result.is_ok() { active_slots.max(1_000) } else { active_slots };
    assert_eq!(commands.writes.len(), expected);
    for (tick, &attempt_count) in attempts.iter().enumerate() {
        for attempt in 1..=attempt_count {
            let publication = &commands.writes[slot];
            let cmd = ControlCmd::from_bytes(&publication.data).unwrap();
            let due = BASE + (slot as u64 + 1) * 1_000_000;
            assert_eq!(publication.stamp, due);
            assert_eq!((cmd.tick, cmd.loop_jitter_ns), (tick as u64, 0));
            if tick < ring.writes.len() && attempt == attempt_count {
                assert_eq!(ring.writes[tick].stamp, due);
                assert_eq!(state.writes[tick + 1].stamp, due);
                decisions.push((cmd, publication.trace_id));
                if !(8..12).contains(&tick) {
                    last_target = tick as u64;
                }
            } else {
                assert_eq!((cmd.applied_vel_mm_s, cmd.vetoed, cmd.stale_fallback), (0, 0, 1));
                assert_eq!(publication.trace_id, last_target);
            }
            slot += 1;
        }
    }
    assert_eq!(slot, active_slots);
    for entry in &commands.writes[active_slots..] {
        let cmd = ControlCmd::from_bytes(&entry.data).unwrap();
        assert_eq!(entry.stamp, BASE + (slot as u64 + 1) * 1_000_000);
        assert_eq!((cmd.tick, cmd.loop_jitter_ns, entry.trace_id), (16, 0, 0));
        assert_eq!((cmd.applied_vel_mm_s, cmd.vetoed, cmd.stale_fallback), (0, 0, 1));
        slot += 1;
    }
    assert_eq!(slot, commands.writes.len());
    assert_eq!(decisions.len(), ring.writes.len());
    let holds = slot - decisions.len();
    let output = DIAGNOSTICS.with(|out| out.take());
    if let Ok(stats) = &result {
        assert!(output.is_empty());
        assert_eq!(stats.stop_holds, (expected - active_slots) as u64);
        assert_eq!(stats.last_decision_ns, BASE + active_slots as u64 * 1_000_000);
        assert_eq!(stats.last_finish_ns, BASE + slot as u64 * 1_000_000);
        assert_eq!((stats.wait_profile.parks, stats.wait_profile.polls), (slot as u64, 0));
        assert_eq!((stats.wait_profile.max_park_ns, stats.wait_profile.max_poll_ns), (1_000_000, 0));
        assert_eq!((stats.grid.sent, stats.grid.holds), (slot as u64, holds as u64));
        assert_eq!(stats.timing.waits, holds as u64);
        assert_eq!((stats.grid.all.skipped, stats.grid.all.late_outputs), (0, 0));
        assert_eq!((stats.grid.due_late, stats.grid.late_cycles), (0, 0));
        assert!(stats.grid.first_overrun.is_none());
    } else {
        assert_eq!(output, format!(
            "M1_ABORT v=1 period_ns=1000000 sent={slot} holds={holds} skipped=0 late=0 due_late=0 cycle_late=0 wake_ns=0 work_ns=0 response_ns=0 finish_ns=0\n"
        ));
    }
    let mut records = Vec::new();
    for (index, entry) in ring.writes.iter().enumerate() {
        let rec = M1TelemetryRecord::from_bytes(&entry.data).unwrap();
        let (cmd, cmd_id) = &decisions[index];
        let plant = PlantState::from_bytes(&state.writes[index + 1].data).unwrap();
        let tick = index as u64;
        assert_eq!((rec.tick, cmd.tick, plant.tick), (tick, tick, tick + 1));
        assert_eq!((entry.trace_id, *cmd_id), (rec.trace_id, rec.trace_id));
        assert_eq!(rec.publish_ns, entry.stamp);
        assert_eq!(rec.publish_ns, rec.wakeup_ns);
        assert_eq!(rec.jitter_ns, 0);
        let fallback = (8..12).contains(&tick);
        assert_eq!(cmd.stale_fallback, u8::from(fallback));
        if fallback {
            assert_eq!(cmd.applied_vel_mm_s, 0);
            assert_eq!(rec.flags, TELEM_FLAG_STALE_FALLBACK);
        } else {
            assert_eq!(rec.trace_id, tick);
            assert_eq!(rec.flags, if (4..8).contains(&tick) { TELEM_FLAG_VETOED } else { 0 });
        }
        records.push(rec);
    }
    Outcome { result, records, attempts }
}

fn export(records: &[M1TelemetryRecord], stats: Option<&LoopStats>) -> String {
    let mut data = Vec::new();
    let mut writer = trace::Export::begin(|line: &[u8]| {
        data.extend_from_slice(line);
        true
    }, trace::SCRIPTED, BASE + RT_PERIOD_NS, TICK_DONE).unwrap();
    let mut prev = BASE;
    for rec in records {
        let due = rec.wakeup_ns - rec.jitter_ns;
        assert!(due > prev);
        let waits = (due - prev) / RT_PERIOD_NS - 1;
        if let Some(stats) = stats {
            assert_eq!(u64::from(stats.waits_by_tick[rec.tick as usize]), waits);
        }
        writer.tick(due, rec.wakeup_ns, rec.publish_ns, waits, u64::from(rec.flags)).unwrap();
        prev = due;
    }
    let complete = writer.finish(stats.map_or_else(Totals::default, |s| s.timing));
    assert_eq!(complete.is_some(), stats.is_some());
    String::from_utf8(data).unwrap()
}

fn complete(at: u64, delay: u32) -> String {
    let Outcome { result, records, attempts } = exercise(at, delay);
    let stats = result.unwrap();
    assert_eq!(records.len(), 16);
    assert_eq!((stats.first_due_ns, stats.ticks), (BASE + 1_000_000, 16));
    assert_eq!(stats.last_finish_ns, BASE + stats.grid.sent * RT_PERIOD_NS);
    assert_eq!((stats.misses, stats.vetoes, stats.stale_fallbacks, stats.torn), (0, 4, 4, 0));
    assert_eq!(
        (stats.min_jitter_ns, stats.p50_jitter_ns, stats.p99_jitter_ns, stats.max_jitter_ns),
        (0, 0, 0, 0)
    );
    // 100 ms inclusive freshness of the last target, then four windows
    // of four stale reads. Exactly three waits precede each safe hold.
    assert_eq!(&stats.waits_by_tick[8..12], &[103, 3, 3, 3]);
    assert_eq!(attempts[at as usize], delay + 1);
    assert_eq!(stats.waits_by_tick[at as usize], delay);
    let data = export(&records, Some(&stats));
    let mut lines = data.as_bytes().split_inclusive(|&b| b == b'\n');
    let header = analysis::fields(lines.next().unwrap(), b"edge1 start ").unwrap();
    let mut state = analysis::Replay::start(header).unwrap();
    for _ in 0..16 {
        let row = analysis::fields(lines.next().unwrap(), b"edge1 tick ").unwrap();
        state.push(row).unwrap();
    }
    let end = analysis::fields(lines.next().unwrap(), b"edge1 end ").unwrap();
    let report = state.finish(end).unwrap();
    assert!(lines.next().is_none());
    assert_eq!(report.totals, stats.timing);
    assert_eq!(report.totals.waits, 112 + u64::from(delay));
    assert_eq!(report.slots(), 128 + u64::from(delay));
    assert_eq!((report.stale, report.vetoes), (4, 4));
    assert_eq!((report.totals.skipped, report.totals.late_outputs), (0, 0));
    println!("EDGE_CONTROLLER tick={at} absent={delay} published=16 waits={} complete=yes",
             report.totals.waits);
    data
}

fn timeout(at: u64, delay: u32, published: usize) -> String {
    let Outcome { result, records, attempts } = exercise(at, delay);
    assert!(matches!(result, Err(7)));
    assert_eq!(records.len(), published);
    assert_eq!(attempts[published], 4001);
    assert!(attempts[published + 1..].iter().all(|&n| n == 0));
    // Diagnostic reconstruction of the prefix only. The actual standalone
    // caller returns early on this error and never invokes the exporter.
    let prefix = export(&records, None);
    assert!(!prefix.contains("edge1 end"));
    assert_eq!(prefix.lines().count(), published + 1);
    println!("EDGE_CONTROLLER tick={at} published={published} stopped_at={published} \
              unanswered=4001 error=7 complete=no");
    prefix
}

#[path = "edge_observer.rs"]
mod observations;

#[test]
fn independent_observer_spans_four_seconds() {
    observations::paced_timeout();
}

mod boundary {
    use super::*;

    #[test]
    fn normal_phases_and_recovery() {
        complete(2, 0);
    }

    #[test]
    fn disk_stop_keeps_the_grid_without_replaying_decisions() {
        for delay in [0, 871, 872, 873] {
            let run = exercise_mode(2, delay, None, true);
            let stats = run.result.unwrap();
            assert_eq!(run.records.len(), 16);
            assert_eq!((stats.ticks, stats.vetoes, stats.stale_fallbacks), (16, 4, 4));
            assert_eq!(stats.grid.sent, (128 + u64::from(delay)).max(1_000));
            assert_eq!(stats.stop_holds, 872u64.saturating_sub(u64::from(delay)));
        }
        let timed_out = exercise_mode(0, u32::MAX, None, true);
        assert!(matches!(timed_out.result, Err(7)));
        assert!(timed_out.records.is_empty());
    }

    #[test]
    fn last_permitted_reply_completes_with_waits() {
        let full = complete(2, 4000);
        println!("EDGE_COMPLETE_BEGIN\n{full}EDGE_COMPLETE_END");
    }

    #[test]
    fn one_more_unanswered_release_has_no_complete_trace() {
        let prefix = timeout(2, 4001, 2);
        println!("EDGE_PREFIX_BEGIN\n{prefix}EDGE_PREFIX_END");
    }

    #[test]
    fn no_initial_advice_cannot_create_outputs() {
        // All 4,001 releases are neutral holds, with zero plant decisions.
        timeout(0, u32::MAX, 0);
    }

    #[test]
    fn permanent_loss_in_stall_phase_reaches_only_four_holds() {
        timeout(8, u32::MAX, 12);
    }

    #[test]
    fn loss_on_last_tick_cannot_certify_a_partial_run() {
        timeout(15, u32::MAX, 15);
    }

    #[test]
    fn late_recovery_after_stale_window_preserves_earlier_records() {
        complete(12, 3999);
    }
}
