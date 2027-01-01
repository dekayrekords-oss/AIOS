#![no_std]
#![no_main]

//! Milestone 1 Hard-RT Control Loop + 1D CBF Safety Supervisor (`user/m1_rt_ctrl`).
//!
//! Runs a periodic 1D plant + closed-form Control Barrier Function (CBF) safety
//! supervisor with zero heap allocations and zero IPC calls inside the RT loop:
//! - Reads `ai/advisor/target` (`Kind::Latest`, `max_age_ns = 100_000_000`) lock-free.
//! - On `Sample::Fresh`, computes nominal tracking velocity `v_cmd` and clamps it
//!   with the closed-form 1D barrier `v_safe = min(v_cmd, alpha * (d_obs - d_min))`.
//! - Exercises stale advice in a scripted phase of the 16-step fixture.
//!   The short fixture cannot establish sustained timing or hardware safety.
//! - Publishes `PlantState` (`robot/plant/state`, Kind 1), `ControlCmd`
//!   (`robot/ctrl/cmd`, Kind 1), and `M1TelemetryRecord`
//!   (`robot/ctrl/telemetry`, Kind 2 16-slot ring).
//! - Prints parseable exit statistics (`misses`, `min_jitter_ns`, `p50_jitter_ns`,
//!   `p99_jitter_ns`, `max_jitter_ns`, `vetoes`, `stale_fallbacks`, `torn`).
//! - Between scenario decisions, publish a zero-velocity hold every release.
//!   The simulation's 16-step trace and the command-grid counts are distinct.
//! - The opt-in trace mode exports only scripted telemetry after the timed loop.

use aios_bus::m1::{
    apply_cbf_supervisor, step_plant_1d, topic_config, AdvisorTarget, ControlCmd,
    M1TelemetryRecord, PlantState, ADVISOR_MAX_AGE_NS, ADVISOR_SCHEMA_ID, CONTROL_CMD_SCHEMA_ID,
    DEFAULT_CBF_ALPHA_PER_S, DEFAULT_CBF_D_MIN_MM, DEFAULT_DEADLINE_NS, DEFAULT_OBSTACLE_POS_MM,
    PLANT_STATE_SCHEMA_ID, SCHEMA_VERSION, TELEMETRY_SCHEMA_ID, TELEM_FLAG_DEADLINE_MISS,
    TELEM_FLAG_STALE_FALLBACK, TELEM_FLAG_VETOED, TOPIC_ADVISOR_TARGET, TOPIC_CONTROL_CMD,
    TOPIC_PLANT_STATE, TOPIC_TELEMETRY,
};
use aios_bus::schema::SchemaExpectation;
use aios_bus::sys::{self, clock_ns, Mapping};
use aios_bus::{
    Kind, LatestPublisher, LatestSample as Sample, LatestSubscriber, Region, RingPublisher,
    RingRead, RingSubscriber, TailRegion, HEADER_PAGE,
};
use m1_infer::{
    MAX_VEL_TRACK_MM_S, MAX_VEL_UNSAFE_MM_S, OVERSHOOT_MM, PHASE_NORMAL, PHASE_UNSAFE, TICK_DONE,
    TICK_NORMAL_END, TICK_STALL_END, TICK_UNSAFE_END,
};
use userlib::{out, sleep_ticks, write, SHM_PROT_READ, SHM_PROT_RW};

mod timing;
mod trace;
use timing::{wait_release, Grid, Totals, PERIOD_NS as RT_PERIOD_NS};
const PLANT_DT_MS: i64 = 2;
const STALL_HOLD_CYCLES_PER_TICK: u32 = 4;
const MAX_WAIT_CYCLES_PER_TICK: u32 = 4_000;
const DISK_MIN_COMMANDS: u64 = 1_000;

const _: () = {
    assert!(TELEM_FLAG_VETOED as u64 == trace::VETO);
    assert!(TELEM_FLAG_STALE_FALLBACK as u64 == trace::STALE);
    assert!(TELEM_FLAG_DEADLINE_MISS as u64 == trace::WORK_MISS);
    assert!(DEFAULT_DEADLINE_NS == trace::WORK_LIMIT_NS);
};

/// Post-loop serial quiet window only. There is no reason to spin here.
fn wait_until(target_ns: u64) -> u64 {
    loop {
        let now = clock_ns();
        if now >= target_ns {
            return now;
        }
        sleep_ticks(1);
    }
}

unsafe fn arg_str<'a>(argv: *const *const u8, idx: usize) -> &'a str {
    let p = *argv.add(idx);
    if p.is_null() {
        return "";
    }
    let mut len = 0usize;
    while len < 128 && *p.add(len) != 0 {
        len += 1;
    }
    let bytes = core::slice::from_raw_parts(p, len);
    core::str::from_utf8(bytes).unwrap_or("")
}

fn parse_u64(s: &str) -> Option<u64> {
    if s.is_empty() {
        return None;
    }
    let mut v = 0u64;
    for &b in s.as_bytes() {
        if !b.is_ascii_digit() {
            return None;
        }
        v = v.saturating_mul(10).saturating_add((b - b'0') as u64);
    }
    Some(v)
}

#[derive(Clone, Copy)]
struct LoopStats {
    grid: Grid,
    wait_profile: timing::WaitProfile,
    timing: Totals,
    first_due_ns: u64,
    last_finish_ns: u64,
    last_decision_ns: u64,
    stop_holds: u64,
    waits_by_tick: [u32; TICK_DONE as usize],
    ticks: u64,
    misses: u64,
    vetoes: u64,
    stale_fallbacks: u64,
    torn: u64,
    min_jitter_ns: u64,
    p50_jitter_ns: u64,
    p99_jitter_ns: u64,
    max_jitter_ns: u64,
}

fn summarize_jitter(samples: &mut [u64; TICK_DONE as usize]) -> (u64, u64, u64, u64) {
    // In-place insertion sort over 16 stack elements (zero heap allocation).
    let n = samples.len();
    for i in 1..n {
        let key = samples[i];
        let mut j = i;
        while j > 0 && samples[j - 1] > key {
            samples[j] = samples[j - 1];
            j -= 1;
        }
        samples[j] = key;
    }
    let min = samples[0];
    let p50 = samples[n / 2];
    let p99 = samples[n - 1];
    let max = samples[n - 1];
    (min, p50, p99, max)
}

fn push_bytes(buf: &mut [u8], pos: &mut usize, bytes: &[u8]) {
    let rem = buf.len().saturating_sub(*pos);
    let take = bytes.len().min(rem);
    buf[*pos..*pos + take].copy_from_slice(&bytes[..take]);
    *pos += take;
}

fn push_u64(buf: &mut [u8], pos: &mut usize, mut val: u64) {
    if val == 0 {
        push_bytes(buf, pos, b"0");
        return;
    }
    let mut digits = [0u8; 20];
    let mut i = 20usize;
    while val > 0 {
        i -= 1;
        digits[i] = b'0' + (val % 10) as u8;
        val /= 10;
    }
    push_bytes(buf, pos, &digits[i..]);
}

struct ActiveGrid {
    measured: Grid,
    complete: bool,
}

impl Drop for ActiveGrid {
    fn drop(&mut self) {
        if !self.complete {
            // On a returned error retain prior completed slots, explicitly
            // labelled partial. Do not replace the original error status.
            let _ = trace::print_grid(&self.measured, false, |b| write(1, b) == b.len() as i64);
        }
    }
}

fn print_stats(stats: &LoopStats) -> bool {
    if !trace::print_grid(&stats.grid, true, |bytes| write(1, bytes) == bytes.len() as i64) {
        return false;
    }
    // Format into a single stack buffer and emit in one `SYS_WRITE` call so the
    // stat line is atomic under the kernel serial lock on SMP runs.
    let mut buf = [0u8; 256];
    let mut pos = 0usize;
    push_bytes(&mut buf, &mut pos, b"M1_WAIT parks=");
    push_u64(&mut buf, &mut pos, stats.wait_profile.parks);
    push_bytes(&mut buf, &mut pos, b" polls=");
    push_u64(&mut buf, &mut pos, stats.wait_profile.polls);
    push_bytes(&mut buf, &mut pos, b" max_park_ns=");
    push_u64(&mut buf, &mut pos, stats.wait_profile.max_park_ns);
    push_bytes(&mut buf, &mut pos, b" max_poll_ns=");
    push_u64(&mut buf, &mut pos, stats.wait_profile.max_poll_ns);
    push_bytes(&mut buf, &mut pos, b"\n");
    if write(1, &buf[..pos]) != pos as i64 {
        return false;
    }
    pos = 0;
    if stats.stop_holds != 0 {
        push_bytes(&mut buf, &mut pos, b"M1_STOP decision_end_ns=");
        push_u64(&mut buf, &mut pos, stats.last_decision_ns);
        push_bytes(&mut buf, &mut pos, b" holds=");
        push_u64(&mut buf, &mut pos, stats.stop_holds);
        push_bytes(&mut buf, &mut pos, b"\n");
        if write(1, &buf[..pos]) != pos as i64 {
            return false;
        }
        pos = 0;
    }
    push_bytes(&mut buf, &mut pos, b"M1_SPAN first_ns=");
    push_u64(&mut buf, &mut pos, stats.first_due_ns);
    push_bytes(&mut buf, &mut pos, b" end_ns=");
    push_u64(&mut buf, &mut pos, stats.last_finish_ns);
    push_bytes(&mut buf, &mut pos, b"\n");
    if write(1, &buf[..pos]) != pos as i64 {
        return false;
    }
    pos = 0;
    push_bytes(&mut buf, &mut pos, b"m1: rt_ctrl ticks=");
    push_u64(&mut buf, &mut pos, stats.ticks);
    push_bytes(&mut buf, &mut pos, b" min_jitter_ns=");
    push_u64(&mut buf, &mut pos, stats.min_jitter_ns);
    push_bytes(&mut buf, &mut pos, b" p50_jitter_ns=");
    push_u64(&mut buf, &mut pos, stats.p50_jitter_ns);
    push_bytes(&mut buf, &mut pos, b" p99_jitter_ns=");
    push_u64(&mut buf, &mut pos, stats.p99_jitter_ns);
    push_bytes(&mut buf, &mut pos, b" max_jitter_ns=");
    push_u64(&mut buf, &mut pos, stats.max_jitter_ns);
    push_bytes(&mut buf, &mut pos, b" misses=");
    push_u64(&mut buf, &mut pos, stats.misses);
    push_bytes(&mut buf, &mut pos, b" vetoes=");
    push_u64(&mut buf, &mut pos, stats.vetoes);
    push_bytes(&mut buf, &mut pos, b" stale_fallbacks=");
    push_u64(&mut buf, &mut pos, stats.stale_fallbacks);
    push_bytes(&mut buf, &mut pos, b" torn=");
    push_u64(&mut buf, &mut pos, stats.torn);
    push_bytes(&mut buf, &mut pos, b" v=2 period_ns=");
    push_u64(&mut buf, &mut pos, RT_PERIOD_NS);
    push_bytes(&mut buf, &mut pos, b" waits=");
    push_u64(&mut buf, &mut pos, stats.timing.waits);
    push_bytes(&mut buf, &mut pos, b" skipped=");
    push_u64(&mut buf, &mut pos, stats.timing.skipped);
    push_bytes(&mut buf, &mut pos, b" late=");
    push_u64(&mut buf, &mut pos, stats.timing.late_outputs);
    push_bytes(&mut buf, &mut pos, b" response_ns=");
    push_u64(&mut buf, &mut pos, stats.timing.max_response_ns);
    // A truncated serial record must never look like a complete summary.
    if pos == buf.len() {
        return false;
    }
    buf[pos] = b'\n';
    write(1, &buf[..=pos]) == (pos + 1) as i64
}

#[inline(never)]
fn publish_plant(publisher: &mut LatestPublisher, plant: &PlantState) -> Result<(), isize> {
    let mut raw = [0u8; PlantState::BYTES];
    plant.to_bytes(&mut raw).map_err(|_| 6isize)?;
    publisher
        .publish(&raw, clock_ns(), plant.tick)
        .map_err(|_| 5isize)?;
    Ok(())
}

#[inline(never)]
fn publish_cmd(
    publisher: &mut LatestPublisher,
    cmd: &ControlCmd,
    stamp_ns: u64,
    trace_id: u64,
) -> Result<(), isize> {
    let mut raw = [0u8; ControlCmd::BYTES];
    cmd.to_bytes(&mut raw).map_err(|_| 6isize)?;
    publisher
        .publish(&raw, stamp_ns, trace_id)
        .map_err(|_| 5isize)?;
    Ok(())
}

#[inline(never)]
fn publish_telemetry(publisher: &mut RingPublisher, rec: &M1TelemetryRecord) -> Result<(), isize> {
    let mut raw = [0u8; M1TelemetryRecord::BYTES];
    rec.to_bytes(&mut raw).map_err(|_| 6isize)?;
    publisher
        .publish(&raw, rec.publish_ns, rec.trace_id)
        .map_err(|_| 5isize)?;
    Ok(())
}

// Shared by setup and armed operation so the supervised path, codecs and
// transport are exercised on scratch data before the first deadline.
#[inline(never)]
fn read_advice(
    advisor: &LatestSubscriber, now: u64, bytes: &mut [u8; AdvisorTarget::BYTES],
) -> Result<Sample, isize> {
    advisor.latest(now, bytes).map_err(|_| 8isize)
}

#[inline(never)]
fn decode_target(bytes: &[u8; AdvisorTarget::BYTES]) -> Result<AdvisorTarget, isize> {
    AdvisorTarget::from_bytes(bytes).map_err(|_| 6isize)
}

#[inline(never)]
fn step_and_publish(
    output: &mut LatestPublisher, plant: &PlantState, speed: i64, tick: u64,
) -> Result<PlantState, isize> {
    let next = step_plant_1d(plant, speed, PLANT_DT_MS, DEFAULT_OBSTACLE_POS_MM, tick);
    publish_plant(output, &next)?;
    Ok(next)
}

fn attach_or_init_latest(
    map: &Mapping,
    topic: &str,
    expected_schema_id: u64,
) -> Result<LatestPublisher, isize> {
    let region = unsafe {
        match Region::attach(map.base(), map.mapped_len(), Kind::Latest) {
            Ok(r) => r,
            Err(_) => {
                let cfg = topic_config(topic).ok_or(3isize)?;
                Region::init(map.base(), map.mapped_len(), cfg).map_err(|_| 3isize)?
            }
        }
    };
    let layout = region.layout();
    if layout.schema_id != expected_schema_id || layout.schema_version != SCHEMA_VERSION {
        return Err(4);
    }
    unsafe { LatestPublisher::new(region).map_err(|_| 4isize) }
}

fn attach_or_init_ring(data_map: &Mapping, tail_map: &Mapping) -> Result<RingPublisher, isize> {
    let data = unsafe {
        match Region::attach(data_map.base(), data_map.mapped_len(), Kind::Ring) {
            Ok(r) => r,
            Err(_) => {
                let cfg = topic_config(TOPIC_TELEMETRY).ok_or(3isize)?;
                Region::init(data_map.base(), data_map.mapped_len(), cfg).map_err(|_| 3isize)?
            }
        }
    };
    let layout = data.layout();
    if layout.schema_id != TELEMETRY_SCHEMA_ID || layout.schema_version != SCHEMA_VERSION {
        return Err(4);
    }
    let tail =
        unsafe { TailRegion::attach(tail_map.base(), tail_map.mapped_len()).map_err(|_| 4isize)? };
    unsafe { RingPublisher::new(data, tail).map_err(|_| 4isize) }
}

#[inline(never)]
fn scripted_feed(
    advisor_pub: &mut LatestPublisher, tick: u64, plant: &PlantState, now_ns: u64,
) -> Result<(), isize> {
    let (target, stamp_ns) = if tick < TICK_NORMAL_END || tick >= TICK_STALL_END {
        (
            AdvisorTarget {
                inference_seq: tick,
                target_pos_mm: plant.pos_mm.saturating_add(8),
                max_vel_mm_s: MAX_VEL_TRACK_MM_S,
                confidence_bp: 9_000,
                phase_flags: PHASE_NORMAL,
            },
            now_ns,
        )
    } else if tick < TICK_UNSAFE_END {
        (
            AdvisorTarget {
                inference_seq: tick,
                target_pos_mm: plant.pos_mm.saturating_add(OVERSHOOT_MM),
                max_vel_mm_s: MAX_VEL_UNSAFE_MM_S,
                confidence_bp: 1_000,
                phase_flags: PHASE_UNSAFE,
            },
            now_ns,
        )
    } else {
        // Stall window: publish a sample stamped past max_age_ns so
        // `LatestSubscriber::latest` reports `Sample::Stale`.
        (
            AdvisorTarget {
                inference_seq: TICK_UNSAFE_END - 1,
                target_pos_mm: plant.pos_mm.saturating_add(OVERSHOOT_MM),
                max_vel_mm_s: MAX_VEL_UNSAFE_MM_S,
                confidence_bp: 1_000,
                phase_flags: PHASE_UNSAFE,
            },
            now_ns.saturating_sub(ADVISOR_MAX_AGE_NS + 1_000_000),
        )
    };
    let mut raw = [0u8; AdvisorTarget::BYTES];
    target.to_bytes(&mut raw).map_err(|_| 6isize)?;
    advisor_pub
        .publish(&raw, stamp_ns, tick)
        .map_err(|_| 5isize)?;
    Ok(())
}

fn scratch_topic(topic: &str) -> Result<Mapping, isize> {
    let cfg = topic_config(topic).ok_or(3isize)?;
    let size = cfg.required_bytes().map_err(|_| 3isize)?;
    Mapping::create(size.div_ceil(HEADER_PAGE) as u64, SHM_PROT_RW).map_err(|_| 3isize)
}

/// Check command, supervision, simulated state and telemetry before arming.
/// These new mappings are private and dropped here. No live plant, command
/// or telemetry topic is attached, reset, or consumed by this check.
fn verify_private_bus() -> Result<u64, isize> {
    let start = clock_ns();
    {
        let cm = scratch_topic(TOPIC_CONTROL_CMD)?;
        let dm = scratch_topic(TOPIC_TELEMETRY)?;
        let pm = scratch_topic(TOPIC_PLANT_STATE)?;
        let am = scratch_topic(TOPIC_ADVISOR_TARGET)?;
        let tm = Mapping::create(1, SHM_PROT_RW).map_err(|_| 3isize)?;
        let mut tx = attach_or_init_latest(&cm, TOPIC_CONTROL_CMD, CONTROL_CMD_SCHEMA_ID)?;
        // SAFETY: tx points to cm, which outlives tx and rx in this scope.
        let rx = unsafe { LatestSubscriber::new(*tx.region()) }.map_err(|_| 4isize)?;
        let mut ring = attach_or_init_ring(&dm, &tm)?;
        let idle = ControlCmd {
            tick: 0,
            applied_vel_mm_s: 0,
            vetoed: 0,
            stale_fallback: 1,
            _pad: [0; 6],
            loop_jitter_ns: 0,
        };
        let stamp = clock_ns();
        publish_cmd(&mut tx, &idle, stamp, 0)?;
        let published = clock_ns();
        let mut bytes = [0; ControlCmd::BYTES];
        let sample = rx.latest(published, &mut bytes).map_err(|_| 8isize)?;
        if !matches!(sample, Sample::Fresh(i) if i.seq == 1 && i.stamp_ns == stamp
            && i.trace_id == 0 && i.len == bytes.len())
            || ControlCmd::from_bytes(&bytes).map_err(|_| 6isize)? != idle
        {
            return Err(18);
        }
        publish_telemetry(&mut ring, &M1TelemetryRecord {
            tick: 0,
            wakeup_ns: stamp,
            publish_ns: published,
            jitter_ns: 0,
            trace_id: 0,
            flags: TELEM_FLAG_STALE_FALLBACK,
            _pad: 0,
        })?;
        aios_bus::m1::audit_retained_telemetry(&mut ring, 1).map_err(|_| 18isize)?;

        // Unpaced power-on interlock check. Demand a real veto of a positive
        // request at the barrier. The simulated body must remain stationary.
        let mut plant_tx = attach_or_init_latest(&pm, TOPIC_PLANT_STATE, PLANT_STATE_SCHEMA_ID)?;
        let mut advisor = attach_or_init_latest(&am, TOPIC_ADVISOR_TARGET, ADVISOR_SCHEMA_ID)?;
        // SAFETY: am remains live for both endpoints; only advisor writes it.
        let reader = unsafe { LatestSubscriber::new(*advisor.region()) }.map_err(|_| 4isize)?;
        let state = PlantState {
            tick: 0, pos_mm: DEFAULT_OBSTACLE_POS_MM - DEFAULT_CBF_D_MIN_MM,
            vel_mm_s: 0, obs_dist_mm: DEFAULT_CBF_D_MIN_MM,
        };
        publish_plant(&mut plant_tx, &state)?;
        let now = clock_ns();
        scripted_feed(&mut advisor, 0, &state, now)?;
        let mut raw = [0u8; AdvisorTarget::BYTES];
        if !matches!(read_advice(&reader, clock_ns(), &mut raw)?, Sample::Fresh(i)
            if i.len == raw.len() && i.seq == 1 && i.stamp_ns == now)
        {
            return Err(18);
        }
        let target = decode_target(&raw)?;
        let (speed, veto) = apply_cbf_supervisor(
            &state, &target, DEFAULT_CBF_D_MIN_MM, DEFAULT_CBF_ALPHA_PER_S,
        );
        if speed != 0 || !veto || target.inference_seq != 0 {
            return Err(18);
        }
        let stopped = ControlCmd { applied_vel_mm_s: speed, vetoed: 1, stale_fallback: 0, ..idle };
        publish_cmd(&mut tx, &stopped, clock_ns(), 0)?;
        let next = step_and_publish(&mut plant_tx, &state, speed, 1)?;
        if next.pos_mm != state.pos_mm || next.vel_mm_s != 0 || next.tick != 1
            || !matches!(rx.latest(clock_ns(), &mut bytes).map_err(|_| 8isize)?,
                Sample::Fresh(i) if i.seq == 2 && i.len == bytes.len())
            || ControlCmd::from_bytes(&bytes).map_err(|_| 6isize)? != stopped
        {
            return Err(18);
        }
    }
    clock_ns().checked_sub(start).ok_or(17)
}

/// Core periodic RT control loop shared by standalone and coexist modes.
///
/// Zero heap allocations and zero IPC calls occur inside this function.
fn run_rt_loop<F>(
    plant_pub: &mut LatestPublisher,
    advisor_sub: &LatestSubscriber,
    cmd_pub: &mut LatestPublisher,
    telem_pub: &mut RingPublisher,
    disk: bool,
    mut feed_standalone: F,
) -> Result<LoopStats, isize>
where
    F: FnMut(u64, &PlantState, u64) -> Result<(), isize>,
{
    let mut plant = PlantState {
        tick: 0,
        pos_mm: 0,
        vel_mm_s: 0,
        obs_dist_mm: DEFAULT_OBSTACLE_POS_MM,
    };
    publish_plant(plant_pub, &plant)?;

    let mut jitter_samples = [0u64; TICK_DONE as usize];
    let mut misses = 0u64;
    let mut vetoes = 0u64;
    let mut stale_fallbacks = 0u64;
    let torn = 0u64;

    let mut plant_tick = 0u64;
    let mut wait_cycles = 0u32;
    let mut stale_cycles = 0u32;
    let mut advisor_buf = [0u8; AdvisorTarget::BYTES];
    let mut next_target_ns = clock_ns().checked_add(RT_PERIOD_NS).ok_or(17isize)?;
    let first_due_ns = next_target_ns;
    let mut last_finish_ns = 0;
    let mut last_decision_ns = 0;
    let mut stop_holds = 0;
    let mut waits_by_tick = [0u32; TICK_DONE as usize];
    let mut timing = Totals::default();
    let mut wait_profile = timing::WaitProfile::default();
    let mut active = ActiveGrid { measured: Grid::default(), complete: false };
    let grid = &mut active.measured;

    while plant_tick < TICK_DONE || (disk && grid.sent < DISK_MIN_COMMANDS) {
        let release = wait_release(
            next_target_ns,
            &mut wait_profile,
            clock_ns,
            || sleep_ticks(1),
            core::hint::spin_loop,
        )
        .ok_or(17isize)?;
        let wakeup_ns = release.wake_ns;
        next_target_ns = release.next_ns;
        if plant_tick == TICK_DONE {
            // The scripted plant has stopped. Maintain the same real output
            // cadence through disk load/inference. Never invent more advice,
            // plant steps or telemetry decisions, or extend a motion command.
            let stop = ControlCmd {
                tick: TICK_DONE,
                applied_vel_mm_s: 0,
                vetoed: 0,
                stale_fallback: 1,
                _pad: [0; 6],
                loop_jitter_ns: release.wake_lateness_ns(),
            };
            publish_cmd(cmd_pub, &stop, clock_ns(), 0)?;
            let publish_ns = clock_ns();
            timing.record(release, None).ok_or(17isize)?;
            last_finish_ns = clock_ns();
            grid.finish_slot(release, publish_ns, last_finish_ns, TICK_DONE, true)
                .ok_or(17isize)?;
            stop_holds += 1;
            continue;
        }
        feed_standalone(plant_tick, &plant, wakeup_ns)?;

        let sample = read_advice(advisor_sub, wakeup_ns, &mut advisor_buf)?;

        let advisor_trace = sample.info().map_or(0, |info| info.trace_id);
        let in_stall_window = plant_tick >= TICK_UNSAFE_END && plant_tick < TICK_STALL_END;
        let commit_decision: Option<(i64, bool, bool, u64)> = if in_stall_window {
            match sample {
                Sample::Stale { info, .. } => {
                    stale_cycles = stale_cycles.saturating_add(1);
                    if stale_cycles >= STALL_HOLD_CYCLES_PER_TICK {
                        Some((0, false, true, info.trace_id))
                    } else {
                        wait_cycles = wait_cycles.saturating_add(1);
                        None
                    }
                }
                _ => {
                    wait_cycles = wait_cycles.saturating_add(1);
                    None
                }
            }
        } else {
            match sample {
                Sample::Fresh(info) => {
                    let target = decode_target(&advisor_buf)?;
                    if target.inference_seq == plant_tick {
                        let (v_safe, vetoed) = apply_cbf_supervisor(
                            &plant,
                            &target,
                            DEFAULT_CBF_D_MIN_MM,
                            DEFAULT_CBF_ALPHA_PER_S,
                        );
                        Some((v_safe, vetoed, false, info.trace_id))
                    } else {
                        wait_cycles = wait_cycles.saturating_add(1);
                        None
                    }
                }
                _ => {
                    wait_cycles = wait_cycles.saturating_add(1);
                    None
                }
            }
        };

        // A missing or unmatched advisor reply cannot leave the previous
        // motion command active. The fixture advances only on a decision.
        // Zero is within the nonnegative CBF speed limit, even at d_min.
        let hold = commit_decision.is_none();
        let (v_safe, vetoed, stale_fallback, trace_id) =
            commit_decision.unwrap_or((0, false, true, advisor_trace));
        let jitter_ns = release.wake_lateness_ns();
        let cmd = ControlCmd {
            tick: plant_tick,
            applied_vel_mm_s: v_safe,
            vetoed: u8::from(vetoed),
            stale_fallback: u8::from(stale_fallback),
            _pad: [0u8; 6],
            loop_jitter_ns: jitter_ns,
        };
        // Publish the command before computing the next simulated state.
        // Measure completion after the actual bus write and wake syscall.
        publish_cmd(cmd_pub, &cmd, clock_ns(), trace_id)?;
        let publish_ns = clock_ns();
        if hold {
            timing.record(release, None).ok_or(17isize)?;
            grid.finish_slot(release, publish_ns, clock_ns(), plant_tick, true)
                .ok_or(17isize)?;
            if wait_cycles > MAX_WAIT_CYCLES_PER_TICK {
                return Err(7);
            }
            continue;
        }
        waits_by_tick[plant_tick as usize] = wait_cycles;
        wait_cycles = 0;
        stale_cycles = 0;

        let next_plant = step_and_publish(plant_pub, &plant, v_safe, plant_tick + 1)?;

        timing.record(release, Some(publish_ns)).ok_or(17isize)?;
        // Preserve the functional work-time limit. The hardware gate separately
        // requires one completed output per slot and bounded release lateness.
        let missed = publish_ns - wakeup_ns > DEFAULT_DEADLINE_NS;

        let mut flags = 0u32;
        if vetoed {
            flags |= TELEM_FLAG_VETOED;
            vetoes += 1;
        }
        if stale_fallback {
            flags |= TELEM_FLAG_STALE_FALLBACK;
            stale_fallbacks += 1;
        }
        if missed {
            flags |= TELEM_FLAG_DEADLINE_MISS;
            misses += 1;
        }

        let telem = M1TelemetryRecord {
            tick: plant_tick,
            wakeup_ns,
            publish_ns,
            jitter_ns,
            trace_id,
            flags,
            _pad: 0,
        };
        publish_telemetry(telem_pub, &telem)?;
        last_finish_ns = clock_ns();
        last_decision_ns = last_finish_ns;
        grid.finish_slot(release, publish_ns, last_finish_ns, plant_tick, false)
            .ok_or(17isize)?;

        jitter_samples[plant_tick as usize] = jitter_ns;
        plant = next_plant;
        plant_tick += 1;
    }

    if !grid.reconciles(first_due_ns, next_target_ns, plant_tick, timing) {
        return Err(17);
    }
    let (min_jitter_ns, p50_jitter_ns, p99_jitter_ns, max_jitter_ns) =
        summarize_jitter(&mut jitter_samples);
    active.complete = true;
    Ok(LoopStats {
        grid: *grid,
        wait_profile,
        timing,
        first_due_ns,
        last_finish_ns,
        last_decision_ns,
        stop_holds,
        waits_by_tick,
        ticks: TICK_DONE,
        misses,
        vetoes,
        stale_fallbacks,
        torn,
        min_jitter_ns,
        p50_jitter_ns,
        p99_jitter_ns,
        max_jitter_ns,
    })
}

/// Standalone self-test mode: creates all 4 M1 topics, feeds scripted
/// normal -> unsafe -> stale -> resume advisor inputs, verifies CBF clamping,
/// stale safe-hold, and all 16 Kind 2 telemetry ring records.
fn standalone_self(capture: bool) -> isize {
    let plant_cfg = match topic_config(TOPIC_PLANT_STATE) {
        Some(cfg) => cfg,
        None => return 3,
    };
    let advisor_cfg = match topic_config(TOPIC_ADVISOR_TARGET) {
        Some(cfg) => cfg,
        None => return 3,
    };
    let cmd_cfg = match topic_config(TOPIC_CONTROL_CMD) {
        Some(cfg) => cfg,
        None => return 3,
    };
    let telem_cfg = match topic_config(TOPIC_TELEMETRY) {
        Some(cfg) => cfg,
        None => return 3,
    };

    let plant_pages = match plant_cfg.required_bytes() {
        Ok(n) => n.div_ceil(HEADER_PAGE) as u64,
        Err(_) => return 3,
    };
    let advisor_pages = match advisor_cfg.required_bytes() {
        Ok(n) => n.div_ceil(HEADER_PAGE) as u64,
        Err(_) => return 3,
    };
    let cmd_pages = match cmd_cfg.required_bytes() {
        Ok(n) => n.div_ceil(HEADER_PAGE) as u64,
        Err(_) => return 3,
    };
    let telem_pages = match telem_cfg.required_bytes() {
        Ok(n) => n.div_ceil(HEADER_PAGE) as u64,
        Err(_) => return 3,
    };

    let plant_map = match Mapping::create(plant_pages, SHM_PROT_RW) {
        Ok(m) => m,
        Err(_) => return 3,
    };
    let advisor_map = match Mapping::create(advisor_pages, SHM_PROT_RW) {
        Ok(m) => m,
        Err(_) => return 3,
    };
    let cmd_map = match Mapping::create(cmd_pages, SHM_PROT_RW) {
        Ok(m) => m,
        Err(_) => return 3,
    };
    let telem_data_map = match Mapping::create(telem_pages, SHM_PROT_RW) {
        Ok(m) => m,
        Err(_) => return 3,
    };
    let telem_tail_map = match Mapping::create(1, SHM_PROT_RW) {
        Ok(m) => m,
        Err(_) => return 3,
    };

    let mut plant_pub =
        match attach_or_init_latest(&plant_map, TOPIC_PLANT_STATE, PLANT_STATE_SCHEMA_ID) {
            Ok(p) => p,
            Err(c) => return c,
        };
    let mut advisor_pub =
        match attach_or_init_latest(&advisor_map, TOPIC_ADVISOR_TARGET, ADVISOR_SCHEMA_ID) {
            Ok(p) => p,
            Err(c) => return c,
        };
    let advisor_region = unsafe {
        match Region::attach(advisor_map.base(), advisor_map.mapped_len(), Kind::Latest) {
            Ok(r) => r,
            Err(_) => return 4,
        }
    };
    let advisor_sub = unsafe {
        match LatestSubscriber::new(advisor_region) {
            Ok(s) => s,
            Err(_) => return 4,
        }
    };
    let mut cmd_pub =
        match attach_or_init_latest(&cmd_map, TOPIC_CONTROL_CMD, CONTROL_CMD_SCHEMA_ID) {
            Ok(p) => p,
            Err(c) => return c,
        };
    let mut telem_pub = match attach_or_init_ring(&telem_data_map, &telem_tail_map) {
        Ok(p) => p,
        Err(c) => return c,
    };

    let setup_ns = match verify_private_bus() {
        Ok(ns) => ns,
        Err(c) => return c,
    };
    if !capture {
        let mut msg = [0u8; 96];
        let mut len = 0;
        push_bytes(&mut msg, &mut len, b"M1_READY mode=standalone private_bus=ok setup_ns=");
        push_u64(&mut msg, &mut len, setup_ns);
        push_bytes(&mut msg, &mut len, b"\n");
        if write(1, &msg[..len]) != len as i64 {
            return 16;
        }
        out("m1: rt_ctrl mode=standalone\n");
    }
    let stats = match run_rt_loop(
        &mut plant_pub,
        &advisor_sub,
        &mut cmd_pub,
        &mut telem_pub,
        false,
        |tick, plant, now_ns| scripted_feed(&mut advisor_pub, tick, plant, now_ns),
    ) {
        Ok(s) => s,
        Err(c) => return c,
    };

    // Verify all 16 telemetry records from the Kind 2 ring.
    let failed = stats.misses != 0
        || stats.grid.peak_work_ns > DEFAULT_DEADLINE_NS
        || stats.vetoes != 4
        || stats.stale_fallbacks != 4
        || stats.torn != 0;
    if let Err(c) = verify_telemetry_ring(
        &telem_data_map,
        &telem_tail_map,
        capture.then_some(&stats),
    ) {
        return c;
    }
    if capture {
        // Keep the functional exit code even when a complete diagnostic
        // trace describes an overrun. A trace does not certify success.
        return if failed { 15 } else { 0 };
    }

    // Give `m1_ai_worker` a 10 ms quiet window after observing `plant.tick = 16`
    // to finish its 3-syscall `m1: ai_inferences=<N>\n` print before we emit our
    // single-syscall `m1: rt_ctrl ...` line.
    let _ = wait_until(clock_ns().saturating_add(10 * RT_PERIOD_NS));

    if !print_stats(&stats) {
        return 16;
    }
    if failed {
        return 15;
    }
    0
}

fn verify_telemetry_ring(
    telem_data_map: &Mapping,
    telem_tail_map: &Mapping,
    capture: Option<&LoopStats>,
) -> Result<(), isize> {
    let telem_data_region = unsafe {
        Region::attach(
            telem_data_map.base(),
            telem_data_map.mapped_len(),
            Kind::Ring,
        )
        .map_err(|_| 10isize)?
    };
    let telem_tail_region = unsafe {
        TailRegion::attach(telem_tail_map.base(), telem_tail_map.mapped_len())
            .map_err(|_| 10isize)?
    };
    let telem_sub =
        unsafe { RingSubscriber::new(telem_data_region, telem_tail_region).map_err(|_| 10isize)? };
    let mut raw_telem = [0u8; M1TelemetryRecord::BYTES];
    let mut export = match capture {
        Some(stats) => {
            let sink = |bytes: &[u8]| write(1, bytes) == bytes.len() as i64;
            let writer = trace::Export::begin(sink, trace::SCRIPTED, stats.first_due_ns, stats.ticks)
                .ok_or(16isize)?;
            Some((writer, stats))
        }
        None => None,
    };
    for expected_tick in 0..TICK_DONE {
        match telem_sub.read(&mut raw_telem) {
            Ok(RingRead::Sample(info)) => {
                if info.dropped != 0 {
                    return Err(11);
                }
                let rec = M1TelemetryRecord::from_bytes(&raw_telem).map_err(|_| 12isize)?;
                if rec.tick != expected_tick || rec.publish_ns < rec.wakeup_ns {
                    return Err(13);
                }
                if let Some((writer, stats)) = &mut export {
                    let due = rec.wakeup_ns.checked_sub(rec.jitter_ns).ok_or(13isize)?;
                    writer
                        .tick(
                            due,
                            rec.wakeup_ns,
                            rec.publish_ns,
                            u64::from(stats.waits_by_tick[expected_tick as usize]),
                            u64::from(rec.flags),
                        )
                        .ok_or(16isize)?;
                }
            }
            _ => return Err(14),
        }
    }
    if let Some((writer, stats)) = export {
        writer.finish(stats.timing).ok_or(16isize)?;
    }
    Ok(())
}

/// Initialise granted M1 topic regions before spawning `m1_ai_worker` and `m1_rt_ctrl`:
/// `init <plant_rw> <advisor_rw> [<cmd_rw> [<telem_data_rw> <telem_tail_rw>]]`
///
/// Important: only initialises `Region` / `TailRegion` headers (`State::Ready`)
/// without constructing `LatestPublisher` / `RingPublisher`, whose `Drop` impls
/// would transition the regions to `State::Closed`.
fn init_granted(argc: isize, argv: *const *const u8) -> isize {
    if argc < 4 {
        return 2;
    }
    let plant_h = match parse_u64(unsafe { arg_str(argv, 2) }) {
        Some(h) => h,
        None => return 2,
    };
    let advisor_h = match parse_u64(unsafe { arg_str(argv, 3) }) {
        Some(h) => h,
        None => return 2,
    };
    let plant_cfg = match topic_config(TOPIC_PLANT_STATE) {
        Some(c) => c,
        None => return 3,
    };
    let advisor_cfg = match topic_config(TOPIC_ADVISOR_TARGET) {
        Some(c) => c,
        None => return 3,
    };
    let plant_map = match Mapping::map(plant_h, SHM_PROT_RW) {
        Ok(m) => m,
        Err(_) => return 3,
    };
    if unsafe { Region::init(plant_map.base(), plant_map.mapped_len(), plant_cfg) }.is_err() {
        return 3;
    }
    let advisor_map = match Mapping::map(advisor_h, SHM_PROT_RW) {
        Ok(m) => m,
        Err(_) => return 4,
    };
    if unsafe { Region::init(advisor_map.base(), advisor_map.mapped_len(), advisor_cfg) }.is_err() {
        return 4;
    }
    if argc >= 5 {
        let cmd_h = match parse_u64(unsafe { arg_str(argv, 4) }) {
            Some(h) => h,
            None => return 2,
        };
        let cmd_cfg = match topic_config(TOPIC_CONTROL_CMD) {
            Some(c) => c,
            None => return 3,
        };
        let cmd_map = match Mapping::map(cmd_h, SHM_PROT_RW) {
            Ok(m) => m,
            Err(_) => return 3,
        };
        if unsafe { Region::init(cmd_map.base(), cmd_map.mapped_len(), cmd_cfg) }.is_err() {
            return 3;
        }
    }
    if argc >= 7 {
        let data_h = match parse_u64(unsafe { arg_str(argv, 5) }) {
            Some(h) => h,
            None => return 2,
        };
        let tail_h = match parse_u64(unsafe { arg_str(argv, 6) }) {
            Some(h) => h,
            None => return 2,
        };
        let telem_cfg = match topic_config(TOPIC_TELEMETRY) {
            Some(c) => c,
            None => return 3,
        };
        let dm = match Mapping::map(data_h, SHM_PROT_RW) {
            Ok(m) => m,
            Err(_) => return 3,
        };
        let tm = match Mapping::map(tail_h, SHM_PROT_RW) {
            Ok(m) => m,
            Err(_) => return 3,
        };
        if unsafe { Region::init(dm.base(), dm.mapped_len(), telem_cfg) }.is_err() {
            return 3;
        }
        if unsafe { TailRegion::init(tm.base(), tm.mapped_len()) }.is_err() {
            return 3;
        }
    }
    0
}

/// The disk benchmark measures worker spawn, disk reads and inference. Its
/// test-only latch is set at worker entry, before reading any weights. Never
/// wait for a model response here or consult the latch once control starts.
fn disk_worker_entered(handle: u64) -> bool {
    use core::sync::atomic::{AtomicU64, Ordering};
    let Ok(metrics) = Mapping::map(handle, SHM_PROT_READ) else { return false };
    if metrics.mapped_len() < 17 * 8 || metrics.base() as usize % 8 != 0 {
        return false;
    }
    // SAFETY: this fresh page is held for the entire poll, word 16 is
    // aligned and accessed only atomically. Words 0..16 belong to the model.
    let flag = unsafe { &*metrics.base().cast::<AtomicU64>().add(16) };
    let deadline = clock_ns().saturating_add(5_000_000_000);
    for _ in 0..50_000 {
        match flag.load(Ordering::Acquire) {
            1 => return true,
            0 if clock_ns() < deadline => sleep_ticks(1),
            _ => return false,
        }
    }
    false
}

/// Coexistence mode with granted handles:
/// `coexist <plant_rw> <advisor_rd> [<cmd_rw> [<telem_data_rw> <telem_tail_rw>]]`
fn coexist_granted(argc: isize, argv: *const *const u8) -> isize {
    if argc < 4 {
        return 2;
    }
    let plant_h = match parse_u64(unsafe { arg_str(argv, 2) }) {
        Some(h) => h,
        None => return 2,
    };
    let advisor_h = match parse_u64(unsafe { arg_str(argv, 3) }) {
        Some(h) => h,
        None => return 2,
    };

    let plant_map = match Mapping::map(plant_h, SHM_PROT_RW) {
        Ok(m) => m,
        Err(_) => return 3,
    };
    let mut plant_pub =
        match attach_or_init_latest(&plant_map, TOPIC_PLANT_STATE, PLANT_STATE_SCHEMA_ID) {
            Ok(p) => p,
            Err(c) => return c,
        };

    let advisor_map = match Mapping::map(advisor_h, SHM_PROT_READ) {
        Ok(m) => m,
        Err(_) => return 4,
    };
    let mut advisor_region_opt = None;
    for _ in 0..200 {
        let attached =
            unsafe { Region::attach(advisor_map.base(), advisor_map.mapped_len(), Kind::Latest) };
        if let Ok(r) = attached {
            advisor_region_opt = Some(r);
            break;
        }
        sleep_ticks(1);
    }
    let Some(advisor_region) = advisor_region_opt else {
        return 4;
    };
    let advisor_layout = advisor_region.layout();
    if advisor_layout.schema_id != ADVISOR_SCHEMA_ID
        || advisor_layout.schema_version != SCHEMA_VERSION
    {
        return 4;
    }
    let advisor_sub = unsafe {
        match LatestSubscriber::new(advisor_region) {
            Ok(s) => s,
            Err(_) => return 4,
        }
    };

    let cmd_map = if argc >= 5 {
        let cmd_h = match parse_u64(unsafe { arg_str(argv, 4) }) {
            Some(h) => h,
            None => return 2,
        };
        match Mapping::map(cmd_h, SHM_PROT_RW) {
            Ok(m) => m,
            Err(_) => return 3,
        }
    } else {
        let cmd_cfg = match topic_config(TOPIC_CONTROL_CMD) {
            Some(c) => c,
            None => return 3,
        };
        let pages = match cmd_cfg.required_bytes() {
            Ok(n) => n.div_ceil(HEADER_PAGE) as u64,
            Err(_) => return 3,
        };
        match Mapping::create(pages, SHM_PROT_RW) {
            Ok(m) => m,
            Err(_) => return 3,
        }
    };
    let mut cmd_pub =
        match attach_or_init_latest(&cmd_map, TOPIC_CONTROL_CMD, CONTROL_CMD_SCHEMA_ID) {
            Ok(p) => p,
            Err(c) => return c,
        };

    let (telem_data_map, telem_tail_map) = if argc >= 7 {
        let data_h = match parse_u64(unsafe { arg_str(argv, 5) }) {
            Some(h) => h,
            None => return 2,
        };
        let tail_h = match parse_u64(unsafe { arg_str(argv, 6) }) {
            Some(h) => h,
            None => return 2,
        };
        let dm = match Mapping::map(data_h, SHM_PROT_RW) {
            Ok(m) => m,
            Err(_) => return 3,
        };
        let tm = match Mapping::map(tail_h, SHM_PROT_RW) {
            Ok(m) => m,
            Err(_) => return 3,
        };
        (dm, tm)
    } else {
        let telem_cfg = match topic_config(TOPIC_TELEMETRY) {
            Some(c) => c,
            None => return 3,
        };
        let pages = match telem_cfg.required_bytes() {
            Ok(n) => n.div_ceil(HEADER_PAGE) as u64,
            Err(_) => return 3,
        };
        let dm = match Mapping::create(pages, SHM_PROT_RW) {
            Ok(m) => m,
            Err(_) => return 3,
        };
        let tm = match Mapping::create(1, SHM_PROT_RW) {
            Ok(m) => m,
            Err(_) => return 3,
        };
        (dm, tm)
    };
    let mut telem_pub = match attach_or_init_ring(&telem_data_map, &telem_tail_map) {
        Ok(p) => p,
        Err(c) => return c,
    };

    let _ = sys::clock_ns();
    let _ = SchemaExpectation::new(ADVISOR_SCHEMA_ID, SCHEMA_VERSION);

    let disk = unsafe { arg_str(argv, 1) } == "coexist_disk";
    let setup_ns = match verify_private_bus() {
        Ok(ns) => ns,
        Err(c) => return c,
    };
    let mut msg = [0u8; 96];
    let mut len = 0;
    push_bytes(&mut msg, &mut len, b"M1_PREP private_bus=ok veto=ok setup_ns=");
    push_u64(&mut msg, &mut len, setup_ns);
    push_bytes(&mut msg, &mut len, b"\n");
    if write(1, &msg[..len]) != len as i64 {
        return 16;
    }
    if disk {
        let Some(handle) = parse_u64(unsafe { arg_str(argv, 7) }) else { return 2 };
        if !disk_worker_entered(handle) {
            return 19;
        }
    }
    out("m1: rt_ctrl mode=coexist\n");
    let stats = match run_rt_loop(
        &mut plant_pub,
        &advisor_sub,
        &mut cmd_pub,
        &mut telem_pub,
        disk,
        |_tick, _plant, _now_ns| Ok(()),
    ) {
        Ok(s) => s,
        Err(c) => return c,
    };

    // The projector may already have consumed any prefix, including all
    // 16 records. Audit the completed first batch without taking its tail.
    if let Err(error) = aios_bus::m1::audit_retained_telemetry(&mut telem_pub, TICK_DONE) {
        use aios_bus::m1::TelemetryAuditError::*;
        return match error {
            Schema => 10,
            Gap => 11,
            Payload => 12,
            Record => 13,
            Read => 14,
        };
    }

    // Give `m1_ai_worker` a 10 ms quiet window after observing `plant.tick = 16`
    // to finish its 3-syscall `m1: ai_inferences=<N>\n` print before we emit our
    // single-syscall `m1: rt_ctrl ...` line.
    let _ = wait_until(clock_ns().saturating_add(10 * RT_PERIOD_NS));

    if !print_stats(&stats) {
        return 16;
    }
    if stats.misses != 0 || stats.grid.peak_work_ns > DEFAULT_DEADLINE_NS
        || stats.vetoes != 4 || stats.stale_fallbacks != 4 || stats.torn != 0
    {
        return 15;
    }
    0
}

#[no_mangle]
pub extern "C" fn prog_main(argc: isize, argv: *const *const u8) -> isize {
    if argc < 2 || argv.is_null() {
        return standalone_self(false);
    }
    let mode = unsafe { arg_str(argv, 1) };
    match mode {
        "standalone" => standalone_self(false),
        "trace" if argc == 2 => standalone_self(true),
        "init" => init_granted(argc, argv),
        "coexist" if argc >= 4 => coexist_granted(argc, argv),
        "coexist_disk" if argc == 8 => coexist_granted(argc, argv),
        "coexist" => standalone_self(false),
        _ => 2,
    }
}
