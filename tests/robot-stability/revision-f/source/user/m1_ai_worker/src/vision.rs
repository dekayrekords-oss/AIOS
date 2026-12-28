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

pub fn run(argc: isize, argv: *const *const u8) -> Result<(), isize> {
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
    state[11] = READY;
    let lease = bus::Lease::open(window, || page.publish(&state))?;
    let mut seen = 0;
    loop {
        let ns = clock_ns();
        if !lease.live(ns) {
            break;
        }
        // Independent lab fault injection. The camera and M1 keep running.
        let pause = lease.lab && (500..513).contains(&(ns.saturating_sub(lease.arm) / PERIOD));
        if pause || ns < lease.arm {
            sleep_ticks(1);
            continue;
        }
        let observed = camera.sequence();
        if observed <= seen {
            let published = if state[0] == seen { seen } else { 0 };
            sleep_ticks(camera_wait_ticks(lease.lab, lease.arm, ns, observed, published));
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
        let pred = classify(&pixels, MODEL);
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
