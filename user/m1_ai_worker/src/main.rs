#![no_std]
#![no_main]

//! M1 inference worker.
//!
//! `coexist` with no handles publishes a scripted `robot/plant/state`, reads
//! it back, and writes `ai/advisor/target`. That is the standalone guest proof:
//! one process cannot map a region read-only and also be its writer.
//!
//! `coexist <plant_rd> <advisor_rw>` is the shared-plant path. Both regions are
//! granted at spawn. The plant is mapped read-only. The advisor region is
//! already initialised. Neither path calls the registry.
//!
//! `rogue_write <cmd_rd>` maps `robot/ctrl/cmd` read-only and stores to it.
//! The store must raise a ring-3 page fault.
//!
//! The scheduler class is chosen by the spawner. This binary does not select one.

use aios_bus::m1::{
    topic_config, AdvisorTarget, PlantState, ADVISOR_SCHEMA_ID, PLANT_STATE_SCHEMA_ID,
    SCHEMA_VERSION, TOPIC_ADVISOR_TARGET, TOPIC_PLANT_STATE,
};
use aios_bus::schema::SchemaExpectation;
use aios_bus::sys::{self, clock_ns, Mapping};
use aios_bus::{Kind, LatestPublisher, LatestSubscriber, Region, HEADER_PAGE};
use m1_infer::{
    infer, scripted_plant, PlantView, STALL_SLEEP_TICKS, TICK_DONE, TICK_STALL_END, TICK_UNSAFE_END,
};
use userlib::{
    out, out_dec, shm_map, sleep_ticks, wake_word, SHM_PROT_READ, SHM_PROT_RW, WAIT_ERR,
};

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

fn view_of(plant: &PlantState) -> PlantView {
    PlantView {
        tick: plant.tick,
        pos_mm: plant.pos_mm,
        vel_mm_s: plant.vel_mm_s,
        obs_dist_mm: plant.obs_dist_mm,
    }
}

// Do not hold up a fresh target with seven console syscalls per inference.
// One entry per observed plant tick. Flush the original lines after the loop.
type Activity = [(u64, u32, bool); TICK_DONE as usize];

fn report(inferences: u64, activity: &Activity) {
    for &(tick, phase, published) in &activity[..inferences as usize] {
        out("m1: tick=");
        out_dec(tick);
        out(" phase=");
        out_dec(phase as u64);
        out(" publish=");
        out_dec(u64::from(published));
        out("\n");
    }
    out("m1: ai_inferences=");
    out_dec(inferences);
    out("\n");
}

/// One live sample: optional stall, then the GEMV, then a publish outside the stall window.
fn consume<F>(
    plant: &PlantState,
    slept: &mut bool,
    entry: &mut (u64, u32, bool),
    mut publish: F,
) -> Result<(), isize>
where
    F: FnMut(&AdvisorTarget) -> Result<(), isize>,
{
    if !*slept && plant.tick >= TICK_UNSAFE_END && plant.tick < TICK_STALL_END {
        sleep_ticks(STALL_SLEEP_TICKS);
        *slept = true;
    }
    let advice = infer(view_of(plant));
    if advice.publish {
        let target = AdvisorTarget {
            inference_seq: plant.tick,
            target_pos_mm: advice.target_pos_mm,
            max_vel_mm_s: advice.max_vel_mm_s,
            confidence_bp: advice.confidence_bp,
            phase_flags: advice.phase_flags,
        };
        publish(&target)?;
    }
    *entry = (plant.tick, advice.phase_flags, advice.publish);
    Ok(())
}

fn publish_advisor(
    publisher: &mut LatestPublisher,
    target: &AdvisorTarget,
    tick: u64,
) -> Result<(), isize> {
    let mut raw = [0u8; AdvisorTarget::BYTES];
    target.to_bytes(&mut raw).map_err(|_| 6isize)?;
    publisher
        .publish(&raw, clock_ns(), tick)
        .map_err(|_| 5isize)?;
    Ok(())
}

fn publish_owned(
    publisher: &mut sys::LatestPublisher,
    target: &AdvisorTarget,
    tick: u64,
) -> Result<(), isize> {
    let mut raw = [0u8; AdvisorTarget::BYTES];
    target.to_bytes(&mut raw).map_err(|_| 6isize)?;
    publisher
        .publish(&raw, clock_ns(), tick)
        .map_err(|_| 5isize)?;
    Ok(())
}

/// Standalone proof. The worker owns the plant region, so the mapping is writable.
fn coexist_self() -> isize {
    let plant_cfg = match topic_config(TOPIC_PLANT_STATE) {
        Some(cfg) => cfg,
        None => return 3,
    };
    let advisor_cfg = match topic_config(TOPIC_ADVISOR_TARGET) {
        Some(cfg) => cfg,
        None => return 4,
    };
    let plant_bytes = match plant_cfg.required_bytes() {
        Ok(n) => n,
        Err(_) => return 3,
    };
    let pages = plant_bytes.div_ceil(HEADER_PAGE) as u64;
    let plant_map = match Mapping::create(pages, SHM_PROT_RW) {
        Ok(map) => map,
        Err(_) => return 3,
    };
    let plant_region = unsafe {
        match Region::init(plant_map.base(), plant_map.mapped_len(), plant_cfg) {
            Ok(region) => region,
            Err(_) => return 3,
        }
    };
    let mut plant_pub = unsafe {
        match LatestPublisher::new(plant_region) {
            Ok(publisher) => publisher,
            Err(_) => return 3,
        }
    };
    let plant_sub = unsafe {
        match LatestSubscriber::new(plant_region) {
            Ok(subscriber) => subscriber,
            Err(_) => return 3,
        }
    };
    let mut advisor = match sys::LatestPublisher::create(advisor_cfg) {
        Ok(publisher) => publisher,
        Err(_) => return 4,
    };

    out("m1: mode=coexist\n");
    let mut inferences = 0u64;
    let mut activity = [(0, 0, false); TICK_DONE as usize];
    let mut slept = false;
    for tick in 0..TICK_DONE {
        let view = scripted_plant(tick);
        let rec = PlantState {
            tick: view.tick,
            pos_mm: view.pos_mm,
            vel_mm_s: view.vel_mm_s,
            obs_dist_mm: view.obs_dist_mm,
        };
        let mut raw = [0u8; PlantState::BYTES];
        if rec.to_bytes(&mut raw).is_err() {
            return 6;
        }
        if plant_pub.publish(&raw, clock_ns(), tick).is_err() {
            return 5;
        }
        let mut got = [0u8; PlantState::BYTES];
        let sample = match plant_sub.latest(clock_ns(), &mut got) {
            Ok(sample) => sample,
            Err(_) => return 5,
        };
        if sample.info().is_none() {
            return 5;
        }
        let read = match PlantState::from_bytes(&got) {
            Ok(plant) => plant,
            Err(_) => return 6,
        };
        if read != rec {
            return 5;
        }
        if let Err(code) = consume(&read, &mut slept, &mut activity[inferences as usize], |target| {
            publish_owned(&mut advisor, target, read.tick)
        }) {
            return code;
        }
        inferences += 1;
    }
    if inferences < 10 {
        return 9;
    }
    report(inferences, &activity);
    0
}

fn read_plant(subscriber: &sys::LatestSubscriber) -> Result<Option<PlantState>, isize> {
    let mut got = [0u8; PlantState::BYTES];
    let sample = subscriber
        .latest(clock_ns(), &mut got)
        .map_err(|_| 5isize)?;
    if sample.info().is_none() {
        return Ok(None);
    }
    PlantState::from_bytes(&got).map(Some).map_err(|_| 6isize)
}

/// Granted plant (read-only) and advisor (already initialised, this process writes it).
fn coexist_granted(plant_h: u64, advisor_h: u64) -> isize {
    let plant = unsafe {
        match sys::LatestSubscriber::open(
            plant_h,
            Some(SchemaExpectation::new(
                PLANT_STATE_SCHEMA_ID,
                SCHEMA_VERSION,
            )),
        ) {
            Ok(subscriber) => subscriber,
            Err(_) => return 3,
        }
    };
    let advisor_map = match Mapping::map(advisor_h, SHM_PROT_RW) {
        Ok(map) => map,
        Err(_) => return 4,
    };
    let advisor_region = unsafe {
        match Region::attach(advisor_map.base(), advisor_map.mapped_len(), Kind::Latest) {
            Ok(region) => region,
            Err(_) => return 4,
        }
    };
    let layout = advisor_region.layout();
    if layout.schema_id != ADVISOR_SCHEMA_ID || layout.schema_version != SCHEMA_VERSION {
        return 4;
    }
    let mut advisor = unsafe {
        match LatestPublisher::new(advisor_region) {
            Ok(publisher) => publisher,
            Err(_) => return 4,
        }
    };

    out("m1: mode=coexist-ro\n");
    let mut activity = [(0, 0, false); TICK_DONE as usize];
    let mut inferences = 0u64;
    let mut slept = false;
    let mut last_tick = u64::MAX;
    let mut idle = 0u32;
    while inferences < TICK_DONE {
        let plant_now = match read_plant(&plant) {
            Ok(value) => value,
            Err(code) => return code,
        };
        let Some(rec) = plant_now else {
            idle += 1;
            if idle > 50_000 {
                return 7;
            }
            sleep_ticks(1);
            continue;
        };
        if rec.tick == last_tick {
            idle += 1;
            if idle > 50_000 {
                return 7;
            }
            sleep_ticks(1);
            continue;
        }
        idle = 0;
        last_tick = rec.tick;
        if rec.tick >= TICK_DONE {
            break;
        }
        if let Err(code) = consume(&rec, &mut slept, &mut activity[inferences as usize], |target| {
            publish_advisor(&mut advisor, target, rec.tick)
        }) {
            return code;
        }
        inferences += 1;
    }
    report(inferences, &activity);
    0
}

fn rogue_write(argc: isize, argv: *const *const u8, live: bool) -> isize {
    if argc < 3 {
        return 2;
    }
    let handle = match parse_u64(unsafe { arg_str(argv, 2) }) {
        Some(handle) => handle,
        None => return 2,
    };
    let cmd;
    let va = if live {
        let expected = SchemaExpectation::new(aios_bus::m1::CONTROL_CMD_SCHEMA_ID, SCHEMA_VERSION);
        cmd = match unsafe { sys::LatestSubscriber::open(handle, Some(expected)) } {
            Ok(sub) => sub,
            Err(_) => return 10,
        };
        let deadline = clock_ns().saturating_add(5_000_000_000);
        for _ in 0..50_000 {
            if cmd.latest_seq() != 0 || clock_ns() >= deadline {
                break;
            }
            sleep_ticks(1);
        }
        if cmd.latest_seq() == 0 {
            return 12;
        }
        cmd.mapping().base() as u64
    } else {
        let Some(va) = shm_map(handle, 0, SHM_PROT_READ) else {
            return 10;
        };
        va
    };
    if wake_word(va, 1) != WAIT_ERR {
        return 11;
    }
    unsafe {
        let _ = core::ptr::read_volatile(va as *const u32);
        // Faults here: a write to the read-only `robot/ctrl/cmd` mapping.
        core::ptr::write_volatile(va as *mut u32, 0xCAFE_BABE);
    }
    0
}

#[no_mangle]
pub extern "C" fn prog_main(argc: isize, argv: *const *const u8) -> isize {
    if argc < 2 || argv.is_null() {
        return 2;
    }
    let mode = unsafe { arg_str(argv, 1) };
    match mode {
        "coexist" if argc >= 4 => {
            let plant_h = match parse_u64(unsafe { arg_str(argv, 2) }) {
                Some(handle) => handle,
                None => return 2,
            };
            let advisor_h = match parse_u64(unsafe { arg_str(argv, 3) }) {
                Some(handle) => handle,
                None => return 2,
            };
            coexist_granted(plant_h, advisor_h)
        }
        "coexist" => coexist_self(),
        "coexist-ro" => {
            if argc < 4 {
                return 2;
            }
            let plant_h = match parse_u64(unsafe { arg_str(argv, 2) }) {
                Some(handle) => handle,
                None => return 2,
            };
            let advisor_h = match parse_u64(unsafe { arg_str(argv, 3) }) {
                Some(handle) => handle,
                None => return 2,
            };
            coexist_granted(plant_h, advisor_h)
        }
        "rogue_write" | "rogue_live" => rogue_write(argc, argv, mode == "rogue_live"),
        _ => 2,
    }
}
