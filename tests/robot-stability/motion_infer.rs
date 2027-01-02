//! Linux simulation only. Keep the SDK feature mapping and vote policy.
//! The brain thread's uncredited warmup selects the implementation once,
//! before the three-way start barrier. No kernel SIMD or user ABI changes.
pub use m1_sdk::{features, track_offset, PlantView, HIDDEN, IN_DIM, OUT_DIM};
use m1_sdk::{W1_LEN, WEIGHT_BYTES};
use std::{hint::black_box, sync::OnceLock, time::Instant};

type Input = [i8; IN_DIM];
type Hidden = [i32; HIDDEN];
type Votes = [i32; OUT_DIM];
type Forward = unsafe fn(&Input, &mut Hidden, &mut Votes);
static SELECTED: OnceLock<Forward> = OnceLock::new();
const _: () = assert!(IN_DIM == 256 && HIDDEN == 1024 && OUT_DIM == 4);
const BANK: &[u8; WEIGHT_BYTES] = include_bytes!("revision-f/source/sdk/m1_infer/weights.bin");

/// Requires AVX2 with OS YMM state support. No saturating byte-pair
/// instructions. Both operands are signed and widened before multiplication.
#[target_feature(enable = "avx2")]
unsafe fn packed(x: &Input, hidden: &mut Hidden, votes: &mut Votes) {
    let (first, second) = BANK.split_at(W1_LEN);
    for (rows, dst) in first.chunks_exact(4 * IN_DIM).zip(hidden.chunks_exact_mut(4)) {
        // SAFETY: exactly 16 unaligned 16-byte loads per row. rax is
        // 0,16,...,240, so the final source byte is 255 or 1023.
        // Four i32 outputs occupy exactly dst. Each entire dot is bounded
        // by 256*128*128. The horizontal adds stay within each 128-bit
        // half, then the two four-row partial sums are combined.
        unsafe {
            core::arch::asm!(
                "xor eax, eax",
                "vpxor ymm0, ymm0, ymm0",
                "vpxor ymm1, ymm1, ymm1",
                "vpxor ymm2, ymm2, ymm2",
                "vpxor ymm3, ymm3, ymm3",
                "2:",
                "vpmovsxbw ymm4, xmmword ptr [{x} + rax]",
                "vpmovsxbw ymm5, xmmword ptr [{w} + rax]",
                "vpmovsxbw ymm6, xmmword ptr [{w} + rax + 256]",
                "vpmovsxbw ymm7, xmmword ptr [{w} + rax + 512]",
                "vpmovsxbw ymm8, xmmword ptr [{w} + rax + 768]",
                "vpmaddwd ymm5, ymm5, ymm4",
                "vpmaddwd ymm6, ymm6, ymm4",
                "vpmaddwd ymm7, ymm7, ymm4",
                "vpmaddwd ymm8, ymm8, ymm4",
                "vpaddd ymm0, ymm0, ymm5",
                "vpaddd ymm1, ymm1, ymm6",
                "vpaddd ymm2, ymm2, ymm7",
                "vpaddd ymm3, ymm3, ymm8",
                "add eax, 16",
                "cmp eax, 256",
                "jb 2b",
                "vphaddd ymm0, ymm0, ymm1",
                "vphaddd ymm2, ymm2, ymm3",
                "vphaddd ymm0, ymm0, ymm2",
                "vextracti128 xmm1, ymm0, 1",
                "vpaddd xmm0, xmm0, xmm1",
                "vpxor xmm1, xmm1, xmm1",
                "vpmaxsd xmm0, xmm0, xmm1",
                "vmovdqu xmmword ptr [{dst}], xmm0",
                x = in(reg) x.as_ptr(), w = in(reg) rows.as_ptr(), dst = in(reg) dst.as_mut_ptr(),
                out("rax") _, out("ymm0") _, out("ymm1") _, out("ymm2") _,
                out("ymm3") _, out("ymm4") _, out("ymm5") _, out("ymm6") _,
                out("ymm7") _, out("ymm8") _, options(nostack)
            );
        }
    }
    // Preserve the SDK's wrapping i32 output layer, including negative votes.
    for (row, dst) in second.chunks_exact(HIDDEN).zip(votes) {
        *dst = row.iter().zip(hidden.iter()).fold(0i32, |a, (&w, &h)| {
            a.wrapping_add(h.wrapping_mul(w as i8 as i32))
        });
    }
}

fn inputs() -> Vec<Input> {
    let mut v = vec![[0; IN_DIM], [i8::MIN; IN_DIM], [i8::MAX; IN_DIM],
        std::array::from_fn(|i| if i % 2 == 0 { i8::MIN } else { i8::MAX })];
    for i in 0..IN_DIM {
        let mut x = [0; IN_DIM];
        x[i] = if i % 2 == 0 { -127 } else { 127 };
        v.push(x);
    }
    for tick in 1..=512u64 {
        let mut x = [0; IN_DIM];
        let pos_mm = 20 + (tick * 7 % 461) as i64;
        features(PlantView {
            tick, pos_mm, vel_mm_s: (tick * 131 % 321) as i64 - 160,
            obs_dist_mm: 500 - pos_mm,
        }, &mut x);
        v.push(x);
    }
    v
}

// Only called with the SDK or after confirming AVX2 support.
unsafe fn measure(f: Forward, bank: &[Input]) -> (u128, u64) {
    let mut h = [0; HIDDEN];
    let mut y = [0; OUT_DIM];
    let mut sum = 0u64;
    let start = Instant::now();
    for x in bank {
        unsafe { f(black_box(x), &mut h, &mut y) };
        black_box(&h);
        for score in black_box(y) {
            sum = sum.rotate_left(7) ^ score as u64;
        }
    }
    (start.elapsed().as_nanos(), sum)
}

fn select() -> Forward {
    if !std::is_x86_feature_detected!("avx2") {
        println!("MOTION_SELECT avx2=false selected=sdk");
        return m1_sdk::forward;
    }
    let v = inputs();
    let mut a = [0; HIDDEN];
    let mut b = [0; HIDDEN];
    let mut u = [0; OUT_DIM];
    let mut w = [0; OUT_DIM];
    for (index, x) in v.iter().enumerate() {
        m1_sdk::forward(x, &mut a, &mut u);
        b.fill(-1);
        // SAFETY: feature detection above also checks OS extended state.
        unsafe { packed(x, &mut b, &mut w) };
        assert!(a == b && u == w, "AVX2 disagreement on input {index}");
    }
    println!("MOTION_PARITY cases={} hidden={} votes={} errors=0", v.len(),
             v.len() * HIDDEN, v.len() * OUT_DIM);
    let mut sdk = [0; 9];
    let mut simd = [0; 9];
    let batch = &v[v.len()-256..];
    let mut wins = 0;
    for i in 0..9 {
        // SAFETY: the same checked CPU and identical ordered feature batch.
        let (r, s) = unsafe {
            if i % 2 == 0 {
                (measure(m1_sdk::forward, batch), measure(packed, batch))
            } else {
                let s = measure(packed, batch);
                (measure(m1_sdk::forward, batch), s)
            }
        };
        assert_eq!(r.1, s.1);
        sdk[i] = r.0;
        simd[i] = s.0;
        wins += usize::from(s.0 < r.0);
    }
    sdk.sort_unstable();
    simd.sort_unstable();
    let choose = wins >= 7 && simd[4] * 100 <= sdk[4] * 95;
    println!("MOTION_SELECT avx2=true rounds=9 batch={} sdk_ns={} avx2_ns={} wins={} selected={}",
             batch.len(), sdk[4]/batch.len() as u128, simd[4]/batch.len() as u128,
             wins, if choose { "avx2" } else { "sdk" });
    if choose { packed } else { m1_sdk::forward }
}

pub fn forward(x: &Input, h: &mut Hidden, y: &mut Votes) {
    let f = SELECTED.get_or_init(select);
    // SAFETY: the single brain worker is pinned before warmup. Only select
    // supplies this function pointer, with feature detection and exact parity.
    unsafe { f(x, h, y) }
}
