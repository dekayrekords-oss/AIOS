//! Exercise the public GGUF library. Only the caller's buffers and model bytes
//! are fixtures. All rotations, attention, KV operations and logits are real.
use aios_gguf::{context_gguf, CpuCaps, Error, Gguf, KvCache, ScratchLayout, Zone};
use aios_gguf::model::{build_rope, forward_zone, rope_table_floats};
use std::panic::{catch_unwind, AssertUnwindSafe};

const ZONES: [Zone; 3] = [Zone::Pinned, Zone::Delta, Zone::Ephemeral];

fn state(kv: &KvCache<'_>) -> Vec<u64> {
    let mut out = vec![kv.total_tokens() as u64, kv.promotions(), kv.evictions()];
    for name in ZONES {
        let zone = kv.zone(name);
        out.extend([zone.len() as u64, zone.evictions()]);
        for layer in 0..kv.layers() {
            for i in 0..zone.len() {
                let (k, v) = zone.row(layer, i).unwrap();
                out.extend(k.iter().chain(v).map(|x| u64::from(x.to_bits())));
            }
        }
    }
    out
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Probe {
    Clean,
    InvalidId,
    Capacity,
    PastTable,
    SpareBoth,
    SpareCos,
    MaxPosition,
}

#[derive(Debug)]
struct Observation {
    correct: bool,
    unchanged: bool,
    panic: bool,
    next: Vec<u64>,
}

fn trial(target: Zone, full: bool, seed: usize, probe: Probe) -> Observation {
    let mut blob = [0u8; 4096];
    let data = context_gguf(&mut blob).unwrap();
    let model = Gguf::parse(data).unwrap();
    let cfg = model.config().unwrap();
    let mut pk = [0.; 64];
    let mut pv = [0.; 64];
    let mut dk = [0.; 64];
    let mut dv = [0.; 64];
    let mut ek = [0.; 64];
    let mut ev = [0.; 64];
    let mut kv = KvCache::new(
        &cfg, &mut pk, &mut pv, &mut dk, &mut dv, &mut ek, &mut ev, 2, 2, 2,
    ).unwrap();
    for (j, z) in ZONES.into_iter().enumerate() {
        let steps = if z == target && full { 2 + seed % 4 } else { 1 };
        for t in 0..steps {
            kv.begin_token(z).unwrap();
            let x = (1 + 71 * j + 7 * seed + t) as f32 / 128.;
            for layer in 0..cfg.layers {
                kv.write_layer(z, layer, &[x; 64], &[-x; 64]).unwrap();
            }
        }
    }
    let before = state(&kv);
    let total = kv.total_tokens();
    let evicted = kv.evictions();
    let expected = match probe {
        Probe::InvalidId => Error::InvalidToken,
        Probe::Capacity => Error::BufferTooSmall,
        _ => Error::InvalidRope,
    };
    let mut panic = false;
    let mut correct = true;
    if probe != Probe::Clean {
        let slots = if probe == Probe::Capacity { 3 } else { 8 };
        let layout = ScratchLayout::new(&cfg, slots).unwrap();
        let mut buf = vec![0.; layout.total_floats()];
        let mut scratch = layout.split(&mut buf).unwrap();
        let n = rope_table_floats(&cfg, 2);
        let mut cos = vec![11.; n + if matches!(probe, Probe::SpareBoth | Probe::SpareCos) { n } else { 0 }];
        let mut sin = vec![13.; n + if probe == Probe::SpareBoth { n } else { 0 }];
        let rope = build_rope(&cfg, 2, &mut cos, &mut sin).unwrap();
        let token = if probe == Probe::InvalidId { cfg.vocab_size } else { seed % cfg.vocab_size };
        let pos = match probe {
            Probe::Capacity | Probe::InvalidId => 1,
            Probe::MaxPosition => usize::MAX,
            _ => 2,
        };
        match catch_unwind(AssertUnwindSafe(|| {
            forward_zone(&model, &cfg, token, pos, &mut kv, &mut scratch, &rope, target, CpuCaps::BASELINE)
        })) {
            Err(_) => { panic = true; correct = false; }
            Ok(result) => correct = result == Err(expected),
        }
    }
    let unchanged = state(&kv) == before;
    // A correct refusal leaves space for a new observation. When the ring
    // was already full, the valid update must still replace one oldest row.
    let mut cos = [0.; 32];
    let mut sin = [0.; 32];
    let rope = build_rope(&cfg, 8, &mut cos, &mut sin).unwrap();
    let slots = if probe == Probe::Clean { 4 } else { 8 };
    let layout = ScratchLayout::new(&cfg, slots).unwrap();
    let mut buf = vec![0.; layout.total_floats()];
    let mut scratch = layout.split(&mut buf).unwrap();
    forward_zone(&model, &cfg, (seed + 1) % cfg.vocab_size, 7, &mut kv,
        &mut scratch, &rope, target, CpuCaps::BASELINE).unwrap();
    if probe == Probe::Clean {
        assert_eq!(kv.total_tokens(), total + usize::from(!full));
        assert_eq!(kv.evictions(), evicted + u64::from(full));
        assert!(scratch.logits.iter().all(|x| x.is_finite()));
    }
    let mut next = state(&kv);
    next.extend(scratch.logits.iter().map(|x| u64::from(x.to_bits())));
    Observation { correct, unchanged, panic, next }
}

#[test]
fn a_refused_observation_preserves_the_next_answer() {
    let mut failures = 0;
    let mut calls = 0;
    for probe in [Probe::InvalidId, Probe::Capacity, Probe::PastTable,
                  Probe::SpareBoth, Probe::SpareCos, Probe::MaxPosition] {
        let (mut bad, mut changed, mut panics, mut wrong, mut follow) = (0, 0, 0, 0, 0);
        for zone in ZONES {
            for full in [false, true] {
                for seed in 0..8 {
                    let reference = trial(zone, full, seed, Probe::Clean);
                    let observed = trial(zone, full, seed, probe);
                    changed += usize::from(!observed.unchanged);
                    panics += usize::from(observed.panic);
                    wrong += usize::from(!observed.correct);
                    follow += usize::from(observed.next != reference.next);
                    bad += usize::from(!observed.unchanged || !observed.correct || observed.next != reference.next);
                    calls += 1;
                }
            }
        }
        println!("\nREFUSAL {probe:?} cases=48 failures={bad} changed={changed} panics={panics} wrong_error={wrong} divergence={follow}");
        failures += bad;
    }
    assert_eq!(calls, 288);
    assert_eq!(failures, 0);
}

#[test]
fn table_only_exposes_the_initialized_region() {
    let mut model = [0u8; 4096];
    let cfg = Gguf::parse(context_gguf(&mut model).unwrap()).unwrap().config().unwrap();
    let mut bad = 0;
    let mut checks = 0;
    for n in [0, 1, 2, 8] {
        let end = rope_table_floats(&cfg, n);
        for (c, s) in [(0, 0), (0, 8), (8, 0), (8, 8)] {
            let mut cos = vec![19.; end + c];
            let mut sin = vec![23.; end + s];
            let result = build_rope(&cfg, n, &mut cos, &mut sin);
            if n == 0 && matches!(result, Err(Error::BufferTooSmall | Error::InvalidRope)) {
                checks += 4;
                continue;
            }
            let rope = result.unwrap();
            if n > 0 {
                let mut x = [0.25, 0.5, 0.75, 1.];
                rope.apply(&mut x, 2, n - 1).unwrap();
                assert_eq!(&x[..2], &[0.25, 0.5]);
            }
            for (base, pos) in [(0, n), (0, usize::MAX), (3, 0), (usize::MAX, 0)] {
                let orig = [3., 5., 7., 11.];
                let mut x = orig;
                let result = catch_unwind(AssertUnwindSafe(|| rope.apply(&mut x, base, pos)));
                bad += usize::from(!matches!(result, Ok(Err(Error::InvalidRope))) || x != orig);
                checks += 1;
            }
            assert!(cos[end..].iter().all(|&x| x == 19.));
            assert!(sin[end..].iter().all(|&x| x == 23.));
        }
    }
    println!("\nROTATION checks={checks} failures={bad}");
    assert_eq!(checks, 64);
    assert_eq!(bad, 0);
}
