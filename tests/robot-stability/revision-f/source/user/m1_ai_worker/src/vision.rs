//! Separate instance on vCPU 3. A read-only camera, a write-only-in-use
//! result page, and a read-only lease. No access to the controller or chat.
use crate::{
    slide_bus as bus,
    vision_pixels::{classify, PARAM_BYTES},
    vision_wire::*,
};
use aios_bus::sys::{clock_ns, Mapping};
use userlib::{sleep_ticks, SHM_PROT_READ, SHM_PROT_RW};
const MODEL: &[u8; PARAM_BYTES] = include_bytes!("../../shared/vision_model.bin");
// In the virtual feed a sequence is the 1-based exposure slot. Once the
// current image has actually yielded a published reading, there is no new
// exposure to poll for before the next boundary. A coalesced tick may arrive
// late, so leave 10 ms of headroom. Never derive motion or freshness from
// this hint. Always re-enter the normal lease and camera checks on wake.
fn camera_wait_ticks(lab: bool, arm: u64, now: u64, observed: u64, published: u64) -> u64 {
    if !lab || arm == 0 || now < arm || observed == 0 || observed != published {
        return 1;
    }
    let elapsed = now - arm;
    if elapsed / PERIOD + 1 != observed || PERIOD - elapsed % PERIOD <= 10_000_000 {
        return 1;
    }
    8 // About 1.6 ms at the existing nominal 200 us tick.
}

// camera tail begin
// The outage experiment stalls the classifier for thirteen frame periods.
// The continuous servo profile is a distinct experiment. Its lease and
// launch mode must agree before reaching this predicate.
fn vision_fault_pause(servo: bool, lab: bool, arm: u64, ns: u64) -> bool {
    lab && !servo && (500..513).contains(&(ns.saturating_sub(arm) / PERIOD))
}

// The current exposure has been classified and published. During the
// first half of the normal 10 ms polling tail, avoid competing with the
// controller when no new RGB sequence is due. Four nominal 200 us ticks
// are a wait hint only. Re-enter the clock, lease and sequence checks on
// every wake. An overdue or unacknowledged exposure never uses the hint.
#[derive(Debug,PartialEq,Eq)]
enum CameraRest { Existing, Recheck, Revoked, Park(u64) }

fn camera_rest(servo:bool,lab:bool,arm:u64,now:u64,observed:u64,published:u64,
               live:impl FnOnce()->bool,sequence:impl FnOnce()->u64) -> CameraRest {
    if !servo || !lab || arm==0 || now<arm || observed==0 || observed!=published {
        return CameraRest::Existing;
    }
    let elapsed=now-arm;
    let remaining=PERIOD-elapsed%PERIOD;
    if elapsed/PERIOD+1!=observed || !(5_000_001..=10_000_000).contains(&remaining) {
        return CameraRest::Existing;
    }
    if !live() { return CameraRest::Revoked; }
    if sequence()!=observed { return CameraRest::Recheck; }
    CameraRest::Park(4)
}

#[derive(Debug,PartialEq,Eq)]
enum CameraIdle { Sleep, Retry, Revoked }

// This CPU owns only the simulated RGB reader. Long rests and startup
// still park. Near the next exposure, observe just the sequence word for
// a bounded number of reads. No new clock domain or sampling authority.
// Retry always returns through clock_ns, the lease and camera.newer.
fn tail_wait(servo:bool,lab:bool,arm:u64,now:u64,seen:u64,published:u64,
             mut sequence:impl FnMut()->u64,mut live:impl FnMut()->bool) -> CameraIdle {
    if !servo || !lab || arm==0 || now<arm || seen==0 || seen!=published ||
        camera_wait_ticks(lab,arm,now,seen,published)!=1 {
        return CameraIdle::Sleep;
    }
    for _ in 0..8 {
        if !live() { return CameraIdle::Revoked; }
        for _ in 0..256 {
            if sequence()!=seen { return CameraIdle::Retry; }
        }
    }
    CameraIdle::Retry
}
// camera tail end

// classifier preflight begin
// Keep the hot path identical for the readiness exercise and the camera.
#[inline(never)]
fn observe(pixels: &Rgb) -> Prediction {
    classify(pixels, MODEL)
}

// Scratch only. This routine has no camera, result page, clock or sequence.
// A blank image alone stops at the registration check, before the full
// belt test, descriptor extraction or learned comparison can run.
fn classifier_ready(pixels: &mut Rgb, mut predict: impl FnMut(&Rgb) -> Prediction) -> bool {
    for (i, p) in pixels.iter_mut().enumerate() {
        let (x, y) = (i % W, i / W);
        *p = if (x < 2 || x >= W - 2) && (y < 2 || y >= H - 2) {
            rgb(18, 48, 27)
        } else if x == 36 || x == 59 {
            rgb(2, 12, 7)
        } else if x % 20 < 2 && (y < 8 || y >= H - 8) {
            rgb(3, 11, 7)
        } else if y == 7 || y == H - 8 || x == 2 || x == W - 3 {
            rgb(2, 9, 6)
        } else {
            rgb(1, 4 + ((x / 4 + y / 4) % 2) as u16, 4)
        };
    }
    let clear = predict(core::hint::black_box(&*pixels));
    for y in 20..44 {
        pixels[y * W + 36..y * W + 60].fill(rgb(24, 36, 9));
    }
    let obstacle = predict(core::hint::black_box(&*pixels));
    pixels.fill(0);
    let expected = Box2 { x: 36, y: 20, w: 24, h: 24 };
    clear.valid() && clear.label == 0
        && obstacle.valid() && (1..=UNKNOWN).contains(&obstacle.label)
        && obstacle.rect == expected
}
// classifier preflight end

pub fn run(argc: isize, argv: *const *const u8, servo: bool) -> Result<(), isize> {
    let [input, result, window] = bus::args(argc, argv)?;
    let im = Mapping::map(input, SHM_PROT_READ).map_err(|_| 71isize)?;
    let om = Mapping::map(result, SHM_PROT_RW).map_err(|_| 72isize)?;
    // Both owned mapping guards outlive their borrows and there is one writer.
    let camera = unsafe { Camera::mapped(im.base() as usize, im.mapped_len()) }.ok_or(73isize)?;
    let page = unsafe { ResultPage::mapped(om.base() as usize, om.mapped_len()) }.ok_or(74isize)?;
    let mut state = [0u64; 12];
    let mut pixels = [0u16; PIXELS];
    core::hint::black_box(classify(&pixels, MODEL));
    for p in MODEL.chunks(4096) {
        core::hint::black_box(p[0]);
    }
    if servo && !classifier_ready(&mut pixels, observe) {
        return Err(75);
    }
    state[11] = READY;
    let lease = bus::Lease::open(window, || page.publish(&state))?;
    if servo != lease.servo() {
        return Err(76);
    }
    let mut seen = 0;
    loop {
        let ns = clock_ns();
        if !lease.live(ns) {
            break;
        }
        // Independent lab fault injection. The camera and M1 keep running.
        let pause = vision_fault_pause(servo, lease.lab, lease.arm, ns);
        if pause || ns < lease.arm {
            sleep_ticks(1);
            continue;
        }
        let observed = camera.sequence();
        if observed <= seen {
            let published = if state[0] == seen { seen } else { 0 };
            match camera_rest(servo,lease.lab,lease.arm,ns,observed,published,
                              ||lease.live(ns),||camera.sequence()) {
                CameraRest::Existing => (),
                CameraRest::Recheck => continue,
                CameraRest::Revoked => break,
                CameraRest::Park(ticks) => {
                    sleep_ticks(ticks);
                    continue;
                }
            }
            match tail_wait(servo,lease.lab,lease.arm,ns,observed,published,
                            ||camera.sequence(),||lease.live(ns)) {
                CameraIdle::Revoked => break,
                CameraIdle::Retry => (),
                CameraIdle::Sleep =>
                    sleep_ticks(camera_wait_ticks(lease.lab, lease.arm, ns, observed, published)),
            }
            continue;
        }
        let Some(id) = camera.newer(seen, &mut pixels) else {
            sleep_ticks(1);
            continue;
        };
        let start = clock_ns();
        state[9] += id.seq - seen - 1;
        seen = id.seq;
        if id.ns < lease.arm || !id.unexpired(start) {
            state[10] += 1;
            continue;
        }
        let pred = observe(&pixels);
        let end = clock_ns();
        if !lease.live(end) {
            break;
        }
        if start > end || !id.unexpired(end) || !pred.valid() || !camera.confirms(id) {
            state[10] += 1;
            continue;
        }
        let r = Reading {
            id,
            start,
            end,
            pred,
        };
        state[..8].copy_from_slice(&r.words());
        state[8] += 1;
        state[11] = 0;
        page.publish(&state);
    }
    Ok(())
}
