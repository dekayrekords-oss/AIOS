//! x86_64 SSE2 / SSE4.1 dequantize and matvec kernels.
//!
//! These are the hot-block kernels behind [`crate::quant::Kernel`]. Both are
//! built from `core::arch::x86_64` intrinsics with `#[target_feature]`; the
//! caller may only reach them after `CpuCaps` says the CPU has the feature.
//! No AVX/AVX2 is used — the target is a Celeron J4125 (SSE4.2, no AVX).
//!
//! Dequantization is bit-for-bit identical to the scalar reference (same
//! multiply/subtract order and the same f32 rounding). The dot product uses
//! four SSE accumulators, so a matvec result may differ from the strictly
//! left-to-right scalar sum by a small relative epsilon; see the tests that
//! compare every kernel against scalar on random blocks.

#![cfg(target_arch = "x86_64")]

use core::arch::x86_64::*;

use crate::error::Error;
use crate::gguf::GgmlType;
use crate::quant::{f16_to_f32, scale_min_k4};

#[inline]
unsafe fn load4(bytes: &[u8]) -> __m128i {
    _mm_cvtsi32_si128(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as i32)
}

#[inline]
unsafe fn store4f(dst: &mut [f32], v: __m128) {
    _mm_storeu_ps(dst.as_mut_ptr(), v);
}

// The two kernels differ only in how four 8-bit lanes are widened to four
// i32 lanes. SSE2 emulates `_mm_cvtepu8_epi32` / `_mm_cvtepi8_epi32` with
// unpack and sign-compare; SSE4.1 uses the real instructions.
macro_rules! expand_u8_4 {
    (sse2, $q:expr) => {{
        let q = $q;
        let z = _mm_setzero_si128();
        _mm_unpacklo_epi16(_mm_unpacklo_epi8(q, z), z)
    }};
    (sse41, $q:expr) => {{
        _mm_cvtepu8_epi32($q)
    }};
}

macro_rules! expand_i8_4 {
    (sse2, $q:expr) => {{
        let q = $q;
        let z = _mm_setzero_si128();
        _mm_cvtepi16_epi32(_mm_unpacklo_epi8(q, _mm_cmpgt_epi8(z, q)))
    }};
    (sse41, $q:expr) => {{
        _mm_cvtepi8_epi32($q)
    }};
}

macro_rules! simd_kernel {
    ($mod:ident, $feat:literal, $kind:ident) => {
        mod $mod {
            use super::*;

            #[target_feature(enable = $feat)]
            unsafe fn dot4(acc: __m128, a: &[f32], b: &[f32], i: usize) -> __m128 {
                let av = _mm_loadu_ps(a.as_ptr().add(i));
                let bv = _mm_loadu_ps(b.as_ptr().add(i));
                _mm_add_ps(acc, _mm_mul_ps(av, bv))
            }

            /// `dot(a, b)` with four independent SSE accumulators. `b` must
            /// hold at least `a.len()` floats; a short tail is scalar.
            #[target_feature(enable = $feat)]
            unsafe fn dot_f32(a: &[f32], b: &[f32]) -> f32 {
                let mut a0 = _mm_setzero_ps();
                let mut a1 = _mm_setzero_ps();
                let mut a2 = _mm_setzero_ps();
                let mut a3 = _mm_setzero_ps();
                let mut i = 0usize;
                while i + 16 <= a.len() {
                    a0 = dot4(a0, a, b, i);
                    a1 = dot4(a1, a, b, i + 4);
                    a2 = dot4(a2, a, b, i + 8);
                    a3 = dot4(a3, a, b, i + 12);
                    i += 16;
                }
                while i + 4 <= a.len() {
                    a0 = dot4(a0, a, b, i);
                    i += 4;
                }
                let mut tail = 0f32;
                while i < a.len() {
                    tail += a[i] * b[i];
                    i += 1;
                }
                let s = _mm_add_ps(_mm_add_ps(a0, a1), _mm_add_ps(a2, a3));
                // `_mm_hadd_ps` is SSE3; these shuffles are SSE2-only.
                let s = _mm_add_ps(s, _mm_shuffle_ps(s, s, 0b1011_0001));
                let s = _mm_add_ps(s, _mm_shuffle_ps(s, s, 0b0100_1110));
                _mm_cvtss_f32(s) + tail
            }

            /// Public f32 dot for the attention score path.
            #[target_feature(enable = $feat)]
            pub(crate) unsafe fn dot(a: &[f32], b: &[f32]) -> f32 {
                dot_f32(a, b)
            }

            /// Dequantize one block with SSE. Returns `false` for a type that
            /// has no vector block kernel here (the caller then uses scalar).
            #[target_feature(enable = $feat)]
            unsafe fn dequant_block(ty: GgmlType, src: &[u8], out: &mut [f32]) -> bool {
                let three = _mm_set1_epi32(3);
                let eight = _mm_set1_epi32(8);
                let fifteen = _mm_set1_epi32(15);
                let sixteen = _mm_set1_epi32(16);
                let thirty_two = _mm_set1_epi32(32);
                match ty {
                    GgmlType::Q4_0 => {
                        let d = _mm_set1_ps(f16_to_f32(u16::from_le_bytes([src[0], src[1]])));
                        // 16 packed bytes hold two nibbles each = 32 weights.
                        for j in (0..16).step_by(4) {
                            let q = expand_u8_4!($kind, load4(&src[2 + j..]));
                            let lo =
                                _mm_cvtepi32_ps(_mm_sub_epi32(_mm_and_si128(q, fifteen), eight));
                            let hi = _mm_cvtepi32_ps(_mm_sub_epi32(
                                _mm_and_si128(_mm_srli_epi32(q, 4), fifteen),
                                eight,
                            ));
                            store4f(&mut out[j..], _mm_mul_ps(lo, d));
                            store4f(&mut out[16 + j..], _mm_mul_ps(hi, d));
                        }
                        true
                    }
                    GgmlType::Q5_0 => {
                        let d = _mm_set1_ps(f16_to_f32(u16::from_le_bytes([src[0], src[1]])));
                        let qh = u32::from_le_bytes([src[2], src[3], src[4], src[5]]);
                        let qs = &src[6..22];
                        for j in (0..32).step_by(4) {
                            let bytes = if j < 16 {
                                &qs[j..j + 4]
                            } else {
                                &qs[j - 16..j - 12]
                            };
                            let q = expand_u8_4!($kind, load4(bytes));
                            let nib = if j < 16 {
                                _mm_and_si128(q, fifteen)
                            } else {
                                _mm_and_si128(_mm_srli_epi32(q, 4), fifteen)
                            };
                            let mut hi = [0u8; 4];
                            for k in 0..4 {
                                // ggml stores one high bit per element in qh:
                                // bit j for element j, bit 16+j for element 16+j.
                                let bit = (qh >> (j + k)) & 1;
                                hi[k] = (bit << 4) as u8;
                            }
                            let hiv = expand_u8_4!($kind, load4(&hi));
                            let v = _mm_cvtepi32_ps(_mm_sub_epi32(_mm_or_si128(nib, hiv), sixteen));
                            store4f(&mut out[j..], _mm_mul_ps(v, d));
                        }
                        true
                    }
                    GgmlType::Q8_0 => {
                        let d = _mm_set1_ps(f16_to_f32(u16::from_le_bytes([src[0], src[1]])));
                        for j in (0..32).step_by(4) {
                            let q = expand_i8_4!($kind, load4(&src[2 + j..]));
                            store4f(&mut out[j..], _mm_mul_ps(_mm_cvtepi32_ps(q), d));
                        }
                        true
                    }
                    GgmlType::Q4_K => {
                        let d = f16_to_f32(u16::from_le_bytes([src[0], src[1]]));
                        let dmin = f16_to_f32(u16::from_le_bytes([src[2], src[3]]));
                        let scales = &src[4..16];
                        let qs = &src[16..144];
                        for s in 0..4 {
                            let (s1, m1) = scale_min_k4(s * 2, scales).unwrap_or((0, 0));
                            let (s2, m2) = scale_min_k4(s * 2 + 1, scales).unwrap_or((0, 0));
                            let d1 = _mm_set1_ps(d * s1 as f32);
                            let d2 = _mm_set1_ps(d * s2 as f32);
                            let m1 = _mm_set1_ps(dmin * m1 as f32);
                            let m2 = _mm_set1_ps(dmin * m2 as f32);
                            for j in (0..32).step_by(4) {
                                let q = expand_u8_4!($kind, load4(&qs[s * 32 + j..]));
                                let lo = _mm_cvtepi32_ps(_mm_and_si128(q, fifteen));
                                let hi =
                                    _mm_cvtepi32_ps(_mm_and_si128(_mm_srli_epi32(q, 4), fifteen));
                                store4f(&mut out[s * 64 + j..], _mm_sub_ps(_mm_mul_ps(d1, lo), m1));
                                store4f(
                                    &mut out[s * 64 + 32 + j..],
                                    _mm_sub_ps(_mm_mul_ps(d2, hi), m2),
                                );
                            }
                        }
                        true
                    }
                    GgmlType::Q5_K => {
                        let d = f16_to_f32(u16::from_le_bytes([src[0], src[1]]));
                        let dmin = f16_to_f32(u16::from_le_bytes([src[2], src[3]]));
                        let scales = &src[4..16];
                        let qh = &src[16..48];
                        let qs = &src[48..176];
                        for s in 0..4 {
                            let (s1, m1) = scale_min_k4(s * 2, scales).unwrap_or((0, 0));
                            let (s2, m2) = scale_min_k4(s * 2 + 1, scales).unwrap_or((0, 0));
                            let d1 = _mm_set1_ps(d * s1 as f32);
                            let d2 = _mm_set1_ps(d * s2 as f32);
                            let m1 = _mm_set1_ps(dmin * m1 as f32);
                            let m2 = _mm_set1_ps(dmin * m2 as f32);
                            let (u1, u2) = (1u8 << (2 * s), 2u8 << (2 * s));
                            for j in (0..32).step_by(4) {
                                let q = expand_u8_4!($kind, load4(&qs[s * 32 + j..]));
                                let lo = _mm_cvtepi32_ps(_mm_and_si128(q, fifteen));
                                let hi =
                                    _mm_cvtepi32_ps(_mm_and_si128(_mm_srli_epi32(q, 4), fifteen));
                                let mut h1 = [0u8; 4];
                                let mut h2 = [0u8; 4];
                                for k in 0..4 {
                                    // qh is indexed by l % 32 in every group.
                                    let qhb = qh[j + k];
                                    h1[k] = if qhb & u1 != 0 { 16 } else { 0 };
                                    h2[k] = if qhb & u2 != 0 { 16 } else { 0 };
                                }
                                let h1v = _mm_cvtepi32_ps(expand_u8_4!($kind, load4(&h1)));
                                let h2v = _mm_cvtepi32_ps(expand_u8_4!($kind, load4(&h2)));
                                store4f(
                                    &mut out[s * 64 + j..],
                                    _mm_sub_ps(_mm_mul_ps(d1, _mm_add_ps(lo, h1v)), m1),
                                );
                                store4f(
                                    &mut out[s * 64 + 32 + j..],
                                    _mm_sub_ps(_mm_mul_ps(d2, _mm_add_ps(hi, h2v)), m2),
                                );
                            }
                        }
                        true
                    }
                    GgmlType::Q6_K => {
                        let ql = &src[..128];
                        let qh = &src[128..192];
                        let scales = &src[192..208];
                        let d = _mm_set1_ps(f16_to_f32(u16::from_le_bytes([src[208], src[209]])));
                        for half in 0..2 {
                            let o = half * 128;
                            let lq = half * 64;
                            let hq = half * 32;
                            let ls = half * 8;
                            for l in (0..32).step_by(4) {
                                let qhv = expand_u8_4!($kind, load4(&qh[hq + l..]));
                                let ql0 = expand_u8_4!($kind, load4(&ql[lq + l..]));
                                let ql1 = expand_u8_4!($kind, load4(&ql[lq + 32 + l..]));
                                let is = l / 16;
                                // Each of the four 32-element quarters has
                                // one scale (indices +0,+2,+4,+6), shared by
                                // all lanes in that quarter.
                                let dq1 = _mm_mul_ps(d, _mm_set1_ps(scales[ls + is] as i8 as f32));
                                let dq2 =
                                    _mm_mul_ps(d, _mm_set1_ps(scales[ls + is + 2] as i8 as f32));
                                let dq3 =
                                    _mm_mul_ps(d, _mm_set1_ps(scales[ls + is + 4] as i8 as f32));
                                let dq4 =
                                    _mm_mul_ps(d, _mm_set1_ps(scales[ls + is + 6] as i8 as f32));
                                let q1 = _mm_sub_epi32(
                                    _mm_or_si128(
                                        _mm_and_si128(ql0, fifteen),
                                        _mm_slli_epi32(_mm_and_si128(qhv, three), 4),
                                    ),
                                    thirty_two,
                                );
                                // q1/q3 come from ql[lq+l] (low/high nibble);
                                // q2/q4 come from ql[lq+32+l].
                                let q2 = _mm_sub_epi32(
                                    _mm_or_si128(
                                        _mm_and_si128(ql1, fifteen),
                                        _mm_slli_epi32(
                                            _mm_and_si128(_mm_srli_epi32(qhv, 2), three),
                                            4,
                                        ),
                                    ),
                                    thirty_two,
                                );
                                let q3 = _mm_sub_epi32(
                                    _mm_or_si128(
                                        _mm_and_si128(_mm_srli_epi32(ql0, 4), fifteen),
                                        _mm_slli_epi32(
                                            _mm_and_si128(_mm_srli_epi32(qhv, 4), three),
                                            4,
                                        ),
                                    ),
                                    thirty_two,
                                );
                                let q4 = _mm_sub_epi32(
                                    _mm_or_si128(
                                        _mm_and_si128(_mm_srli_epi32(ql1, 4), fifteen),
                                        _mm_slli_epi32(
                                            _mm_and_si128(_mm_srli_epi32(qhv, 6), three),
                                            4,
                                        ),
                                    ),
                                    thirty_two,
                                );
                                store4f(&mut out[o + l..], _mm_mul_ps(dq1, _mm_cvtepi32_ps(q1)));
                                store4f(
                                    &mut out[o + 32 + l..],
                                    _mm_mul_ps(dq2, _mm_cvtepi32_ps(q2)),
                                );
                                store4f(
                                    &mut out[o + 64 + l..],
                                    _mm_mul_ps(dq3, _mm_cvtepi32_ps(q3)),
                                );
                                store4f(
                                    &mut out[o + 96 + l..],
                                    _mm_mul_ps(dq4, _mm_cvtepi32_ps(q4)),
                                );
                            }
                        }
                        true
                    }
                    _ => false,
                }
            }

            /// Dequantize `n` elements (block aligned); vector block types use
            /// SSE, everything else falls back to the scalar reference.
            #[target_feature(enable = $feat)]
            pub(crate) unsafe fn dequantize_row(
                ty: GgmlType,
                src: &[u8],
                n: usize,
                out: &mut [f32],
            ) -> Result<(), Error> {
                let bs = ty.block_size();
                if out.len() < n || n % bs != 0 {
                    return Err(Error::ShapeMismatch);
                }
                let bb = ty.block_bytes();
                if src.len() < (n / bs) * bb {
                    return Err(Error::Truncated);
                }
                for b in 0..n / bs {
                    let s = &src[b * bb..(b + 1) * bb];
                    let o = &mut out[b * bs..(b + 1) * bs];
                    if !dequant_block(ty, s, o) {
                        crate::quant::dequantize_row(ty, s, bs, o)?;
                    }
                }
                Ok(())
            }

            #[target_feature(enable = $feat)]
            pub(crate) unsafe fn matvec(
                weights: &[u8],
                ty: GgmlType,
                rows: usize,
                cols: usize,
                x: &[f32],
                y: &mut [f32],
            ) -> Result<(), Error> {
                let bs = ty.block_size();
                if cols % bs != 0 {
                    return Err(Error::ShapeMismatch);
                }
                let row_bytes = ty.row_bytes(cols).ok_or(Error::TensorOverflow)?;
                let total = rows.checked_mul(row_bytes).ok_or(Error::TensorOverflow)?;
                if x.len() < cols || y.len() < rows || weights.len() < total {
                    return Err(Error::BufferTooSmall);
                }
                let mut block = [0f32; 256];
                let blocks = cols / bs;
                let bb = ty.block_bytes();
                for r in 0..rows {
                    let row = &weights[r * row_bytes..(r + 1) * row_bytes];
                    let mut acc = 0f32;
                    for b in 0..blocks {
                        dequantize_row(ty, &row[b * bb..(b + 1) * bb], bs, &mut block[..bs])?;
                        acc += dot_f32(&block[..bs], &x[b * bs..(b + 1) * bs]);
                    }
                    y[r] = acc;
                }
                Ok(())
            }
        }
    };
}

simd_kernel!(sse2, "sse2", sse2);
simd_kernel!(sse41, "sse4.1", sse41);

pub(crate) use sse2::{
    dequantize_row as dequantize_row_sse2, dot as dot_sse2, matvec as matvec_sse2,
};
pub(crate) use sse41::{
    dequantize_row as dequantize_row_sse41, dot as dot_sse41, matvec as matvec_sse41,
};
