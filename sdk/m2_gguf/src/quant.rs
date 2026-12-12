//! Scalar dequantization and matrix-vector kernels, with a clean SIMD seam.
//!
//! Block layouts and bit unpacking match the ggml reference exactly:
//! `Q4_0` = f16 scale + 16 nibble bytes (32 weights), `Q5_0` = f16 scale +
//! 4 high-bit bytes + 16 nibbles, `Q8_0` = f16 scale + 32 `i8` weights,
//! `Q4_K` = 144-byte superblock (f16 scale, f16 min, 12
//! packed scale/min bytes, 128 nibble bytes = 256 weights), `Q5_K` = 176-byte
//! superblock (same packed scales + 32 high-bit bytes + 128 low nibbles),
//! `Q6_K` = 210-byte superblock (128 low + 64 high nibbles, 16 `i8` scales,
//! f16 super-block scale). Q4_K_M files mix all three K-quants.
//!
//! The portable scalar kernel is always available. On x86_64, SSE2 and SSE4.1
//! dequantize/matvec kernels are selected from `CpuCaps` (the same bit layout
//! M2-2 publishes through `userlib::cpu_features()` / `SYS_CPU_FEATURES`).
//! All SIMD entry points are `#[target_feature]` functions reached only after
//! the caps check; no AVX/AVX2 is used (target: Celeron J4125).

use crate::error::Error;
use crate::gguf::GgmlType;

#[cfg(target_arch = "x86_64")]
mod simd;

/// IEEE-754 binary16 to binary32, without `std` or intrinsics.
pub fn f16_to_f32(h: u16) -> f32 {
    let sign = (h & 0x8000) != 0;
    let exp = ((h >> 10) & 0x1f) as i32;
    let frac = (h & 0x03ff) as u32;
    let sign_bit = (sign as u32) << 31;
    let bits = if exp == 0 {
        if frac == 0 {
            sign_bit
        } else {
            // Normalize the subnormal: value = frac * 2^-24.
            let mut e = -14i32;
            let mut f = frac;
            while f & 0x0400 == 0 {
                f <<= 1;
                e -= 1;
            }
            sign_bit | (((e + 127) as u32) << 23) | ((f & 0x03ff) << 13)
        }
    } else if exp == 31 {
        // Infinity or NaN: f32 exponent is all ones, mantissa carries the
        // half payload shifted up into the top of the 23-bit significand.
        if frac == 0 {
            sign_bit | (0xff << 23)
        } else {
            sign_bit | (0xff << 23) | 0x0040_0000 | (frac << 13)
        }
    } else {
        sign_bit | (((exp - 15 + 127) as u32) << 23) | (frac << 13)
    };
    f32::from_bits(bits)
}

fn u16le(bytes: &[u8]) -> Result<u16, Error> {
    let slice = bytes.get(..2).ok_or(Error::Truncated)?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

fn u32le(bytes: &[u8]) -> Result<u32, Error> {
    let slice = bytes.get(..4).ok_or(Error::Truncated)?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

/// ggml's packed 6-bit scale/min unpack for `Q4_K` sub-blocks 0..=7.
fn scale_min_k4(j: usize, scales: &[u8]) -> Result<(u8, u8), Error> {
    let scales = scales.get(..12).ok_or(Error::Truncated)?;
    if j < 4 {
        Ok((scales[j] & 0x3f, scales[j + 4] & 0x3f))
    } else {
        Ok((
            (scales[j + 4] & 0x0f) | ((scales[j - 4] >> 6) << 4),
            (scales[j + 4] >> 4) | ((scales[j] >> 6) << 4),
        ))
    }
}

/// Dequantize exactly `n` elements into `out`. `n` must be block aligned for
/// quantized types. All bounds are checked; no padding bytes are read.
pub fn dequantize_row(ty: GgmlType, src: &[u8], n: usize, out: &mut [f32]) -> Result<(), Error> {
    if out.len() < n {
        return Err(Error::BufferTooSmall);
    }
    let bs = ty.block_size();
    if n % bs != 0 {
        return Err(Error::ShapeMismatch);
    }
    let needed = ty.row_bytes(n).ok_or(Error::TensorOverflow)?;
    if src.len() < needed {
        return Err(Error::Truncated);
    }
    match ty {
        GgmlType::F32 => {
            for i in 0..n {
                out[i] = f32::from_bits(u32le(&src[i * 4..])?);
            }
        }
        GgmlType::F16 => {
            for i in 0..n {
                out[i] = f16_to_f32(u16le(&src[i * 2..])?);
            }
        }
        GgmlType::Q4_0 => {
            for b in 0..n / 32 {
                let block = &src[b * 18..];
                let d = f16_to_f32(u16le(block)?);
                let qs = &block[2..18];
                for j in 0..16 {
                    out[b * 32 + j] = ((qs[j] & 0x0f) as i32 - 8) as f32 * d;
                    out[b * 32 + j + 16] = ((qs[j] >> 4) as i32 - 8) as f32 * d;
                }
            }
        }
        GgmlType::Q5_0 => {
            for b in 0..n / 32 {
                let block = &src[b * 22..];
                let d = f16_to_f32(u16le(block)?);
                let qh = u32le(&block[2..])?;
                let qs = &block[6..22];
                for j in 0..16 {
                    // ggml packs high bits into one u32: element j uses bit j,
                    // element j+16 uses bit j+16 (shift j+12, mask 0x10).
                    let hi0 = ((qh >> j) << 4) & 0x10;
                    let hi1 = (qh >> (j + 12)) & 0x10;
                    let x0 = ((qs[j] & 0x0f) as u32 | hi0) as i32 - 16;
                    let x1 = ((qs[j] >> 4) as u32 | hi1) as i32 - 16;
                    out[b * 32 + j] = x0 as f32 * d;
                    out[b * 32 + j + 16] = x1 as f32 * d;
                }
            }
        }
        GgmlType::Q8_0 => {
            for b in 0..n / 32 {
                let block = &src[b * 34..];
                let d = f16_to_f32(u16le(block)?);
                let qs = &block[2..34];
                for j in 0..32 {
                    out[b * 32 + j] = (qs[j] as i8 as f32) * d;
                }
            }
        }
        GgmlType::Q4_K => {
            for b in 0..n / 256 {
                let block = &src[b * 144..];
                let d = f16_to_f32(u16le(block)?);
                let dmin = f16_to_f32(u16le(&block[2..])?);
                let scales = &block[4..16];
                let qs = &block[16..144];
                let mut q = 0usize;
                let mut is = 0usize;
                for base in (0..256).step_by(64) {
                    let (s1, m1) = scale_min_k4(is, scales)?;
                    let (s2, m2) = scale_min_k4(is + 1, scales)?;
                    let d1 = d * s1 as f32;
                    let d2 = d * s2 as f32;
                    let m1 = dmin * m1 as f32;
                    let m2 = dmin * m2 as f32;
                    for l in 0..32 {
                        out[b * 256 + base + l] = d1 * (qs[q + l] & 0x0f) as f32 - m1;
                        out[b * 256 + base + 32 + l] = d2 * (qs[q + l] >> 4) as f32 - m2;
                    }
                    q += 32;
                    is += 2;
                }
            }
        }
        GgmlType::Q5_K => {
            for b in 0..n / 256 {
                let block = &src[b * 176..];
                let d = f16_to_f32(u16le(block)?);
                let dmin = f16_to_f32(u16le(&block[2..])?);
                let scales = &block[4..16];
                let qh = &block[16..48];
                let qs = &block[48..176];
                let mut q = 0usize;
                let mut is = 0usize;
                let mut u1 = 1u8;
                let mut u2 = 2u8;
                for base in (0..256).step_by(64) {
                    let (s1, m1) = scale_min_k4(is, scales)?;
                    let (s2, m2) = scale_min_k4(is + 1, scales)?;
                    let d1 = d * s1 as f32;
                    let d2 = d * s2 as f32;
                    let m1 = dmin * m1 as f32;
                    let m2 = dmin * m2 as f32;
                    for l in 0..32 {
                        let hi1 = if qh[l] & u1 != 0 { 16f32 } else { 0f32 };
                        let hi2 = if qh[l] & u2 != 0 { 16f32 } else { 0f32 };
                        out[b * 256 + base + l] = d1 * ((qs[q + l] & 0x0f) as f32 + hi1) - m1;
                        out[b * 256 + base + 32 + l] = d2 * ((qs[q + l] >> 4) as f32 + hi2) - m2;
                    }
                    q += 32;
                    is += 2;
                    u1 <<= 2;
                    u2 <<= 2;
                }
            }
        }
        GgmlType::Q6_K => {
            for b in 0..n / 256 {
                let block = &src[b * 210..];
                let ql = &block[..128];
                let qh = &block[128..192];
                let scales = &block[192..208];
                let d = f16_to_f32(u16le(&block[208..])?);
                for half in 0..2 {
                    let o = half * 128;
                    let lq = half * 64;
                    let hq = half * 32;
                    let ls = half * 8;
                    for l in 0..32 {
                        let is = l / 16;
                        let q1 = ((ql[lq + l] & 0x0f) | ((qh[hq + l] & 0x03) << 4)) as i8 - 32;
                        let q2 = ((ql[lq + 32 + l] & 0x0f) | (((qh[hq + l] >> 2) & 0x03) << 4))
                            as i8
                            - 32;
                        let q3 = ((ql[lq + l] >> 4) | (((qh[hq + l] >> 4) & 0x03) << 4)) as i8 - 32;
                        let q4 =
                            ((ql[lq + 32 + l] >> 4) | (((qh[hq + l] >> 6) & 0x03) << 4)) as i8 - 32;
                        out[b * 256 + o + l] = d * (scales[ls + is] as i8) as f32 * q1 as f32;
                        out[b * 256 + o + 32 + l] =
                            d * (scales[ls + is + 2] as i8) as f32 * q2 as f32;
                        out[b * 256 + o + 64 + l] =
                            d * (scales[ls + is + 4] as i8) as f32 * q3 as f32;
                        out[b * 256 + o + 96 + l] =
                            d * (scales[ls + is + 6] as i8) as f32 * q4 as f32;
                    }
                }
            }
        }
    }
    Ok(())
}

/// Bit layout of `SYS_CPU_FEATURES` (kernel/src/fpu_model.rs on M2-2).
/// `CpuCaps` is a small read-only view over that mask so a caller can pass the
/// syscall value through unchanged.
pub const FEATURE_SSE2: u64 = 1 << 0;
pub const FEATURE_SSSE3: u64 = 1 << 1;
pub const FEATURE_SSE41: u64 = 1 << 2;
pub const FEATURE_AVX: u64 = 1 << 3;
pub const FEATURE_AVX2: u64 = 1 << 4;
pub const FEATURE_F16C: u64 = 1 << 5;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CpuCaps {
    pub sse2: bool,
    pub sse41: bool,
    /// True only when both AVX2 and F16C are present and preserved.
    pub avx2_f16c: bool,
}

impl CpuCaps {
    /// Portable fallback: never selects a `#[target_feature]` kernel.
    pub const SCALAR: Self = Self {
        sse2: false,
        sse41: false,
        avx2_f16c: false,
    };
    /// SSE2 kernel only (the J4125 baseline and Rosetta's ceiling).
    pub const SSE2: Self = Self {
        sse2: true,
        sse41: false,
        avx2_f16c: false,
    };
    /// SSE4.1 kernel, also on SSE2-capable CPUs.
    pub const SSE41: Self = Self {
        sse2: true,
        sse41: true,
        avx2_f16c: false,
    };
    pub const BASELINE: Self = Self::SSE2;

    pub const fn from_bits(bits: u64) -> Self {
        Self {
            sse2: bits & FEATURE_SSE2 != 0,
            sse41: bits & FEATURE_SSE41 != 0,
            avx2_f16c: bits & (FEATURE_AVX2 | FEATURE_F16C) == (FEATURE_AVX2 | FEATURE_F16C),
        }
    }

    pub const fn bits(self) -> u64 {
        (self.sse2 as u64) * FEATURE_SSE2
            | (self.sse41 as u64) * FEATURE_SSE41
            | (self.avx2_f16c as u64) * (FEATURE_AVX2 | FEATURE_F16C)
    }
}

/// Kernel selected from `CpuCaps`; scalar is valid on every target.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kernel {
    Scalar,
    #[cfg(target_arch = "x86_64")]
    Sse2,
    #[cfg(target_arch = "x86_64")]
    Sse41,
}

pub fn selected_kernel(caps: CpuCaps) -> Kernel {
    #[cfg(target_arch = "x86_64")]
    {
        if caps.sse2 && caps.sse41 {
            Kernel::Sse41
        } else if caps.sse2 {
            Kernel::Sse2
        } else {
            Kernel::Scalar
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        // Never reach a `#[target_feature]` function on a non-x86 CPU, even
        // if a caller hands us a stale capability mask.
        let _ = caps;
        Kernel::Scalar
    }
}

/// `dot(a, b)` for attention scores; `b` must hold at least `a.len()` floats.
pub fn dot_f32(a: &[f32], b: &[f32], caps: CpuCaps) -> Result<f32, Error> {
    if b.len() < a.len() {
        return Err(Error::BufferTooSmall);
    }
    match selected_kernel(caps) {
        #[cfg(target_arch = "x86_64")]
        Kernel::Sse41 => Ok(unsafe { simd::dot_sse41(a, b) }),
        #[cfg(target_arch = "x86_64")]
        Kernel::Sse2 => Ok(unsafe { simd::dot_sse2(a, b) }),
        Kernel::Scalar => {
            let mut acc = 0f32;
            for i in 0..a.len() {
                acc += a[i] * b[i];
            }
            Ok(acc)
        }
    }
}

/// Explicit SSE2 dequantize (host tests and callers that know their CPU).
/// Types without a vector block kernel use the scalar path.
#[cfg(target_arch = "x86_64")]
pub fn dequantize_row_sse2(
    ty: GgmlType,
    src: &[u8],
    n: usize,
    out: &mut [f32],
) -> Result<(), Error> {
    unsafe { simd::dequantize_row_sse2(ty, src, n, out) }
}

/// Explicit SSE4.1 dequantize (host tests and callers that know their CPU).
#[cfg(target_arch = "x86_64")]
pub fn dequantize_row_sse41(
    ty: GgmlType,
    src: &[u8],
    n: usize,
    out: &mut [f32],
) -> Result<(), Error> {
    unsafe { simd::dequantize_row_sse41(ty, src, n, out) }
}

/// `y[r] = dot(weights[r], x)` for `rows x cols` weights.
pub fn matvec(
    weights: &[u8],
    ty: GgmlType,
    rows: usize,
    cols: usize,
    x: &[f32],
    y: &mut [f32],
    caps: CpuCaps,
) -> Result<(), Error> {
    if x.len() < cols || y.len() < rows {
        return Err(Error::BufferTooSmall);
    }
    match selected_kernel(caps) {
        #[cfg(target_arch = "x86_64")]
        Kernel::Sse41 => unsafe { simd::matvec_sse41(weights, ty, rows, cols, x, y) },
        #[cfg(target_arch = "x86_64")]
        Kernel::Sse2 => unsafe { simd::matvec_sse2(weights, ty, rows, cols, x, y) },
        Kernel::Scalar => matvec_scalar(weights, ty, rows, cols, x, y),
    }
}

fn matvec_scalar(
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
    if weights.len() < total {
        return Err(Error::Truncated);
    }
    let mut block = [0f32; 256];
    for r in 0..rows {
        let row = &weights[r * row_bytes..(r + 1) * row_bytes];
        let mut pos = 0usize;
        let mut acc = 0f32;
        while pos < row_bytes {
            dequantize_row(ty, &row[pos..], bs, &mut block[..bs])?;
            for i in 0..bs {
                acc += block[i] * x[(pos / ty.block_bytes()) * bs + i];
            }
            pos += ty.block_bytes();
        }
        y[r] = acc;
    }
    Ok(())
}
