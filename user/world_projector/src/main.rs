#![no_std]
#![no_main]

//! M2 world projector (SchedClass::Normal).
//!
//! `run <plant_h> <cmd_h> <telem_data_h> <telem_tail_h> <now_h> <ddata_h>
//! <dtail_h> [cycles]` subscribes read-only to the three M1 topics and
//! publishes `aios/context/now` (Kind 1) plus `aios/context/deltas` (Kind 2).
//! It detects obstacle-distance drops, CBF veto transitions and stale-fallback
//! recovery, emitting compact `ContextDelta` records.
//!
//! `init <now_h> <ddata_h> <dtail_h>` only writes the two context headers so a
//! spawner can grant them to other processes without this publisher owning
//! them for the whole run.
//!
//! `rogue_write <h>` maps a granted handle read-only and stores to it; the
//! store must raise a ring-3 page fault.
//!
//! The scheduler class is selected by the spawner. This binary does not pick
//! one, and it never compiles model weights into its ELF.

use aios_bus::m1::{
    ControlCmd, M1TelemetryRecord, PlantState, CONTROL_CMD_SCHEMA_ID, PLANT_STATE_SCHEMA_ID,
    SCHEMA_VERSION as M1_VERSION, TELEMETRY_SCHEMA_ID, TELEM_FLAG_STALE_FALLBACK,
    TELEM_FLAG_VETOED,
};
use aios_bus::m2::{
    topic_config, ContextDelta, ContextSnapshot, LlmRequest, NO_STOP_TOKEN, DELTA_FAULT,
    DELTA_GOAL, DELTA_STALE, DELTA_VETO, REQ_FLAG_PROMPT_TOKENS, REQ_FLAG_STOP_ON_EOS,
    TOPIC_CONTEXT_DELTAS, TOPIC_CONTEXT_NOW, TOPIC_LLM_REQUEST,
};
use aios_bus::schema::SchemaExpectation;
use aios_bus::sys::{LatestPublisher, LatestSubscriber, RingPublisher, RingSubscriber};
use userlib::{clock_ns, out, out_dec, shm_map, shm_unmap, yield_, SHM_PROT_READ, WAIT_ERR};

const SUMMARY: &[u8] = b"m2-world-projection-v1";

unsafe fn arg_str<'a>(argv: *const *const u8, idx: usize) -> &'a str {
    if argv.is_null() {
        return "";
    }
    let p = *argv.add(idx);
    if p.is_null() {
        return "";
    }
    let mut n = 0usize;
    while n < 128 && *p.add(n) != 0 {
        n += 1;
    }
    core::str::from_utf8(core::slice::from_raw_parts(p, n)).unwrap_or("")
}

fn parse_u64(s: &str, default: u64) -> u64 {
    let mut v = 0u64;
    let mut any = false;
    for b in s.bytes() {
        if !b.is_ascii_digit() {
            break;
        }
        any = true;
        v = v.saturating_mul(10).saturating_add((b - b'0') as u64);
    }
    if any {
        v
    } else {
        default
    }
}

/// Initialise the two context regions in granted RW handles.
fn init_context(now_h: u64, delta_data_h: u64, delta_tail_h: u64) -> isize {
    let now_cfg = match topic_config(TOPIC_CONTEXT_NOW) {
        Some(c) => c,
        None => return 3,
    };
    let now_len = match now_cfg.required_bytes() {
        Ok(n) => n,
        Err(_) => return 3,
    };
    if LatestPublisher::open(now_h, now_len, now_cfg).is_err() {
        return 4;
    }

    let delta_cfg = match topic_config(TOPIC_CONTEXT_DELTAS) {
        Some(c) => c,
        None => return 3,
    };
    let delta_len = match delta_cfg.required_bytes() {
        Ok(n) => n,
        Err(_) => return 3,
    };
    if RingPublisher::open(delta_data_h, delta_len, delta_tail_h, delta_cfg).is_err() {
        return 5;
    }
    0
}

fn emit_delta(
    pub_: &mut RingPublisher,
    seq: u64,
    stamp: u64,
    kind: u32,
    flags: u32,
    a: i64,
    b: i64,
    tag: &[u8],
) -> bool {
    let mut rec = ContextDelta {
        stamp_ns: stamp,
        trace_id: seq,
        seq,
        kind,
        flags,
        value_a: a,
        value_b: b,
        tag: [0; 48],
    };
    let n = tag.len().min(48);
    rec.tag[..n].copy_from_slice(&tag[..n]);
    let mut raw = [0u8; ContextDelta::BYTES];
    if rec.to_bytes(&mut raw).is_err() {
        return false;
    }
    pub_.publish(&raw, stamp, seq).is_ok()
}

fn wait_for_command(cmd: &LatestSubscriber) -> bool {
    let deadline = clock_ns().saturating_add(5_000_000_000);
    for _ in 0..50_000 {
        if cmd.latest_seq() != 0 {
            return true;
        }
        if clock_ns() >= deadline {
            return false;
        }
        userlib::sleep_ticks(1);
    }
    false
}

fn run(
    plant_h: u64,
    cmd_h: u64,
    telem_data_h: u64,
    telem_tail_h: u64,
    now_h: u64,
    delta_data_h: u64,
    delta_tail_h: u64,
    cycles: u64,
    live: bool,
) -> isize {
    let plant = match unsafe {
        LatestSubscriber::open(
            plant_h,
            Some(SchemaExpectation::new(PLANT_STATE_SCHEMA_ID, M1_VERSION)),
        )
    } {
        Ok(s) => s,
        Err(_) => return 4,
    };
    let cmd = match unsafe {
        LatestSubscriber::open(
            cmd_h,
            Some(SchemaExpectation::new(CONTROL_CMD_SCHEMA_ID, M1_VERSION)),
        )
    } {
        Ok(s) => s,
        Err(_) => return 5,
    };
    let telem = match unsafe {
        RingSubscriber::open(
            telem_data_h,
            telem_tail_h,
            Some(SchemaExpectation::new(TELEMETRY_SCHEMA_ID, M1_VERSION)),
        )
    } {
        Ok(s) => s,
        Err(_) => return 6,
    };

    let now_cfg = match topic_config(TOPIC_CONTEXT_NOW) {
        Some(c) => c,
        None => return 3,
    };
    let now_len = match now_cfg.required_bytes() {
        Ok(n) => n,
        Err(_) => return 3,
    };
    let mut now_pub = match LatestPublisher::open(now_h, now_len, now_cfg) {
        Ok(p) => p,
        Err(_) => return 7,
    };

    let delta_cfg = match topic_config(TOPIC_CONTEXT_DELTAS) {
        Some(c) => c,
        None => return 3,
    };
    let delta_len = match delta_cfg.required_bytes() {
        Ok(n) => n,
        Err(_) => return 3,
    };
    let mut delta_pub = match RingPublisher::open(delta_data_h, delta_len, delta_tail_h, delta_cfg)
    {
        Ok(p) => p,
        Err(_) => return 8,
    };

    let mut prev_obs: i64 = 0;
    let mut prev_veto = false;
    let mut prev_stale = false;
    let mut have_plant = false;
    let mut seq = 0u64;
    let mut deltas = 0u64;
    let mut obs_drops = 0u64;
    let mut veto_edges = 0u64;
    let mut stale_recoveries = 0u64;
    let mut telem_samples = 0u64;

    // The coexecution fixture allocates a fresh, initially empty command
    // channel. Do not emit any snapshots until the first measured output.
    // Waiting is strictly on the observer side, never in the controller.
    if live && !wait_for_command(&cmd) {
        return 12;
    }
    for cycle in 0..cycles {
        let stamp = clock_ns();
        let mut plant_raw = [0u8; PlantState::BYTES];
        let plant_rec = match plant.latest(stamp, &mut plant_raw) {
            Ok(_) => match PlantState::from_bytes(&plant_raw) {
                Ok(p) => Some(p),
                Err(_) => None,
            },
            Err(_) => None,
        };
        let mut cmd_raw = [0u8; ControlCmd::BYTES];
        let cmd_rec = match cmd.latest(stamp, &mut cmd_raw) {
            Ok(_) => match ControlCmd::from_bytes(&cmd_raw) {
                Ok(c) => Some(c),
                Err(_) => None,
            },
            Err(_) => None,
        };

        // Drain any telemetry published since the last pass. The projector is
        // a Normal-class observer: it consumes without ever waking a writer.
        let mut telem_raw = [0u8; M1TelemetryRecord::BYTES];
        while let Ok(read) = telem.read(&mut telem_raw) {
            match read {
                aios_bus::ring::Read::Sample(_) => {
                    if let Ok(t) = M1TelemetryRecord::from_bytes(&telem_raw) {
                        telem_samples += 1;
                        if t.flags & TELEM_FLAG_VETOED != 0 && !prev_veto {
                            veto_edges += 1;
                            prev_veto = true;
                        }
                        if t.flags & TELEM_FLAG_STALE_FALLBACK != 0 {
                            prev_stale = true;
                        } else if prev_stale {
                            stale_recoveries += 1;
                            prev_stale = false;
                        }
                    }
                }
                aios_bus::ring::Read::Empty => break,
            }
        }

        let mut vetoed = false;
        let mut stale = false;
        let (pos_mm, vel_mm_s, obs_dist_mm, plant_tick) = match plant_rec {
            Some(p) => {
                have_plant = true;
                (p.pos_mm, p.vel_mm_s, p.obs_dist_mm, p.tick)
            }
            None => (0, 0, 0, 0),
        };
        if let Some(c) = cmd_rec {
            vetoed = c.vetoed != 0;
            stale = c.stale_fallback != 0;
        }

        if have_plant && cycle > 0 && obs_dist_mm < prev_obs.saturating_sub(100) {
            obs_drops += 1;
            if emit_delta(
                &mut delta_pub,
                seq,
                stamp,
                DELTA_FAULT,
                0,
                obs_dist_mm,
                prev_obs,
                b"obstacle_drop",
            ) {
                deltas += 1;
            }
        }
        prev_obs = obs_dist_mm;

        if vetoed && !prev_veto {
            veto_edges += 1;
            if emit_delta(
                &mut delta_pub,
                seq,
                stamp,
                DELTA_VETO,
                0,
                pos_mm,
                vel_mm_s,
                b"cbf_veto",
            ) {
                deltas += 1;
            }
        }
        prev_veto = vetoed;

        if !stale && prev_stale {
            stale_recoveries += 1;
            if emit_delta(
                &mut delta_pub,
                seq,
                stamp,
                DELTA_STALE,
                0,
                pos_mm,
                vel_mm_s,
                b"stale_recovered",
            ) {
                deltas += 1;
            }
        }
        prev_stale = stale;

        // The first cycle always emits a goal delta so a consumer sees a
        // non-empty context stream even on a quiet plant.
        if cycle == 0
            && emit_delta(
                &mut delta_pub,
                seq,
                stamp,
                DELTA_GOAL,
                0,
                pos_mm,
                obs_dist_mm,
                b"projector_online",
            )
        {
            deltas += 1;
        }

        seq += 1;
        let mut snap = ContextSnapshot {
            seq,
            stamp_ns: stamp,
            plant_tick,
            pos_mm,
            vel_mm_s,
            obs_dist_mm,
            veto_count: veto_edges as u32,
            stale_count: stale_recoveries as u32,
            flags: if vetoed { 1 } else { 0 } | if stale { 2 } else { 0 },
            summary_len: SUMMARY.len() as u32,
            summary_bytes: [0; 160],
        };
        snap.summary_bytes[..SUMMARY.len()].copy_from_slice(SUMMARY);
        let mut raw = [0u8; ContextSnapshot::BYTES];
        if snap.to_bytes(&mut raw).is_err() || now_pub.publish(&raw, stamp, seq).is_err() {
            return 9;
        }
        yield_();
    }

    out("m2: world_projector seq=");
    out_dec(seq);
    out(" deltas=");
    out_dec(deltas);
    out(" telem=");
    out_dec(telem_samples);
    out(" obs_drop=");
    out_dec(obs_drops);
    out(" veto=");
    out_dec(veto_edges);
    out(" stale_recovered=");
    out_dec(stale_recoveries);
    out("\n");

    if seq == 0 || deltas == 0 {
        return 10;
    }
    0
}

/// Cross-process verification of the two published context regions.
fn check(now_h: u64, delta_data_h: u64, delta_tail_h: u64) -> isize {
    let now_cfg = match topic_config(TOPIC_CONTEXT_NOW) {
        Some(c) => c,
        None => return 3,
    };
    let now = match unsafe {
        LatestSubscriber::open_sized(
            now_h,
            now_cfg.required_bytes().unwrap_or(0),
            Some(SchemaExpectation::new(
                aios_bus::m2::CONTEXT_NOW_SCHEMA_ID,
                aios_bus::m2::SCHEMA_VERSION,
            )),
        )
    } {
        Ok(s) => s,
        Err(_) => return 4,
    };
    let delta_cfg = match topic_config(TOPIC_CONTEXT_DELTAS) {
        Some(c) => c,
        None => return 3,
    };
    let deltas = match unsafe {
        RingSubscriber::open_sized(
            delta_data_h,
            delta_cfg.required_bytes().unwrap_or(0),
            delta_tail_h,
            Some(SchemaExpectation::new(
                aios_bus::m2::CONTEXT_DELTAS_SCHEMA_ID,
                aios_bus::m2::SCHEMA_VERSION,
            )),
        )
    } {
        Ok(s) => s,
        Err(_) => return 5,
    };
    let mut now_raw = [0u8; ContextSnapshot::BYTES];
    let snap = match now.latest(clock_ns(), &mut now_raw) {
        Ok(_) => match ContextSnapshot::from_bytes(&now_raw) {
            Ok(s) => s,
            Err(_) => return 6,
        },
        Err(_) => return 6,
    };
    let mut delta_raw = [0u8; ContextDelta::BYTES];
    let mut count = 0u64;
    while let Ok(read) = deltas.read(&mut delta_raw) {
        match read {
            aios_bus::ring::Read::Sample(_) => {
                if ContextDelta::from_bytes(&delta_raw).is_ok() {
                    count += 1;
                }
            }
            aios_bus::ring::Read::Empty => break,
        }
    }
    out("m2: context_check seq=");
    out_dec(snap.seq);
    out(" deltas=");
    out_dec(count);
    out("\n");
    if snap.seq == 0 || count == 0 {
        return 7;
    }
    0
}

/// Request id for canned live-context requests (matches the worker's
/// canned `request` mode).
const LIVE_REQ_ID: u64 = 0x4D32_4D32;

/// Publish one canned LLM request (the shape the worker's `request` mode
/// seeds: prompt tokens [1, 3], 4 max tokens, stop on EOS).
fn publish_canned(pub_: &mut RingPublisher, seq_id: u32) -> bool {
    let mut req = LlmRequest {
        req_id: LIVE_REQ_ID,
        trace_id: 0xA11CE,
        max_tokens: 4,
        flags: REQ_FLAG_PROMPT_TOKENS | REQ_FLAG_STOP_ON_EOS,
        prompt: [0; 192],
        seq_id,
        stop_token: NO_STOP_TOKEN,
    };
    if req.set_prompt_tokens(&[1, 3]).is_err() {
        return false;
    }
    let mut raw = [0u8; LlmRequest::BYTES];
    if req.to_bytes(&mut raw).is_err() {
        return false;
    }
    pub_.publish(&raw, clock_ns(), LIVE_REQ_ID).is_ok()
}

/// Two-turn live-context stimulus (M3-6) from ONE publisher lifetime:
/// delta#1 + request#1, wait until the worker metric word reports turn 1
/// done, then delta#2 + request#2. A fresh `RingPublisher` per message
/// would re-init the ring on open and wipe earlier samples, so this
/// process holds both rings for the whole stimulus; the metric-word wait
/// keeps the second delta causal (it lands only after turn 1 completed).
fn serve_two_turns(
    delta_data_h: u64,
    delta_tail_h: u64,
    req_data_h: u64,
    req_tail_h: u64,
    metric_h: u64,
    cmd_h: Option<u64>,
) -> isize {
    let delta_cfg = match topic_config(TOPIC_CONTEXT_DELTAS) {
        Some(c) => c,
        None => return 3,
    };
    let delta_len = match delta_cfg.required_bytes() {
        Ok(n) => n,
        Err(_) => return 3,
    };
    let mut delta_pub =
        match RingPublisher::open(delta_data_h, delta_len, delta_tail_h, delta_cfg) {
            Ok(p) => p,
            Err(_) => return 4,
        };
    let req_cfg = match topic_config(TOPIC_LLM_REQUEST) {
        Some(c) => c,
        None => return 3,
    };
    let req_len = match req_cfg.required_bytes() {
        Ok(n) => n,
        Err(_) => return 3,
    };
    let mut req_pub = match RingPublisher::open(req_data_h, req_len, req_tail_h, req_cfg) {
        Ok(p) => p,
        Err(_) => return 5,
    };
    let Some(metric_va) = shm_map(metric_h, 0, SHM_PROT_READ) else {
        return 6;
    };
    let turns_done = metric_va as *const u64;

    // Open both stimulus rings before waiting so the worker can subscribe
    // during preload. Only the coexecution test supplies the command grant.
    if let Some(handle) = cmd_h {
        let expected = SchemaExpectation::new(CONTROL_CMD_SCHEMA_ID, M1_VERSION);
        let cmd = match unsafe { LatestSubscriber::open(handle, Some(expected)) } {
            Ok(sub) => sub,
            Err(_) => return 13,
        };
        if !wait_for_command(&cmd) {
            return 13;
        }
    }
    if !emit_delta(&mut delta_pub, 101, clock_ns(), DELTA_GOAL, 0, 0, 0, b"m3-live-1") {
        return 10;
    }
    if !publish_canned(&mut req_pub, 7) {
        return 11;
    }
    let deadline = clock_ns().saturating_add(120_000_000_000);
    while unsafe { core::ptr::read_volatile(turns_done) } < 1 {
        if clock_ns() >= deadline {
            return 12;
        }
        // The first turn is produced by a lower-priority BestEffort worker.
        userlib::sleep_ticks(5);
    }
    if !emit_delta(&mut delta_pub, 102, clock_ns(), DELTA_GOAL, 0, 1, 0, b"m3-live-2") {
        return 10;
    }
    if !publish_canned(&mut req_pub, 8) {
        return 11;
    }
    0
}

fn rogue_write(handle: u64) -> isize {
    let Some(va) = shm_map(handle, 0, SHM_PROT_READ) else {
        return 10;
    };
    if userlib::wake_word(va, 1) != WAIT_ERR {
        let _ = shm_unmap(va);
        return 11;
    }
    unsafe {
        core::ptr::write_volatile(va as *mut u32, 0xCAFE_BABE);
    }
    99
}

#[no_mangle]
pub extern "C" fn prog_main(argc: isize, argv: *const *const u8) -> isize {
    if argc < 2 {
        return 2;
    }
    let mode = unsafe { arg_str(argv, 1) };
    match mode {
        "init" if argc >= 5 => init_context(
            parse_u64(unsafe { arg_str(argv, 2) }, 0),
            parse_u64(unsafe { arg_str(argv, 3) }, 0),
            parse_u64(unsafe { arg_str(argv, 4) }, 0),
        ),
        "run" | "live_run" if argc >= 9 && (mode == "run" || argc == 10) => run(
            parse_u64(unsafe { arg_str(argv, 2) }, 0),
            parse_u64(unsafe { arg_str(argv, 3) }, 0),
            parse_u64(unsafe { arg_str(argv, 4) }, 0),
            parse_u64(unsafe { arg_str(argv, 5) }, 0),
            parse_u64(unsafe { arg_str(argv, 6) }, 0),
            parse_u64(unsafe { arg_str(argv, 7) }, 0),
            parse_u64(unsafe { arg_str(argv, 8) }, 0),
            parse_u64(unsafe { arg_str(argv, 9) }, 8),
            mode == "live_run",
        ),
        "check" if argc >= 5 => check(
            parse_u64(unsafe { arg_str(argv, 2) }, 0),
            parse_u64(unsafe { arg_str(argv, 3) }, 0),
            parse_u64(unsafe { arg_str(argv, 4) }, 0),
        ),
        "serve2" | "serve2_live" if argc >= 7 => serve_two_turns(
            parse_u64(unsafe { arg_str(argv, 2) }, 0),
            parse_u64(unsafe { arg_str(argv, 3) }, 0),
            parse_u64(unsafe { arg_str(argv, 4) }, 0),
            parse_u64(unsafe { arg_str(argv, 5) }, 0),
            parse_u64(unsafe { arg_str(argv, 6) }, 0),
            if mode == "serve2_live" {
                if argc < 8 {
                    return 2;
                }
                Some(parse_u64(unsafe { arg_str(argv, 7) }, 0))
            } else {
                None
            },
        ),
        "rogue_write" if argc >= 3 => rogue_write(parse_u64(unsafe { arg_str(argv, 2) }, 0)),
        _ => 2,
    }
}
