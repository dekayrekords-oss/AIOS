//! Two-layer int8 GEMV used by `m1_ai_worker`.
//!
//! The weight matrix is a static blob so the freestanding binary does not
//! build it at runtime. Host tests check the blob against [`weight_formula`]
//! and the phase rules the control loop keys off.
//!
//! Layout, row-major: `W1` is `HIDDEN x IN_DIM` (262144 bytes), then `W2` is
//! `OUT_DIM x HIDDEN` (4096 bytes). 266240 bytes sits inside the 256–512 KiB
//! budget. Products accumulate with wrapping `i32` arithmetic. The hidden
//! layer is ReLU'd before the second GEMV.

#![cfg_attr(not(test), no_std)]

pub const IN_DIM: usize = 256;
pub const HIDDEN: usize = 1024;
pub const OUT_DIM: usize = 4;
pub const W1_LEN: usize = IN_DIM * HIDDEN;
pub const W2_LEN: usize = HIDDEN * OUT_DIM;
pub const WEIGHT_BYTES: usize = W1_LEN + W2_LEN;

/// Ticks `0..TICK_NORMAL_END` publish a tracking target.
pub const TICK_NORMAL_END: u64 = 4;
/// Ticks `TICK_NORMAL_END..TICK_UNSAFE_END` publish `pos + OVERSHOOT_MM`.
pub const TICK_UNSAFE_END: u64 = 8;
/// Ticks `TICK_UNSAFE_END..TICK_STALL_END` run the GEMV and do not publish.
pub const TICK_STALL_END: u64 = 12;
/// Ticks `TICK_STALL_END..TICK_DONE` publish tracking targets again.
pub const TICK_DONE: u64 = 16;

/// Added to `pos_mm` on an unsafe tick. Large enough that a 1D barrier clamps it.
pub const OVERSHOOT_MM: i64 = 1_000_000;
/// Normal and resume targets stay within this many millimetres of `pos_mm`.
pub const TRACK_CLAMP_MM: i64 = 10;
/// One `sleep_ticks` unit is 200 µs, so this is 120 ms, past the 100 ms advisor age.
pub const STALL_SLEEP_TICKS: u64 = 600;

pub const PHASE_NORMAL: u32 = 0;
pub const PHASE_UNSAFE: u32 = 1;
pub const PHASE_STALL: u32 = 2;

pub const MAX_VEL_TRACK_MM_S: i64 = 500;
pub const MAX_VEL_UNSAFE_MM_S: i64 = 5_000;
pub const CONFIDENCE_TRACK_BP: u32 = 9_000;
pub const CONFIDENCE_UNSAFE_BP: u32 = 1_000;

static WEIGHTS: &[u8; WEIGHT_BYTES] = include_bytes!("../weights.bin");

const _: () = assert!(WEIGHTS.len() == WEIGHT_BYTES);
const _: () = assert!(WEIGHT_BYTES >= 256 * 1024);
const _: () = assert!(WEIGHT_BYTES <= 512 * 1024);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Phase {
    Normal,
    Unsafe,
    Stall,
    Resume,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PlantView {
    pub tick: u64,
    pub pos_mm: i64,
    pub vel_mm_s: i64,
    pub obs_dist_mm: i64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Target {
    pub target_pos_mm: i64,
    pub max_vel_mm_s: i64,
    pub confidence_bp: u32,
    pub phase_flags: u32,
    /// False during the stall window. The GEMV still ran.
    pub publish: bool,
}

/// The byte stored at `index` in [`WEIGHTS`]. Range is `-125..=125`.
pub fn weight_formula(index: usize) -> i8 {
    let x = (index as u64)
        .wrapping_mul(1_103_515_245)
        .wrapping_add(12_345)
        & 0x7FFF_FFFF;
    ((x % 251) as i32 - 125) as i8
}

pub fn phase_for_tick(tick: u64) -> Option<Phase> {
    if tick < TICK_NORMAL_END {
        Some(Phase::Normal)
    } else if tick < TICK_UNSAFE_END {
        Some(Phase::Unsafe)
    } else if tick < TICK_STALL_END {
        Some(Phase::Stall)
    } else if tick < TICK_DONE {
        Some(Phase::Resume)
    } else {
        None
    }
}

/// Plant sample the standalone `coexist` mode publishes for `tick`.
pub fn scripted_plant(tick: u64) -> PlantView {
    PlantView {
        tick,
        pos_mm: (tick as i64).saturating_mul(100),
        vel_mm_s: 50,
        obs_dist_mm: 1_000,
    }
}

/// Pack the plant into `IN_DIM` int8 features. Every inference reads the live sample.
pub fn features(plant: PlantView, out: &mut [i8; IN_DIM]) {
    let mut state = plant
        .tick
        .wrapping_mul(0x9E37_79B1)
        .wrapping_add(plant.pos_mm as u64)
        .wrapping_add((plant.vel_mm_s as u64).wrapping_mul(0x85EB_CA6B))
        .wrapping_add(plant.obs_dist_mm as u64);
    for (i, slot) in out.iter_mut().enumerate() {
        state = state
            .wrapping_mul(1_103_515_245)
            .wrapping_add(12_345)
            .wrapping_add(i as u64);
        let mixed = (state & 0x7FFF_FFFF) % 251;
        *slot = (mixed as i32 - 125) as i8;
    }
}

/// `y = W2 * ReLU(W1 * x)`. `hidden` is the post-ReLU activation.
pub fn forward(x: &[i8; IN_DIM], hidden: &mut [i32; HIDDEN], y: &mut [i32; OUT_DIM]) {
    for h in 0..HIDDEN {
        let mut acc = 0i32;
        let row = h * IN_DIM;
        for i in 0..IN_DIM {
            let w = WEIGHTS[row + i] as i8 as i32;
            acc = acc.wrapping_add(w.wrapping_mul(x[i] as i32));
        }
        hidden[h] = if acc < 0 { 0 } else { acc };
    }
    for o in 0..OUT_DIM {
        let mut acc = 0i32;
        let row = W1_LEN + o * HIDDEN;
        for h in 0..HIDDEN {
            let w = WEIGHTS[row + h] as i8 as i32;
            acc = acc.wrapping_add(hidden[h].wrapping_mul(w));
        }
        y[o] = acc;
    }
}

/// Map a raw network output into the tracking window around the plant position.
pub fn track_offset(raw: i32) -> i64 {
    let span = (TRACK_CLAMP_MM * 2 + 1) as i32;
    let wrapped = raw.rem_euclid(span);
    (wrapped as i64) - TRACK_CLAMP_MM
}

pub fn target_for(plant: PlantView, phase: Phase, net: &[i32; OUT_DIM]) -> Target {
    let tracked = plant.pos_mm.saturating_add(track_offset(net[0]));
    match phase {
        Phase::Unsafe => Target {
            target_pos_mm: plant.pos_mm.saturating_add(OVERSHOOT_MM),
            max_vel_mm_s: MAX_VEL_UNSAFE_MM_S,
            confidence_bp: CONFIDENCE_UNSAFE_BP,
            phase_flags: PHASE_UNSAFE,
            publish: true,
        },
        Phase::Stall => Target {
            target_pos_mm: tracked,
            max_vel_mm_s: MAX_VEL_TRACK_MM_S,
            confidence_bp: CONFIDENCE_TRACK_BP,
            phase_flags: PHASE_STALL,
            publish: false,
        },
        Phase::Normal | Phase::Resume => Target {
            target_pos_mm: tracked,
            max_vel_mm_s: MAX_VEL_TRACK_MM_S,
            confidence_bp: CONFIDENCE_TRACK_BP,
            phase_flags: PHASE_NORMAL,
            publish: true,
        },
    }
}

/// Run both GEMVs and apply the phase rule for `plant.tick`.
pub fn infer(plant: PlantView) -> Target {
    let mut x = [0i8; IN_DIM];
    let mut hidden = [0i32; HIDDEN];
    let mut net = [0i32; OUT_DIM];
    features(plant, &mut x);
    forward(&x, &mut hidden, &mut net);
    match phase_for_tick(plant.tick) {
        Some(phase) => target_for(plant, phase, &net),
        None => Target {
            target_pos_mm: plant.pos_mm,
            max_vel_mm_s: MAX_VEL_TRACK_MM_S,
            confidence_bp: 0,
            phase_flags: PHASE_NORMAL,
            publish: false,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn weights_match_the_formula_and_fit_the_budget() {
        assert_eq!(WEIGHTS.len(), WEIGHT_BYTES);
        assert!(WEIGHT_BYTES >= 256 * 1024 && WEIGHT_BYTES <= 512 * 1024);
        for (i, byte) in WEIGHTS.iter().enumerate() {
            assert_eq!(*byte as i8, weight_formula(i), "weight {i}");
        }
    }

    #[test]
    fn forward_is_relu_and_matches_an_independent_dot_product() {
        let plant = scripted_plant(0);
        let mut x = [0i8; IN_DIM];
        features(plant, &mut x);
        assert!(x.iter().any(|v| *v != 0));
        let mut hidden = [0i32; HIDDEN];
        let mut y = [0i32; OUT_DIM];
        forward(&x, &mut hidden, &mut y);
        assert!(hidden.iter().all(|v| *v >= 0));

        let mut acc = 0i32;
        for i in 0..IN_DIM {
            let w = weight_formula(i) as i32;
            acc = acc.wrapping_add(w.wrapping_mul(x[i] as i32));
        }
        let want = if acc < 0 { 0 } else { acc };
        assert_eq!(hidden[0], want);

        let mut again_h = [0i32; HIDDEN];
        let mut again_y = [0i32; OUT_DIM];
        forward(&x, &mut again_h, &mut again_y);
        assert_eq!(hidden, again_h);
        assert_eq!(y, again_y);
    }

    #[test]
    fn normal_target_is_the_clamped_network_output() {
        let plant = scripted_plant(1);
        let mut x = [0i8; IN_DIM];
        let mut hidden = [0i32; HIDDEN];
        let mut net = [0i32; OUT_DIM];
        features(plant, &mut x);
        forward(&x, &mut hidden, &mut net);
        let got = infer(plant);
        assert_eq!(got.target_pos_mm, plant.pos_mm + track_offset(net[0]));
        assert!((got.target_pos_mm - plant.pos_mm).abs() <= TRACK_CLAMP_MM);
        assert!(got.publish);
        assert_eq!(got.phase_flags, PHASE_NORMAL);
    }

    #[test]
    fn scripted_run_covers_the_three_phases() {
        let mut published = 0u32;
        let mut unsafe_n = 0u32;
        let mut stall_n = 0u32;
        for tick in 0..TICK_DONE {
            let plant = scripted_plant(tick);
            let target = infer(plant);
            match phase_for_tick(tick).unwrap() {
                Phase::Normal | Phase::Resume => {
                    assert!(target.publish);
                    assert_eq!(target.phase_flags, PHASE_NORMAL);
                    assert_eq!(target.max_vel_mm_s, MAX_VEL_TRACK_MM_S);
                    assert_eq!(target.confidence_bp, CONFIDENCE_TRACK_BP);
                    let delta = (target.target_pos_mm - plant.pos_mm).abs();
                    assert!(delta <= TRACK_CLAMP_MM);
                    published += 1;
                }
                Phase::Unsafe => {
                    assert!(target.publish);
                    assert_eq!(target.phase_flags, PHASE_UNSAFE);
                    assert_eq!(target.target_pos_mm, plant.pos_mm + OVERSHOOT_MM);
                    assert_eq!(target.max_vel_mm_s, MAX_VEL_UNSAFE_MM_S);
                    assert_eq!(target.confidence_bp, CONFIDENCE_UNSAFE_BP);
                    unsafe_n += 1;
                }
                Phase::Stall => {
                    assert!(!target.publish);
                    assert_eq!(target.phase_flags, PHASE_STALL);
                    stall_n += 1;
                }
            }
        }
        assert_eq!(published, 8);
        assert_eq!(unsafe_n, 4);
        assert_eq!(stall_n, 4);
        assert!(TICK_DONE >= 10);
    }

    #[test]
    fn stall_sleep_outlasts_the_advisor_max_age() {
        // `userlib::sleep_ticks` documents one tick as 200 µs.
        let stall_ns = STALL_SLEEP_TICKS * 200_000;
        assert!(stall_ns > aios_bus::ADVISOR_MAX_AGE_NS);
        assert_eq!(aios_bus::ADVISOR_MAX_AGE_NS, 100_000_000);
    }

    #[test]
    fn a_tick_past_the_script_does_not_publish() {
        let plant = scripted_plant(TICK_DONE);
        let target = infer(plant);
        assert!(!target.publish);
        assert!(phase_for_tick(TICK_DONE).is_none());
    }
}
