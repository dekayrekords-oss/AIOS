//! M1 proposal only. The bound and any veto always belong to the rail.
use crate::slide_control::{Advice,Model};
use m1_infer::{features,track_offset,PlantView,HIDDEN,IN_DIM,OUT_DIM};

pub struct Inference {
    brake: Model,
    hidden: [i32;HIDDEN],
}
impl Inference {
    pub fn new() -> Self { Self { brake: Model::new(), hidden:[0;HIDDEN] } }
    pub fn propose(&mut self, seq:u64, state:(u64,u64,u64,i64)) -> (Advice,[i32;OUT_DIM]) {
        let (tick,sensed,position,speed) = state;
        let pos_mm = ((position+500)/1000) as i64;
        let view = PlantView{tick,pos_mm,vel_mm_s:speed,obs_dist_mm:500-pos_mm};
        let mut input = [0;IN_DIM];
        let mut y = [0;OUT_DIM];
        features(view,&mut input);
        forward(&input,&mut self.hidden,&mut y);
        // A network vote can only increase the inward correction. Never
        // undo the braking envelope, extend its lease or cross the midline.
        let baseline = self.brake.infer(tick,position,speed);
        let extra = track_offset(y[0]).unsigned_abs() as i64;
        let offset = (250_000 - position as i64).signum() * baseline.abs().max(extra);
        (Advice{seq,tick,sensed,finished:0,offset},y)
    }
}

// The opt-in freestanding servo and its host parity tests use the same
// integer kernel. Ordinary host tools retain the SDK implementation.
#[cfg(not(any(test, target_os = "none")))]
use m1_infer::forward;
#[cfg(any(test, target_os = "none"))]
use row_delta::forward;

// Preserve the earlier packed implementation as an independent comparison.
#[cfg(test)]
mod dense {
    use m1_infer::{HIDDEN, IN_DIM, OUT_DIM, W1_LEN, WEIGHT_BYTES};

    const W: &[u8; WEIGHT_BYTES] = include_bytes!("revision-f/source/sdk/m1_infer/weights.bin");
    const GROUPS: usize = 4;
    const WORDS: usize = 21;
    const TAIL: usize = GROUPS * WORDS * 3;
    const TABLE: usize = 256 * 4;
    struct Pack {
        values: [u64; TABLE],
        rows: [[[u16; WORDS]; GROUPS]; HIDDEN],
        // Keep the ungrouped columns here too, so the worker needs the
        // original SDK bank only once. W is a compile-time input only.
        tail: [[i8; IN_DIM - TAIL]; HIDDEN],
        output: [[i8; HIDDEN]; OUT_DIM],
    }
    const _: () = assert!(IN_DIM == 256 && HIDDEN == 1024 && OUT_DIM == 4 && TAIL == 252);
    const _: () = assert!(WEIGHT_BYTES + core::mem::size_of::<Pack>() <= 512 * 1024);

    // B = 2^21. Signed coefficients are added, not concatenated.
    const fn triple(a: i8, b: i8, c: i8) -> u64 {
        (a as i64 + ((b as i64) << 21) + ((c as i64) << 42)) as u64
    }

    // Compile a reversible index over the actual bytes. Each first byte has
    // three distinct continuations in this model. Reject an incompatible
    // input at compile time instead of truncating a bucket or aliasing codes.
    const fn prepare() -> Pack {
        let mut pack = Pack {
            values: [0; TABLE],
            rows: [[[0; WORDS]; GROUPS]; HIDDEN],
            tail: [[0; IN_DIM - TAIL]; HIDDEN],
            output: [[0; HIDDEN]; OUT_DIM],
        };
        let mut used = [0usize; 256];
        let mut row = 0;
        while row < HIDDEN {
            let mut i = 0;
            while i < GROUPS * WORDS {
                let offset = row * IN_DIM + i * 3;
                let key = W[offset] as usize;
                let value = triple(W[offset+2] as i8, W[offset+1] as i8, W[offset] as i8);
                let base = key * 4;
                let end = base + used[key];
                let mut code = base;
                while code < end && pack.values[code] != value {
                    code += 1;
                }
                if code == end {
                    assert!(used[key] < 4);
                    pack.values[code] = value;
                    used[key] += 1;
                }
                pack.rows[row][i / WORDS][i % WORDS] = code as u16;
                i += 1;
            }
            let mut c = TAIL;
            while c < IN_DIM {
                pack.tail[row][c - TAIL] = W[row * IN_DIM + c] as i8;
                c += 1;
            }
            row += 1;
        }
        let mut out = 0;
        while out < OUT_DIM {
            let mut h = 0;
            while h < HIDDEN {
                pack.output[out][h] = W[W1_LEN + out * HIDDEN + h] as i8;
                h += 1;
            }
            out += 1;
        }
        pack
    }
    static PACK: Pack = prepare();

    // The B^2 term in (x0+x1*B+x2*B^2)(w2+w1*B+w0*B^2) is the
    // exact three-term dot product. Over 21 products, all lower terms
    // together have magnitude <= 21*16384*(1+2*B) < B^2/2. Rounding
    // therefore recovers the middle coefficient. It fits in signed
    // 21 bits (63*16384 < 2^20). Drop terms >= B^3 and sign extend.
    #[inline(always)]
    fn middle(sum: u64) -> i32 {
        ((sum.wrapping_add(1u64 << 41).wrapping_shl(1) as i64) >> 43) as i32
    }

    pub(super) fn forward(x: &[i8; IN_DIM], hidden: &mut [i32; HIDDEN], y: &mut [i32; OUT_DIM]) {
        let mut encoded = [[0u64; WORDS]; GROUPS];
        for (i, dst) in encoded.iter_mut().flatten().enumerate() {
            let j = i * 3;
            *dst = triple(x[j], x[j+1], x[j+2]);
        }
        for (h, slot) in hidden.iter_mut().enumerate() {
            let mut dot = 0i32;
            for (codes, inputs) in PACK.rows[h].iter().zip(&encoded) {
                let mut sum = 0u64;
                for (&code, &input) in codes.iter().zip(inputs) {
                    let word = PACK.values[code as usize & (TABLE - 1)];
                    sum = sum.wrapping_add(input.wrapping_mul(word));
                }
                dot += middle(sum);
            }
            for j in TAIL..IN_DIM {
                dot += x[j] as i32 * PACK.tail[h][j - TAIL] as i32;
            }
            *slot = dot.max(0);
        }
        for (out, dst) in y.iter_mut().enumerate() {
            let mut acc = 0i32;
            for (h, &v) in hidden.iter().enumerate() {
                let w = PACK.output[out][h] as i32;
                acc = acc.wrapping_add(v.wrapping_mul(w));
            }
            *dst = acc;
        }
    }

    #[test]
    fn all_codes_are_lossless() {
        let mut counts = [0u32; TABLE];
        for h in 0..HIDDEN {
            for (i, &code) in PACK.rows[h].iter().flatten().enumerate() {
                let j = h * IN_DIM + i * 3;
                let i0 = code as usize;
                assert_eq!(i0 / 4, W[j] as usize);
                counts[i0] += 1;
                let expected = W[j+2] as i8 as i128 + (W[j+1] as i8 as i128) * (1i128 << 21)
                    + (W[j] as i8 as i128) * (1i128 << 42);
                assert_eq!(PACK.values[i0], expected as u64);
            }
        }
        for (h,cols) in PACK.tail.iter().enumerate() {
            for (c,&w) in cols.iter().enumerate() {
                assert_eq!(w as u8, W[h * IN_DIM + TAIL + c]);
            }
        }
        for (o,cols) in PACK.output.iter().enumerate() {
            for (h,&w) in cols.iter().enumerate() {
                assert_eq!(w as u8, W[W1_LEN + o * HIDDEN + h]);
            }
        }
        assert_eq!(counts.iter().filter(|&&v| v != 0).count(), 753);
        assert_eq!(counts.iter().sum::<u32>(), 86016);
        assert_eq!(core::mem::size_of::<Pack>() + WEIGHT_BYTES, 454656);
        for (n, &b) in W.iter().enumerate() {
            assert_eq!(m1_infer::weight_formula(n), b as i8);
        }
        println!("MODEL_CODES rows=1024 triples=86016 distinct=753 bytes=454656");
    }

    #[test]
    fn rounded_signed_lanes() {
        for mut bits in 0..729 {
            let mut v = [0i8; 6];
            for d in &mut v {
                *d = [-128,0,127][bits % 3];
                bits /= 3;
            }
            let a = triple(v[0], v[1], v[2]);
            let b = triple(v[5], v[4], v[3]);
            let sum = a.wrapping_mul(b).wrapping_mul(21);
            let expected: i32 = (0..3).map(|j| v[j] as i32 * v[j+3] as i32).sum();
            assert_eq!(middle(sum), 21 * expected);
        }
        let mut seed = 0xb59eeb03_u32;
        for _ in 0..8192 {
            let mut sum = 0u64;
            let mut expected = 0i32;
            for _ in 0..21 {
                let mut a = [0i8;6];
                for b in &mut a {
                    seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                    *b = (seed >> 24) as i8;
                }
                sum = sum.wrapping_add(triple(a[0],a[1],a[2]).wrapping_mul(triple(a[5],a[4],a[3])));
                for i in 0..3 { expected += a[i] as i32 * a[i+3] as i32; }
            }
            assert_eq!(middle(sum), expected);
        }
        println!("MODEL_LANES extremes=729 mixed=8192");
    }

    #[test]
    fn every_hidden_value_and_net_vote() {
        fn compare(x: &[i8; IN_DIM]) {
            let (mut got, mut want) = ([i32::MIN;HIDDEN], [i32::MAX;HIDDEN]);
            let (mut y, mut z) = ([1;OUT_DIM], [-1;OUT_DIM]);
            forward(x,&mut got,&mut y);
            m1_infer::forward(x,&mut want,&mut z);
            if let Some(n) = got.iter().zip(want.iter()).position(|(a,b)| a != b) {
                panic!("hidden {n}: {} != {}",got[n],want[n]);
            }
            assert_eq!(y,z);
        }
        for fill in [-128,0,127] { compare(&[fill;IN_DIM]); }
        for i in 0..IN_DIM {
            for val in [-128,127] {
                let mut x = [0;IN_DIM];
                x[i] = val;
                compare(&x);
            }
        }
        let mut seed = 1u64;
        for _ in 0..256 {
            let x = core::array::from_fn(|_| {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                (seed >> 41) as i8
            });
            compare(&x);
        }
        println!("MODEL_VECTORS cases=771 hidden=1024 outputs=4");
    }

    #[test]
    fn proposed_offsets_match_braked_reference() {
        let mut net = super::Inference::new();
        let mut brake = crate::slide_control::Model::new();
        for i in 0..256u64 {
            let pos = [20000,130000,249499,249500,250000,250501,470000,480000][i as usize % 8];
            let speed = [-160,-48,0,48,160][i as usize % 5];
            let tick = i * 39 + 1;
            let sensed = 1_234_000_000 + tick * 1_000_000;
            let seq = i + 1;
            let (advice, scores) = net.propose(seq,(tick,sensed,pos,speed));
            let mut x = [0;IN_DIM];
            let pos_mm = ((pos + 500)/1000) as i64;
            m1_infer::features(m1_infer::PlantView { tick, pos_mm, vel_mm_s:speed,
                obs_dist_mm:500-pos_mm }, &mut x);
            let (mut hidden, mut y) = ([0;HIDDEN],[0;OUT_DIM]);
            m1_infer::forward(&x,&mut hidden,&mut y);
            assert_eq!(scores,y);
            assert!(net.hidden == hidden);
            let extra = m1_infer::track_offset(y[0]).abs();
            let stop = brake.infer(tick,pos,speed).abs();
            let offset = (250000 - pos as i64).signum() * stop.max(extra);
            assert_eq!((advice.seq,advice.tick,advice.sensed,advice.finished,advice.offset),
                (seq,tick,sensed,0,offset));
        }
        println!("MODEL_PROPOSALS cases=256");
    }
}

// An exact row-difference encoding for this pinned int8 model only.
// Every call consumes all 256 live features. No activations or decisions
// survive across calls. Other weight banks must use a separately validated
// encoding or the SDK implementation.
#[cfg(any(test, target_os = "none"))]
mod row_delta {
    use m1_infer::{HIDDEN, IN_DIM, OUT_DIM, W1_LEN, WEIGHT_BYTES};

    const W: &[u8; WEIGHT_BYTES] = include_bytes!("revision-f/source/sdk/m1_infer/weights.bin");
    const PREFIX: usize = 761;
    const STRIDE: usize = 355;
    const CHANGES: usize = 4064;
    pub(super) const TABLE_BYTES: usize = 28_792;

    #[derive(Clone, Copy)]
    #[repr(C)]
    struct Correction {
        column: u16,
        delta: i16,
    }

    #[derive(Clone, Copy)]
    #[repr(C)]
    struct Step {
        row: u16,
        parent: u16,
        gain: i16,
        end: u16,
    }

    #[repr(C)]
    struct Plan {
        first: [i8; IN_DIM],
        steps: [Step; HIDDEN - 1],
        corrections: [Correction; CHANGES],
        output: [[i8; HIDDEN]; OUT_DIM],
    }

    const _: () = assert!(IN_DIM == 256 && HIDDEN == 1024 && OUT_DIM == 4);
    const _: () = assert!(core::mem::size_of::<Plan>() == TABLE_BYTES);
    const _: () = assert!(WEIGHT_BYTES + TABLE_BYTES <= 512 * 1024);
    const _: () = assert!(CHANGES <= u16::MAX as usize);

    // The first 761 rows form one cycle under +355 mod 761. Start
    // with row zero, then append the remaining rows in index order.
    // The common difference is only a compression hint. Encode every
    // exception from the real bytes, including signed wrap boundaries.
    const fn build() -> Plan {
        let mut plan = Plan {
            first: [0; IN_DIM],
            steps: [Step { row: 0, parent: 0, gain: 0, end: 0 }; HIDDEN - 1],
            corrections: [Correction { column: 0, delta: 0 }; CHANGES],
            output: [[0; HIDDEN]; OUT_DIM],
        };
        let mut col = 0;
        while col < IN_DIM {
            plan.first[col] = W[col] as i8;
            col += 1;
        }
        let mut seen = [false; HIDDEN];
        seen[0] = true;
        let mut used = 0;
        let mut i = 1;
        while i < HIDDEN {
            let row = if i < PREFIX { (i * STRIDE) % PREFIX } else { i };
            let (parent, gain) = if row >= STRIDE {
                (row - STRIDE, 1i16)
            } else {
                (row + (PREFIX - STRIDE), 4i16)
            };
            assert!(seen[parent] && !seen[row]);
            seen[row] = true;
            col = 0;
            while col < IN_DIM {
                let value = W[row * IN_DIM + col] as i8 as i16;
                let prior = W[parent * IN_DIM + col] as i8 as i16;
                let delta = value - prior - gain;
                if delta != 0 {
                    assert!(used < CHANGES);
                    plan.corrections[used] = Correction { column: col as u16, delta };
                    used += 1;
                }
                col += 1;
            }
            plan.steps[i - 1] = Step {
                row: row as u16,
                parent: parent as u16,
                gain,
                end: used as u16,
            };
            i += 1;
        }
        assert!(used == CHANGES);
        let mut o = 0;
        while o < OUT_DIM {
            let mut h = 0;
            while h < HIDDEN {
                plan.output[o][h] = W[W1_LEN + o * HIDDEN + h] as i8;
                h += 1;
            }
            o += 1;
        }
        plan
    }
    static PLAN: Plan = build();

    // If W[r] = W[p] + gain * ones + changes, linearity applies
    // before ReLU only. A parent dot is at most 256*128*128 in
    // magnitude. Even allowing 256 corrections at 259*128 each
    // plus the gain term keeps all intermediates strictly inside i32.
    fn project(x: &[i8; IN_DIM], sums: &mut [i32; HIDDEN]) {
        let mut total = 0;
        let mut seed = 0;
        for (&a, &b) in x.iter().zip(&PLAN.first) {
            total += a as i32;
            seed += a as i32 * b as i32;
        }
        sums[0] = seed;
        let mut start = 0;
        for step in &PLAN.steps {
            let mut dot = sums[step.parent as usize] + total * step.gain as i32;
            let end = step.end as usize;
            for change in &PLAN.corrections[start..end] {
                dot += x[change.column as usize] as i32 * change.delta as i32;
            }
            sums[step.row as usize] = dot;
            start = end;
        }
    }

    pub(super) fn forward(x: &[i8; IN_DIM], hidden: &mut [i32; HIDDEN], y: &mut [i32; OUT_DIM]) {
        project(x, hidden);
        for v in hidden.iter_mut() {
            *v = (*v).max(0);
        }
        for (weights, dst) in PLAN.output.iter().zip(y.iter_mut()) {
            let mut acc = 0i32;
            for (&v, &w) in hidden.iter().zip(weights) {
                acc = acc.wrapping_add(v.wrapping_mul(w as i32));
            }
            *dst = acc;
        }
    }

    #[test]
    fn recover_every_weight_from_the_plan() {
        let mut recovered = vec![[0i16; IN_DIM]; HIDDEN];
        let mut seen = [false; HIDDEN];
        seen[0] = true;
        recovered[0] = PLAN.first.map(i16::from);
        let mut start = 0;
        for step in &PLAN.steps {
            let (row, parent) = (step.row as usize, step.parent as usize);
            assert!(seen[parent] && !seen[row]);
            let mut values = recovered[parent].map(|w| w + step.gain);
            let mut next = 0;
            for change in &PLAN.corrections[start..step.end as usize] {
                let col = change.column as usize;
                assert!(col >= next && change.delta != 0);
                values[col] += change.delta;
                next = col + 1;
            }
            recovered[row] = values;
            start = step.end as usize;
            seen[row] = true;
        }
        assert!(seen.into_iter().all(|s| s));
        assert_eq!(start, CHANGES);
        for (i, &w) in recovered.iter().flatten().enumerate() {
            assert_eq!(w, W[i] as i8 as i16);
        }
        for (i, &w) in PLAN.output.iter().flatten().enumerate() {
            assert_eq!(w, W[W1_LEN + i] as i8);
        }
        assert_eq!(core::mem::size_of_val(&PLAN), TABLE_BYTES);
        println!("ROW_RECONSTRUCT bytes={WEIGHT_BYTES} entries={CHANGES} table={TABLE_BYTES}");
    }

    #[test]
    fn signed_sums_relu_and_votes_agree() {
        let mut seed = 0xa71b_c423_66c0_2f15u64;
        for index in 0..1027 {
            let x = core::array::from_fn(|i| match index {
                0 => -128,
                1 => 0,
                2 => 127,
                3..=514 => if i != (index - 3) / 2 { 0 } else if index % 2 == 0 { -128 } else { 127 },
                _ => {
                    seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                    (seed >> 48) as i8
                }
            });
            let (mut h, mut dense, mut sdk) = ([i32::MAX; HIDDEN], [0; HIDDEN], [i32::MIN; HIDDEN]);
            project(&x, &mut h);
            for (&sum, weights) in h.iter().zip(W[..W1_LEN].chunks_exact(IN_DIM)) {
                let reference: i64 = weights.iter().zip(&x)
                    .map(|(&w,&v)| w as i8 as i64 * v as i64).sum();
                assert_eq!(sum as i64, reference);
            }
            let (mut a, mut b, mut c) = ([0; OUT_DIM], [1; OUT_DIM], [-1; OUT_DIM]);
            forward(&x, &mut h, &mut a);
            super::dense::forward(&x, &mut dense, &mut b);
            m1_infer::forward(&x, &mut sdk, &mut c);
            assert!(h == sdk && h == dense, "hidden at {index}");
            assert_eq!((a, b), (c, c), "output at {index}");
        }
        println!("ROW_EQUAL cases=1027 signed=1024 hidden=1024 outputs=4");
    }

    #[test]
    fn compare_both_paths_on_the_same_generated_features() {
        use std::{hint::black_box, time::Instant};
        const BATCH: usize = 128;
        type Kernel = fn(&[i8; IN_DIM], &mut [i32; HIDDEN], &mut [i32; OUT_DIM]);
        fn timed(run: Kernel, inputs: &[[i8; IN_DIM]; BATCH]) -> (u128, u64) {
            let mut h = [0; HIDDEN];
            let mut y = [0; OUT_DIM];
            let mut sum = 0u64;
            let start = Instant::now();
            for x in inputs {
                run(black_box(x), &mut h, &mut y);
                black_box(&h);
                for v in y { sum = sum.rotate_left(5) ^ v as u64; }
            }
            (start.elapsed().as_nanos(), sum)
        }
        let inputs = core::array::from_fn(|i| {
            let mut x = [0; IN_DIM];
            let pos_mm = 25 + (i % 91) as i64 * 5;
            m1_infer::features(m1_infer::PlantView {
                tick: (i * 40 + 1) as u64, pos_mm,
                vel_mm_s: i as i64 - 64, obs_dist_mm: 500 - pos_mm,
            }, &mut x);
            x
        });
        let old: Kernel = super::dense::forward;
        let new: Kernel = forward;
        let mut prior = [0u128; 8];
        let mut current = prior;
        let expected = timed(old, &inputs).1;
        assert_eq!(timed(new, &inputs).1, expected);
        for round in 0..8 {
            let (a,b) = if round % 2 == 0 { (old,new) } else { (new,old) };
            let first = timed(a, &inputs);
            let second = timed(b, &inputs);
            assert_eq!((first.1,second.1), (expected,expected));
            (prior[round],current[round]) = if round % 2 == 0 {
                (first.0,second.0)
            } else {
                (second.0,first.0)
            };
        }
        prior.sort_unstable();
        current.sort_unstable();
        let median = |t: [u128; 8]| (t[3]+t[4]) / (2*BATCH as u128);
        // Wall time is diagnostic only. No machine-specific speed threshold.
        println!("ROW_BENCH rounds=8 count={BATCH} old_ns={} new_ns={} check={expected}", median(prior),median(current));
    }
}
