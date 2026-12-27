//! Scalar quantized Transformer: embedding, RMSNorm, RoPE, GQA, SwiGLU.
//!
//! All activations live in one caller-owned `&mut [f32]`; weight rows are
//! dequantized block by block into a 256-float stack buffer. There is no heap
//! use and no OS call on the token path.

use crate::error::Error;
use crate::gguf::{GgmlType, Gguf, ModelConfig, TensorInfo};
use crate::kv::{KvCache, Zone, ZoneBuf};
use crate::quant::{self, CpuCaps};

const LN2: f32 = 0.693_147_180_559_945_3;
const LOG2E: f32 = 1.442_695_040_888_963_4;

/// Deterministic `exp` for `no_std`; softmax arguments are always `<= 0`
/// after max subtraction, so the reduction is well behaved.
fn exp_f32(x: f32) -> f32 {
    if x.is_nan() {
        return x;
    }
    if x > 80.0 {
        return f32::INFINITY;
    }
    if x < -80.0 {
        return 0.0;
    }
    let k = (x * LOG2E) as i32;
    let r = x - (k as f32) * LN2;
    let mut term = 1f32;
    let mut sum = 1f32;
    for i in 1..12 {
        term *= r / i as f32;
        sum += term;
    }
    f32::from_bits((((k + 127) as u32) & 0xff) << 23) * sum
}

fn inv_sqrt_f32(x: f32) -> f32 {
    if x <= 0.0 {
        return 0.0;
    }
    if x.is_infinite() {
        return 0.0;
    }
    let mut inv = f32::from_bits(0x5f37_5a86u32.wrapping_sub(x.to_bits() >> 1));
    for _ in 0..3 {
        inv *= 1.5 - 0.5 * x * inv * inv;
    }
    inv
}

/// Offsets into the caller's single scratch slice.
#[derive(Clone, Copy, Debug)]
pub struct ScratchLayout {
    pub dim: usize,
    pub hidden_dim: usize,
    pub kv_dim: usize,
    pub vocab_size: usize,
    pub heads: usize,
    pub seq_len: usize,
}

impl ScratchLayout {
    pub fn new(cfg: &ModelConfig, seq_len: usize) -> Result<Self, Error> {
        if seq_len == 0 || seq_len > cfg.max_seq_len() {
            return Err(Error::BufferTooSmall);
        }
        Ok(Self {
            dim: cfg.dim,
            hidden_dim: cfg.hidden_dim,
            kv_dim: cfg.kv_dim(),
            vocab_size: cfg.vocab_size,
            heads: cfg.heads,
            seq_len,
        })
    }

    pub fn total_floats(&self) -> usize {
        // x, xb, xb2, q, norm = 5 x dim; hb, hb2 = 2 x hidden; k, v = 2 x kv.
        let mut n = self.dim * 5 + self.hidden_dim * 2 + self.kv_dim * 2 + self.vocab_size;
        n = n
            .checked_add(self.heads * self.seq_len)
            .unwrap_or(usize::MAX);
        n
    }

    /// Partition a contiguous buffer into the named work arrays.
    pub fn split<'a>(&self, buf: &'a mut [f32]) -> Result<Scratch<'a>, Error> {
        if buf.len() < self.total_floats() {
            return Err(Error::BufferTooSmall);
        }
        let (x, buf) = buf.split_at_mut(self.dim);
        let (xb, buf) = buf.split_at_mut(self.dim);
        let (xb2, buf) = buf.split_at_mut(self.dim);
        let (hb, buf) = buf.split_at_mut(self.hidden_dim);
        let (hb2, buf) = buf.split_at_mut(self.hidden_dim);
        let (q, buf) = buf.split_at_mut(self.dim);
        let (k, buf) = buf.split_at_mut(self.kv_dim);
        let (v, buf) = buf.split_at_mut(self.kv_dim);
        let (norm, buf) = buf.split_at_mut(self.dim);
        let (att, buf) = buf.split_at_mut(self.heads * self.seq_len);
        let (logits, _) = buf.split_at_mut(self.vocab_size);
        Ok(Scratch {
            x,
            xb,
            xb2,
            hb,
            hb2,
            q,
            k,
            v,
            norm,
            att,
            logits,
        })
    }
}

/// Borrowed work arrays, sized by [`ScratchLayout`].
#[derive(Debug)]
pub struct Scratch<'a> {
    pub x: &'a mut [f32],
    pub xb: &'a mut [f32],
    pub xb2: &'a mut [f32],
    pub hb: &'a mut [f32],
    pub hb2: &'a mut [f32],
    pub q: &'a mut [f32],
    pub k: &'a mut [f32],
    pub v: &'a mut [f32],
    pub norm: &'a mut [f32],
    pub att: &'a mut [f32],
    pub logits: &'a mut [f32],
}

/// Precomputed rotary tables: `cos` and `sin` each hold
/// `seq_len * rope_dim / 2` floats.
#[derive(Clone, Copy, Debug)]
pub struct RopeTables<'a> {
    cos: &'a [f32],
    sin: &'a [f32],
    pairs: usize,
    rope_dim: usize,
    half_split: bool,
}

pub fn rope_table_floats(cfg: &ModelConfig, seq_len: usize) -> usize {
    seq_len.saturating_mul(cfg.rope_dim / 2)
}

/// Prompt tokens that still fit once `context_tokens` already occupy the
/// sequence: pinned context and warm deltas share one `seq_len` budget with
/// the turn's prompt (the attention scratch is sized for `seq_len` tokens
/// across all three KV zones). A caller must refuse a longer prompt explicitly;
/// letting it run only truncates the prompt or overflows the scratch.
pub fn prompt_capacity(seq_len: usize, context_tokens: usize) -> usize {
    seq_len.saturating_sub(context_tokens)
}

pub fn build_rope<'a>(
    cfg: &ModelConfig,
    seq_len: usize,
    cos: &'a mut [f32],
    sin: &'a mut [f32],
) -> Result<RopeTables<'a>, Error> {
    let pairs = cfg.rope_dim / 2;
    let need = seq_len.checked_mul(pairs).ok_or(Error::Overflow)?;
    if pairs == 0 || cos.len() < need || sin.len() < need {
        return Err(Error::BufferTooSmall);
    }
    for pos in 0..seq_len {
        for i in 0..pairs {
            let theta = powf_f32(cfg.rope_theta, -((2 * i) as f32 / cfg.rope_dim as f32));
            let angle = (pos as f32) * theta;
            cos[pos * pairs + i] = cos_f32(angle);
            sin[pos * pairs + i] = sin_f32(angle);
        }
    }
    // Only the initialized prefix is usable, even when the caller reuses
    // unequal or oversized buffers from a longer sequence.
    Ok(RopeTables {
        cos: &cos[..need],
        sin: &sin[..need],
        pairs,
        rope_dim: cfg.rope_dim,
        half_split: cfg.arch.rope_half_split(),
    })
}

fn ln_f32(x: f32) -> f32 {
    if x <= 0.0 || x.is_nan() {
        return f32::NAN;
    }
    if x.is_infinite() {
        return f32::INFINITY;
    }
    let mut e = 0i32;
    let mut m = x;
    while m >= 2.0 {
        m *= 0.5;
        e += 1;
    }
    while m < 1.0 {
        m *= 2.0;
        e -= 1;
    }
    let t = (m - 1.0) / (m + 1.0);
    let t2 = t * t;
    let mut term = t;
    let mut sum = t;
    for i in 1..12 {
        term *= t2;
        sum += term / (2 * i + 1) as f32;
    }
    e as f32 * LN2 + 2.0 * sum
}

fn powf_f32(base: f32, exp: f32) -> f32 {
    exp_f32(ln_f32(base) * exp)
}

/// Range-reduce an angle into `[0, 2*pi)` using core `%` (no `libm` needed).
fn wrap_angle(x: f32) -> f32 {
    let tau = 2.0 * core::f32::consts::PI;
    let mut v = x % tau;
    if v < 0.0 {
        v += tau;
    }
    v
}

fn cos_f32(x: f32) -> f32 {
    let x = wrap_angle(x);
    let mut term = 1f32;
    let mut sum = 1f32;
    for i in 1..10 {
        term *= -(x * x) / ((2 * i - 1) * (2 * i)) as f32;
        sum += term;
    }
    sum
}

fn sin_f32(x: f32) -> f32 {
    let x = wrap_angle(x);
    let mut term = x;
    let mut sum = x;
    for i in 1..10 {
        term *= -(x * x) / ((2 * i) * (2 * i + 1)) as f32;
        sum += term;
    }
    sum
}

impl RopeTables<'_> {
    /// Rotate one head's first `rope_dim` channels, in place.
    fn row_start(&self, pos: usize) -> Result<usize, Error> {
        let first = pos.checked_mul(self.pairs).ok_or(Error::InvalidRope)?;
        let end = first.checked_add(self.pairs).ok_or(Error::InvalidRope)?;
        if end > self.cos.len() {
            return Err(Error::InvalidRope);
        }
        Ok(first)
    }

    pub fn apply(&self, vec: &mut [f32], head_base: usize, pos: usize) -> Result<(), Error> {
        let first = self.row_start(pos)?;
        // Check the entire head before rotating its first pair.
        if head_base.checked_add(self.rope_dim).ok_or(Error::InvalidRope)? > vec.len() {
            return Err(Error::InvalidRope);
        }
        for i in 0..self.pairs {
            let (a, b) = if self.half_split {
                (head_base + i, head_base + self.rope_dim / 2 + i)
            } else {
                (head_base + 2 * i, head_base + 2 * i + 1)
            };
            let c = self.cos[first + i];
            let s = self.sin[first + i];
            let x = vec[a];
            let y = vec[b];
            vec[a] = x * c - y * s;
            vec[b] = x * s + y * c;
        }
        Ok(())
    }
}

fn rmsnorm(
    x: &[f32],
    w: &[u8],
    ty: GgmlType,
    weight_buf: &mut [f32],
    out: &mut [f32],
    eps: f32,
) -> Result<(), Error> {
    if out.len() < x.len() || weight_buf.len() < x.len() {
        return Err(Error::BufferTooSmall);
    }
    quant::dequantize_row(ty, w, x.len(), &mut weight_buf[..x.len()])?;
    let mut ss = 0f32;
    for &v in x {
        ss += v * v;
    }
    let scale = inv_sqrt_f32(ss / x.len() as f32 + eps);
    for i in 0..x.len() {
        out[i] = x[i] * scale * weight_buf[i];
    }
    Ok(())
}

/// Add an optional Qwen2 attention bias. Llama-family exports omit these;
/// Qwen2 stores them as F32 vectors and llama.cpp always applies them.
fn add_bias(gguf: &Gguf<'_>, name: &[u8], out: &mut [f32], tmp: &mut [f32]) -> Result<(), Error> {
    let Ok(info) = gguf.tensor(name) else {
        return Ok(());
    };
    if info.ne(0) != out.len() || tmp.len() < out.len() {
        return Err(Error::ShapeMismatch);
    }
    let bytes = gguf.tensor_bytes(&info)?;
    quant::dequantize_row(info.dtype, bytes, out.len(), &mut tmp[..out.len()])?;
    for (dst, bias) in out.iter_mut().zip(tmp.iter()) {
        *dst += *bias;
    }
    Ok(())
}

/// Format `blk.N.<suffix>` into a stack buffer without allocation.
fn layer_name<'a>(buf: &'a mut [u8], layer: usize, suffix: &[u8]) -> Result<&'a [u8], Error> {
    let prefix = b"blk.";
    let mut digits = [0u8; 8];
    let mut n = layer;
    let mut len = 0usize;
    loop {
        digits[len] = b'0' + (n % 10) as u8;
        len += 1;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    let total = prefix.len() + len + 1 + suffix.len();
    if buf.len() < total {
        return Err(Error::BufferTooSmall);
    }
    buf[..prefix.len()].copy_from_slice(prefix);
    for i in 0..len {
        buf[prefix.len() + i] = digits[len - 1 - i];
    }
    buf[prefix.len() + len] = b'.';
    buf[prefix.len() + len + 1..total].copy_from_slice(suffix);
    Ok(&buf[..total])
}

fn check_2d(info: &TensorInfo<'_>, rows: usize, cols: usize) -> Result<(), Error> {
    if info.ne(0) != cols || (info.ndim > 1 && info.ne(1) != rows) {
        return Err(Error::ShapeMismatch);
    }
    Ok(())
}

fn matvec(
    gguf: &Gguf<'_>,
    name: &[u8],
    rows: usize,
    cols: usize,
    x: &[f32],
    out: &mut [f32],
    caps: CpuCaps,
) -> Result<(), Error> {
    let info = gguf.tensor(name)?;
    check_2d(&info, rows, cols)?;
    let bytes = gguf.tensor_bytes(&info)?;
    quant::matvec(bytes, info.dtype, rows, cols, x, out, caps)
}

fn collect_rows<'s, 'd>(
    zones: [&'s ZoneBuf<'d>; 3],
    layer: usize,
    mut visit: impl FnMut(&[f32], &[f32]) -> Result<(), Error>,
) -> Result<(), Error> {
    for zone in zones.iter() {
        for t in 0..zone.len() {
            let (k, v) = zone.row(layer, t)?;
            visit(k, v)?;
        }
    }
    Ok(())
}

/// Run one token through the model, appending its K/V to `Zone::Ephemeral`.
#[allow(clippy::too_many_arguments)]
pub fn forward(
    gguf: &Gguf<'_>,
    cfg: &ModelConfig,
    token: usize,
    pos: usize,
    kv: &mut KvCache<'_>,
    scratch: &mut Scratch<'_>,
    rope: &RopeTables<'_>,
    caps: CpuCaps,
) -> Result<(), Error> {
    forward_zone(gguf, cfg, token, pos, kv, scratch, rope, Zone::Ephemeral, caps)
}

/// Run one token through the model, appending its K/V to `zone`; `pos` must
/// be the token's absolute sequence position. Prefilling the pinned/delta
/// zones (M3-6 live context) uses this; ordinary decode uses [`forward`].
#[allow(clippy::too_many_arguments)]
pub fn forward_zone(
    gguf: &Gguf<'_>,
    cfg: &ModelConfig,
    token: usize,
    pos: usize,
    kv: &mut KvCache<'_>,
    scratch: &mut Scratch<'_>,
    rope: &RopeTables<'_>,
    zone: Zone,
    caps: CpuCaps,
) -> Result<(), Error> {
    if token >= cfg.vocab_size {
        return Err(Error::InvalidToken);
    }
    // Refuse invalid positions and overfull attention before begin_token
    // can reserve a row or evict a live one. A full ring replaces one row.
    cfg.validate()?;
    rope.row_start(pos)?;
    if rope.rope_dim != cfg.rope_dim || rope.half_split != cfg.arch.rope_half_split() {
        return Err(Error::InvalidRope);
    }
    let selected = kv.zone(zone);
    let growth = usize::from(selected.len() < selected.cap());
    let tokens = kv.total_tokens().checked_add(growth).ok_or(Error::Overflow)?;
    let att_per_head = scratch.att.len() / cfg.heads;
    if tokens > att_per_head || scratch.q.len() < cfg.dim || scratch.k.len() < cfg.kv_dim() {
        return Err(Error::BufferTooSmall);
    }

    let head_dim = cfg.head_dim();
    let kv_mul = cfg.kv_mul();
    let inv_sqrt_head = inv_sqrt_f32(head_dim as f32);

    // Embedding row.
    let emb = gguf.tensor(b"token_embd.weight")?;
    check_2d(&emb, cfg.vocab_size, cfg.dim)?;
    let emb_bytes = gguf.tensor_bytes(&emb)?;
    let row_len = emb.row_bytes(cfg.dim).ok_or(Error::TensorOverflow)?;
    quant::dequantize_row(
        emb.dtype,
        &emb_bytes[token * row_len..(token + 1) * row_len],
        cfg.dim,
        scratch.x,
    )?;

    // One logical token spans all layers. The zone length is a token count,
    // so it advances once here rather than once per layer.
    kv.begin_token(zone)?;

    let mut name_buf = [0u8; 64];
    for layer in 0..cfg.layers {
        let norm_name = layer_name(&mut name_buf, layer, b"attn_norm.weight")?;
        let w = gguf.tensor(norm_name)?;
        let bytes = gguf.tensor_bytes(&w)?;
        rmsnorm(
            scratch.x,
            bytes,
            w.dtype,
            scratch.norm,
            scratch.xb,
            cfg.rms_eps,
        )?;

        matvec(
            gguf,
            layer_name(&mut name_buf, layer, b"attn_q.weight")?,
            cfg.dim,
            cfg.dim,
            scratch.xb,
            scratch.q,
            caps,
        )?;
        matvec(
            gguf,
            layer_name(&mut name_buf, layer, b"attn_k.weight")?,
            cfg.kv_dim(),
            cfg.dim,
            scratch.xb,
            scratch.k,
            caps,
        )?;
        matvec(
            gguf,
            layer_name(&mut name_buf, layer, b"attn_v.weight")?,
            cfg.kv_dim(),
            cfg.dim,
            scratch.xb,
            scratch.v,
            caps,
        )?;

        // Qwen2 exports carry nonzero q/k/v biases; llama.cpp applies them.
        let q_bias = layer_name(&mut name_buf, layer, b"attn_q.bias")?;
        add_bias(gguf, q_bias, scratch.q, scratch.norm)?;
        let k_bias = layer_name(&mut name_buf, layer, b"attn_k.bias")?;
        add_bias(gguf, k_bias, scratch.k, scratch.norm)?;
        let v_bias = layer_name(&mut name_buf, layer, b"attn_v.bias")?;
        add_bias(gguf, v_bias, scratch.v, scratch.norm)?;

        for h in 0..cfg.heads {
            rope.apply(scratch.q, h * head_dim, pos)?;
        }
        for h in 0..cfg.kv_heads {
            rope.apply(scratch.k, h * head_dim, pos)?;
        }
        kv.write_layer(zone, layer, scratch.k, scratch.v)?;

        let zones: [&ZoneBuf<'_>; 3] = [&kv.pinned, &kv.delta, &kv.ephemeral];
        debug_assert_eq!(tokens, kv.total_tokens());
        for h in 0..cfg.heads {
            let scores = &mut scratch.att[h * att_per_head..(h + 1) * att_per_head];
            let kv_head = h / kv_mul;
            let q_base = h * head_dim;
            let mut idx = 0usize;
            let mut max_score = f32::NEG_INFINITY;
            collect_rows(zones, layer, |k, _| {
                let kb = kv_head * head_dim;
                let dot = quant::dot_f32(
                    &scratch.q[q_base..q_base + head_dim],
                    &k[kb..kb + head_dim],
                    caps,
                )?;
                let score = dot * inv_sqrt_head;
                scores[idx] = score;
                idx += 1;
                if score > max_score {
                    max_score = score;
                }
                Ok(())
            })?;
            let mut sum = 0f32;
            for s in scores.iter_mut().take(idx) {
                *s = exp_f32(*s - max_score);
                sum += *s;
            }
            let inv_sum = 1.0 / sum;
            for s in scores.iter_mut().take(idx) {
                *s *= inv_sum;
            }
            for i in 0..head_dim {
                scratch.xb2[q_base + i] = 0.0;
            }
            idx = 0;
            collect_rows(zones, layer, |_, v| {
                let vb = kv_head * head_dim;
                let p = scores[idx];
                idx += 1;
                for i in 0..head_dim {
                    scratch.xb2[q_base + i] += p * v[vb + i];
                }
                Ok(())
            })?;
        }

        matvec(
            gguf,
            layer_name(&mut name_buf, layer, b"attn_output.weight")?,
            cfg.dim,
            cfg.dim,
            scratch.xb2,
            scratch.xb,
            caps,
        )?;
        for i in 0..cfg.dim {
            scratch.x[i] += scratch.xb[i];
        }

        let ffn_norm_name = layer_name(&mut name_buf, layer, b"ffn_norm.weight")?;
        let w = gguf.tensor(ffn_norm_name)?;
        let bytes = gguf.tensor_bytes(&w)?;
        rmsnorm(
            scratch.x,
            bytes,
            w.dtype,
            scratch.norm,
            scratch.xb,
            cfg.rms_eps,
        )?;

        matvec(
            gguf,
            layer_name(&mut name_buf, layer, b"ffn_gate.weight")?,
            cfg.hidden_dim,
            cfg.dim,
            scratch.xb,
            scratch.hb,
            caps,
        )?;
        matvec(
            gguf,
            layer_name(&mut name_buf, layer, b"ffn_up.weight")?,
            cfg.hidden_dim,
            cfg.dim,
            scratch.xb,
            scratch.hb2,
            caps,
        )?;
        for i in 0..cfg.hidden_dim {
            let g = scratch.hb[i];
            scratch.hb[i] = (g / (1.0 + exp_f32(-g))) * scratch.hb2[i];
        }
        matvec(
            gguf,
            layer_name(&mut name_buf, layer, b"ffn_down.weight")?,
            cfg.dim,
            cfg.hidden_dim,
            scratch.hb,
            scratch.xb,
            caps,
        )?;
        for i in 0..cfg.dim {
            scratch.x[i] += scratch.xb[i];
        }
    }

    let final_norm = gguf.tensor(b"output_norm.weight")?;
    let final_bytes = gguf.tensor_bytes(&final_norm)?;
    rmsnorm(
        scratch.x,
        final_bytes,
        final_norm.dtype,
        scratch.norm,
        scratch.xb,
        cfg.rms_eps,
    )?;
    let out_name: &[u8] = if gguf.tensor(b"output.weight").is_ok() {
        b"output.weight"
    } else {
        b"token_embd.weight"
    };
    matvec(
        gguf,
        out_name,
        cfg.vocab_size,
        cfg.dim,
        scratch.xb,
        scratch.logits,
        caps,
    )
}

/// Greedy argmax of finite, unmasked scores. Ties resolve to the lowest index.
pub fn argmax(logits: &[f32]) -> Result<usize, Error> {
    if logits.is_empty() {
        return Err(Error::BufferTooSmall);
    }
    let mut best = 0usize;
    for (i, &score) in logits.iter().enumerate() {
        if !score.is_finite() {
            return Err(Error::NonFiniteLogits);
        }
        if score > logits[best] {
            best = i;
        }
    }
    Ok(best)
}

/// Top-k indices into a caller buffer, ordered by descending logit.
/// Reject non-finite, unmasked scores before modifying any output.
pub fn top_k(logits: &[f32], k: usize, out: &mut [usize]) -> Result<usize, Error> {
    if k == 0 || out.len() < k || k > logits.len() {
        return Err(Error::BufferTooSmall);
    }
    if logits.iter().any(|score| !score.is_finite()) {
        return Err(Error::NonFiniteLogits);
    }
    for slot in out.iter_mut().take(k) {
        *slot = usize::MAX;
    }
    for (i, &v) in logits.iter().enumerate() {
        for s in 0..k {
            if out[s] == usize::MAX || v > logits[out[s]] || (v == logits[out[s]] && i < out[s]) {
                for t in (s + 1..k).rev() {
                    out[t] = out[t - 1];
                }
                out[s] = i;
                break;
            }
        }
    }
    Ok(k)
}
