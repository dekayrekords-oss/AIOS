//! Host-only tests: known-answer vectors, tiny in-memory GGUF fixtures and
//! adversarial corruption cases. Every buffer here is a `Vec` in the test
//! harness; the library under test still never allocates.

use crate::error::Error;
use crate::gguf::{
    Arch, GgmlType, Gguf, DEFAULT_ALIGNMENT, DEFAULT_CONTEXT_LEN, TYPE_ARRAY, TYPE_F32,
    TYPE_STRING, TYPE_U32,
};
use crate::kv::{KvCache, Zone};
use crate::model::{argmax, build_rope, forward, prompt_capacity, top_k, ScratchLayout};
use crate::quant::{dequantize_row, f16_to_f32, matvec, CpuCaps, Kernel};
use crate::Tokenizer;

// ---------------------------------------------------------------------------
// Tiny GGUF writer (test-only). Produces well-formed v3 images without files.
// ---------------------------------------------------------------------------

struct Writer {
    bytes: Vec<u8>,
}

impl Writer {
    fn new() -> Self {
        Self { bytes: Vec::new() }
    }

    fn u32(&mut self, v: u32) {
        self.bytes.extend_from_slice(&v.to_le_bytes());
    }

    fn u64(&mut self, v: u64) {
        self.bytes.extend_from_slice(&v.to_le_bytes());
    }

    fn f32(&mut self, v: f32) {
        self.bytes.extend_from_slice(&v.to_le_bytes());
    }

    fn str(&mut self, s: &[u8]) {
        self.u64(s.len() as u64);
        self.bytes.extend_from_slice(s);
    }

    fn pad(&mut self, align: usize) {
        while self.bytes.len() % align != 0 {
            self.bytes.push(0);
        }
    }
}

fn kv_str(w: &mut Writer, key: &[u8], value: &[u8]) {
    w.str(key);
    w.u32(TYPE_STRING);
    w.str(value);
}

fn kv_u32(w: &mut Writer, key: &[u8], value: u32) {
    w.str(key);
    w.u32(TYPE_U32);
    w.u32(value);
}

fn kv_f32(w: &mut Writer, key: &[u8], value: f32) {
    w.str(key);
    w.u32(TYPE_F32);
    w.f32(value);
}

fn kv_str_array(w: &mut Writer, key: &[u8], values: &[&[u8]]) {
    w.str(key);
    w.u32(TYPE_ARRAY);
    w.u32(TYPE_STRING);
    w.u64(values.len() as u64);
    for v in values {
        w.str(v);
    }
}

fn kv_f32_array(w: &mut Writer, key: &[u8], values: &[f32]) {
    w.str(key);
    w.u32(TYPE_ARRAY);
    w.u32(TYPE_F32);
    w.u64(values.len() as u64);
    for v in values {
        w.f32(*v);
    }
}

struct TensorSpec<'a> {
    name: &'a [u8],
    dims: &'a [u64],
    dtype: u32,
    data: Vec<u8>,
    /// Used only by the adversarial out-of-bounds fixture.
    offset_override: Option<u64>,
}

/// Assemble a GGUF v3 image: header, metadata, tensor descriptors, padding,
/// then the data section. Tensor offsets are relative to the data section.
fn assemble(
    kv_count: u64,
    write_kvs: impl FnOnce(&mut Writer),
    tensors: &[TensorSpec<'_>],
) -> Vec<u8> {
    let mut data = Vec::new();
    let mut offsets = Vec::new();
    for t in tensors {
        while data.len() % DEFAULT_ALIGNMENT as usize != 0 {
            data.push(0);
        }
        offsets.push(t.offset_override.unwrap_or(data.len() as u64));
        data.extend_from_slice(&t.data);
    }

    let mut h = Writer::new();
    h.bytes.extend_from_slice(b"GGUF");
    h.u32(3);
    h.u64(tensors.len() as u64);
    h.u64(kv_count);
    write_kvs(&mut h);
    for (t, off) in tensors.iter().zip(offsets) {
        h.str(t.name);
        h.u32(t.dims.len() as u32);
        for &d in t.dims {
            h.u64(d);
        }
        h.u32(t.dtype);
        h.u64(off);
    }
    h.pad(DEFAULT_ALIGNMENT as usize);
    h.bytes.extend_from_slice(&data);
    h.bytes
}

fn standard_kvs(w: &mut Writer) {
    kv_str(w, b"general.architecture", b"llama");
    kv_str(w, b"general.name", b"tiny");
    kv_u32(w, b"general.alignment", DEFAULT_ALIGNMENT);
    kv_u32(w, b"llama.dimension", 4);
    kv_u32(w, b"llama.feed_forward_length", 8);
    kv_u32(w, b"llama.block_count", 1);
    kv_u32(w, b"llama.attention.head_count", 2);
    kv_u32(w, b"llama.attention.head_count_kv", 1);
    kv_u32(w, b"llama.vocab_size", 4);
    kv_f32(w, b"llama.rope.freq_base", 10_000.0);
    kv_f32(w, b"llama.attention.layer_norm_rms_epsilon", 1e-5);
}

const KV_COUNT: u64 = 11;

fn f32_blob(values: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(values.len() * 4);
    for v in values {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out
}

/// A one-layer, vocab-4, dim-4 model. All attention/FFN weights are zero so
/// the residual stream stays equal to the embedding; `output_norm` and the
/// output projection are configurable to give a hand-checkable result.
fn tiny_model(output_norm: [f32; 4], identity_output: bool) -> Vec<u8> {
    let zeros_dim = vec![0.0f32; 4];
    let zeros_hidden = vec![0.0f32; 8];
    let mut emb = vec![0.0f32; 16];
    emb[4..8].copy_from_slice(&[1.0, 0.0, 0.0, 0.0]); // token 1 -> [1,0,0,0]
    let mut out_w = vec![0.0f32; 16];
    if identity_output {
        for i in 0..4 {
            out_w[i * 4 + i] = 1.0;
        }
    }
    let f32t = |name: &'static [u8], dims: &'static [u64], vals: Vec<f32>| TensorSpec {
        name,
        dims,
        dtype: 0,
        data: f32_blob(&vals),
        offset_override: None,
    };
    assemble(
        KV_COUNT,
        standard_kvs,
        &[
            f32t(b"token_embd.weight", &[4, 4], emb),
            f32t(b"blk.0.attn_norm.weight", &[4], zeros_dim.clone()),
            f32t(b"blk.0.attn_q.weight", &[4, 4], vec![0.0; 16]),
            f32t(b"blk.0.attn_k.weight", &[4, 2], vec![0.0; 8]),
            f32t(b"blk.0.attn_v.weight", &[4, 2], vec![0.0; 8]),
            f32t(b"blk.0.attn_output.weight", &[4, 4], vec![0.0; 16]),
            f32t(b"blk.0.ffn_norm.weight", &[4], zeros_dim.clone()),
            f32t(b"blk.0.ffn_gate.weight", &[4, 8], zeros_hidden.clone()),
            f32t(b"blk.0.ffn_up.weight", &[4, 8], zeros_hidden.clone()),
            f32t(b"blk.0.ffn_down.weight", &[8, 4], vec![0.0; 32]),
            f32t(b"output_norm.weight", &[4], output_norm.to_vec()),
            f32t(b"output.weight", &[4, 4], out_w),
        ],
    )
}

/// Same one-layer shape as `tiny_model`, but with Qwen2-style attention bias
/// tensors. Only the first V bias element is nonzero.
fn tiny_model_with_v_bias(v0: f32) -> Vec<u8> {
    let f32t = |name: &'static [u8], dims: &'static [u64], vals: Vec<f32>| TensorSpec {
        name,
        dims,
        dtype: 0,
        data: f32_blob(&vals),
        offset_override: None,
    };
    let mut out_w = vec![0.0f32; 16];
    for i in 0..4 {
        out_w[i * 4 + i] = 1.0;
    }
    assemble(
        KV_COUNT,
        standard_kvs,
        &[
            f32t(b"token_embd.weight", &[4, 4], {
                let mut emb = vec![0.0f32; 16];
                emb[4..8].copy_from_slice(&[1.0, 0.0, 0.0, 0.0]);
                emb
            }),
            f32t(b"blk.0.attn_norm.weight", &[4], vec![0.0; 4]),
            f32t(b"blk.0.attn_q.weight", &[4, 4], vec![0.0; 16]),
            f32t(b"blk.0.attn_k.weight", &[4, 2], vec![0.0; 8]),
            f32t(b"blk.0.attn_v.weight", &[4, 2], vec![0.0; 8]),
            f32t(b"blk.0.attn_q.bias", &[4], vec![0.0; 4]),
            f32t(b"blk.0.attn_k.bias", &[2], vec![0.0; 2]),
            f32t(b"blk.0.attn_v.bias", &[2], vec![v0, 0.0]),
            f32t(b"blk.0.attn_output.weight", &[4, 4], out_w),
            f32t(b"blk.0.ffn_norm.weight", &[4], vec![0.0; 4]),
            f32t(b"blk.0.ffn_gate.weight", &[4, 8], vec![0.0; 32]),
            f32t(b"blk.0.ffn_up.weight", &[4, 8], vec![0.0; 32]),
            f32t(b"blk.0.ffn_down.weight", &[8, 4], vec![0.0; 32]),
            f32t(b"output_norm.weight", &[4], vec![1.0; 4]),
            f32t(b"output.weight", &[4, 4], {
                let mut out = vec![0.0f32; 16];
                for i in 0..4 {
                    out[i * 4 + i] = 1.0;
                }
                out
            }),
        ],
    )
}

/// Like `standard_kvs`, but sized so K-quant superblocks (256 elements) fit
/// the inner dimension. `kv_dim` is deliberately only 128 to exercise the
/// parser's innermost-dimension block alignment rule.
fn mixed_kvs(w: &mut Writer) {
    kv_str(w, b"general.architecture", b"llama");
    kv_str(w, b"general.name", b"mixed-k-quants");
    kv_u32(w, b"general.alignment", DEFAULT_ALIGNMENT);
    kv_u32(w, b"llama.dimension", 256);
    kv_u32(w, b"llama.feed_forward_length", 256);
    kv_u32(w, b"llama.block_count", 1);
    kv_u32(w, b"llama.attention.head_count", 2);
    kv_u32(w, b"llama.attention.head_count_kv", 1); // kv_dim = 128
    kv_u32(w, b"llama.vocab_size", 256);
    kv_f32(w, b"llama.rope.freq_base", 10_000.0);
    kv_f32(w, b"llama.attention.layer_norm_rms_epsilon", 1e-5);
}

/// A one-layer model that stores different tensors as Q4_K, Q5_K and Q6_K —
/// the mix found in a real Q4_K_M file. Every quantized byte is zero, so the
/// dequantized weights and therefore all logits are exactly zero.
fn mixed_quant_model() -> Vec<u8> {
    let qt = |name: &'static [u8], dims: &'static [u64], ty: GgmlType, rows: usize| TensorSpec {
        name,
        dims,
        dtype: ty as u32,
        data: vec![0u8; rows * ty.block_bytes()],
        offset_override: None,
    };
    let ft = |name: &'static [u8], dims: &'static [u64], n: usize| TensorSpec {
        name,
        dims,
        dtype: GgmlType::F32 as u32,
        data: vec![0u8; n * 4],
        offset_override: None,
    };
    assemble(
        KV_COUNT,
        mixed_kvs,
        &[
            qt(b"token_embd.weight", &[256, 256], GgmlType::Q4_K, 256),
            ft(b"blk.0.attn_norm.weight", &[256], 256),
            qt(b"blk.0.attn_q.weight", &[256, 256], GgmlType::Q5_K, 256),
            qt(b"blk.0.attn_k.weight", &[256, 128], GgmlType::Q6_K, 128),
            qt(b"blk.0.attn_v.weight", &[256, 128], GgmlType::Q4_K, 128),
            qt(
                b"blk.0.attn_output.weight",
                &[256, 256],
                GgmlType::Q5_K,
                256,
            ),
            ft(b"blk.0.ffn_norm.weight", &[256], 256),
            qt(b"blk.0.ffn_gate.weight", &[256, 256], GgmlType::Q6_K, 256),
            qt(b"blk.0.ffn_up.weight", &[256, 256], GgmlType::Q4_K, 256),
            qt(b"blk.0.ffn_down.weight", &[256, 256], GgmlType::Q5_K, 256),
            ft(b"output_norm.weight", &[256], 256),
            qt(b"output.weight", &[256, 256], GgmlType::Q6_K, 256),
        ],
    )
}

// ---------------------------------------------------------------------------
// Dequant known-answer vectors.
// ---------------------------------------------------------------------------

#[test]
fn f16_known_answers() {
    assert_eq!(f16_to_f32(0x0000), 0.0);
    assert_eq!(f16_to_f32(0x3C00), 1.0);
    assert_eq!(f16_to_f32(0x4000), 2.0);
    assert_eq!(f16_to_f32(0xBC00), -1.0);
    assert!(f16_to_f32(0x8000).is_sign_negative());
    assert!((f16_to_f32(0x0001) - 5.960_464_477_539_063e-8).abs() < 1e-15);
    assert!(f16_to_f32(0x7C00).is_infinite());
    assert!(f16_to_f32(0xFC00).is_infinite() && f16_to_f32(0xFC00).is_sign_negative());
    assert!(f16_to_f32(0x7E00).is_nan());
}

#[test]
fn q4_0_known_answer() {
    let mut block = [0u8; 18];
    block[..2].copy_from_slice(&0x3C00u16.to_le_bytes()); // d = 1
    for b in block[2..].iter_mut() {
        *b = 0x99; // both nibbles = 9 -> (9 - 8) * 1 = 1
    }
    let mut out = [0f32; 32];
    dequantize_row(GgmlType::Q4_0, &block, 32, &mut out).unwrap();
    assert!(out.iter().all(|v| *v == 1.0), "{out:?}");

    for b in block[2..].iter_mut() {
        *b = 0x88; // nibble 8 -> 0
    }
    dequantize_row(GgmlType::Q4_0, &block, 32, &mut out).unwrap();
    assert!(out.iter().all(|v| *v == 0.0), "{out:?}");
}

#[test]
fn q8_0_known_answer() {
    let mut block = [0u8; 34];
    block[..2].copy_from_slice(&0x3C00u16.to_le_bytes()); // d = 1
    for j in 0..32 {
        block[2 + j] = j as u8;
    }
    let mut out = [0f32; 32];
    dequantize_row(GgmlType::Q8_0, &block, 32, &mut out).unwrap();
    for (j, v) in out.iter().enumerate() {
        assert_eq!(*v, j as f32, "element {j}");
    }
}

#[test]
fn q5_0_known_answer() {
    let mut block = [0u8; 22];
    block[..2].copy_from_slice(&0x3C00u16.to_le_bytes()); // d = 1
                                                          // qh bit 0 sets element 0's high bit; qh bit 16 sets element 16's.
    block[2..6].copy_from_slice(&0x0001_0001u32.to_le_bytes());
    block[6] = 0x10; // qs[0]: low nibble 0, high nibble 1
    block[7] = 0x21; // qs[1]: low nibble 1, high nibble 2
    let mut out = [0f32; 32];
    dequantize_row(GgmlType::Q5_0, &block, 32, &mut out).unwrap();
    assert_eq!(out[0], 0.0, "out[0] = {}", out[0]); // (0 | 16) - 16
    assert_eq!(out[16], 1.0, "out[16] = {}", out[16]); // (1 | 16) - 16
    assert_eq!(out[1], -15.0, "out[1] = {}", out[1]); // 1 - 16
    assert_eq!(out[17], -14.0, "out[17] = {}", out[17]); // 2 - 16
    assert!(out[2..16].iter().all(|v| *v == -16.0), "{out:?}");
    assert!(out[18..].iter().all(|v| *v == -16.0), "{out:?}");
}

#[test]
fn q4_k_known_answer() {
    let mut block = [0u8; 144];
    block[..2].copy_from_slice(&0x3C00u16.to_le_bytes()); // d = 1
    block[2..4].copy_from_slice(&0x3800u16.to_le_bytes()); // dmin = 0.5
                                                           // Scales: sub-blocks (s,m) = (1,5), (2,6), (3,7), (4,8).
    block[4..8].copy_from_slice(&[1, 2, 3, 4]);
    block[8..12].copy_from_slice(&[5, 6, 7, 8]);
    for q in block[16..].iter_mut() {
        *q = 0x21; // low nibble 1, high nibble 2
    }
    let mut out = [0f32; 256];
    dequantize_row(GgmlType::Q4_K, &block, 256, &mut out).unwrap();
    // Group 0 low: 1*1*1 - 0.5*5 = -1.5; high: 1*2*2 - 0.5*6 = 1.0.
    assert!((out[0] + 1.5).abs() < 1e-6, "out[0] = {}", out[0]);
    assert!((out[32] - 1.0).abs() < 1e-6, "out[32] = {}", out[32]);
    // Group 1: 1*3*1 - 0.5*7 = -0.5, and 1*4*2 - 0.5*8 = 4.0.
    assert!((out[64] + 0.5).abs() < 1e-6, "out[64] = {}", out[64]);
    assert!((out[96] - 4.0).abs() < 1e-6, "out[96] = {}", out[96]);
}

#[test]
fn q5_k_known_answer() {
    let mut block = [0u8; 176];
    block[..2].copy_from_slice(&0x3C00u16.to_le_bytes()); // d = 1
    block[2..4].copy_from_slice(&0x3800u16.to_le_bytes()); // dmin = 0.5
                                                           // Packed scales: all eight sub-blocks get (s,m) = (1,5),(2,6),(3,7),(4,8).
    block[4..8].copy_from_slice(&[1, 2, 3, 4]);
    block[8..12].copy_from_slice(&[5, 6, 7, 8]);
    block[12..16].copy_from_slice(&[0x51, 0x62, 0x73, 0x84]);
    // qh[16..48] holds one high bit per element, indexed by l % 32 with the
    // mask rotating (1/2, 4/8, 16/32, 64/128) across the four 64-groups.
    // 0xff sets every 32nd element's high bit: 0,32,64,...,224.
    block[16] = 0xff;
    // qs[48..176]: low nibble 1, high nibble 2.
    for q in block[48..].iter_mut() {
        *q = 0x21;
    }
    let mut out = [0f32; 256];
    dequantize_row(GgmlType::Q5_K, &block, 256, &mut out).unwrap();

    // Group 0: d1=1,m1=2.5 and d2=2,m2=3. High bit adds 16*d to each.
    assert_eq!(out[0], 14.5, "out[0] = {}", out[0]);
    assert_eq!(out[32], 33.0, "out[32] = {}", out[32]);
    assert_eq!(out[1], -1.5, "out[1] = {}", out[1]);
    // Group 1 uses the 4/8 masks: d1=3,m1=3.5 and d2=4,m2=4.
    assert_eq!(out[64], 47.5, "out[64] = {}", out[64]);
    assert_eq!(out[96], 68.0, "out[96] = {}", out[96]);
    assert_eq!(out[65], -0.5, "out[65] = {}", out[65]);
    // Groups 2 and 3 repeat the scales with the 16/32 and 64/128 masks.
    assert_eq!(out[128], 14.5, "out[128] = {}", out[128]);
    assert_eq!(out[160], 33.0, "out[160] = {}", out[160]);
    assert_eq!(out[192], 47.5, "out[192] = {}", out[192]);
    assert_eq!(out[224], 68.0, "out[224] = {}", out[224]);
}

#[test]
fn q6_k_known_answer() {
    let mut block = [0u8; 210];
    // ql[0..128], qh[128..192], scales[192..208], d at 208.
    for q in block[..128].iter_mut() {
        *q = 0x21; // low nibble 1, high nibble 2
    }
    block[128] = 0x55; // upper two bits = 01 for each of the four fields
                       // i8 scales 1..=4 have the same byte pattern as u8.
    let scales: [u8; 8] = [1, 2, 3, 4, 1, 2, 3, 4];
    block[192..200].copy_from_slice(&scales);
    block[200..208].copy_from_slice(&scales);
    block[208..210].copy_from_slice(&0x3C00u16.to_le_bytes()); // d = 1

    let mut out = [0f32; 256];
    dequantize_row(GgmlType::Q6_K, &block, 256, &mut out).unwrap();

    // l=0, is=0: q1 = (1|16)-32 = -15 @ sc[0]=1; q2 = -15 @ sc[2]=3;
    // q3 = (2|16)-32 = -14 @ sc[4]=1; q4 = -14 @ sc[6]=3.
    assert_eq!(out[0], -15.0, "out[0] = {}", out[0]);
    assert_eq!(out[32], -45.0, "out[32] = {}", out[32]);
    assert_eq!(out[64], -14.0, "out[64] = {}", out[64]);
    assert_eq!(out[96], -42.0, "out[96] = {}", out[96]);
    // l=16, is=1 with qh[16]=0: raw quants -31/-31/-30/-30.
    assert_eq!(out[16], -62.0, "out[16] = {}", out[16]);
    assert_eq!(out[48], -124.0, "out[48] = {}", out[48]);
    assert_eq!(out[80], -60.0, "out[80] = {}", out[80]);
    assert_eq!(out[112], -120.0, "out[112] = {}", out[112]);
    // Second 128-group: qh[32]=0, scales repeat.
    assert_eq!(out[128], -31.0, "out[128] = {}", out[128]);
    assert_eq!(out[160], -93.0, "out[160] = {}", out[160]);
    assert_eq!(out[192], -30.0, "out[192] = {}", out[192]);
    assert_eq!(out[224], -90.0, "out[224] = {}", out[224]);
}

#[test]
fn dequant_rejects_short_and_misshaped_input() {
    let mut out = [0f32; 32];
    assert_eq!(
        dequantize_row(GgmlType::Q4_0, &[0u8; 17], 32, &mut out),
        Err(Error::Truncated)
    );
    assert_eq!(
        dequantize_row(GgmlType::Q4_0, &[0u8; 18], 31, &mut out),
        Err(Error::ShapeMismatch)
    );
    assert_eq!(
        dequantize_row(GgmlType::F32, &[0u8; 128], 32, &mut [0f32; 4]),
        Err(Error::BufferTooSmall)
    );
}

#[test]
fn matvec_scalar_known_answer_and_dispatch_seam() {
    let mut weights = vec![0u8; 2 * 18];
    weights[..2].copy_from_slice(&0x3C00u16.to_le_bytes());
    for b in weights[2..18].iter_mut() {
        *b = 0x99; // row 0: all weights 1
    }
    weights[18..20].copy_from_slice(&0x3C00u16.to_le_bytes());
    for b in weights[20..36].iter_mut() {
        *b = 0x88; // row 1: all weights 0
    }
    let x = [1f32; 32];
    let mut y = [0f32; 2];
    matvec(&weights, GgmlType::Q4_0, 2, 32, &x, &mut y, CpuCaps::SCALAR).unwrap();
    assert_eq!(y, [32.0, 0.0], "{y:?}");

    // Caps mirror SYS_CPU_FEATURES: bit 1 is SSSE3 (unused here), bit 2 is
    // SSE4.1, bits 4+5 are AVX2+F16C. Only tracked bits round-trip.
    assert_eq!(CpuCaps::SCALAR.bits(), 0);
    assert_eq!(
        CpuCaps::from_bits(
            crate::quant::FEATURE_SSE2 | crate::quant::FEATURE_SSSE3 | crate::quant::FEATURE_SSE41
        )
        .bits(),
        crate::quant::FEATURE_SSE2 | crate::quant::FEATURE_SSE41
    );
    #[cfg(target_arch = "x86_64")]
    {
        assert_eq!(selected_kernel_bits(0), Kernel::Scalar);
        assert_eq!(
            selected_kernel_bits(crate::quant::FEATURE_SSE2),
            Kernel::Sse2
        );
        assert_eq!(
            selected_kernel_bits(crate::quant::FEATURE_SSE2 | crate::quant::FEATURE_SSE41),
            Kernel::Sse41
        );
    }
    #[cfg(not(target_arch = "x86_64"))]
    assert_eq!(selected_kernel_bits(u64::MAX), Kernel::Scalar);
}

fn selected_kernel_bits(bits: u64) -> Kernel {
    crate::quant::selected_kernel(CpuCaps::from_bits(bits))
}

// ---------------------------------------------------------------------------
// SIMD kernels vs scalar, on deterministic random blocks.
// ---------------------------------------------------------------------------

#[cfg(target_arch = "x86_64")]
struct Rng(u64);

#[cfg(target_arch = "x86_64")]
impl Rng {
    fn next_u32(&mut self) -> u32 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x as u32
    }

    fn bytes(&mut self, n: usize) -> Vec<u8> {
        let mut v = Vec::with_capacity(n);
        while v.len() < n {
            v.extend_from_slice(&self.next_u32().to_le_bytes());
        }
        v.truncate(n);
        v
    }

    /// Uniform-ish floats in [-1, 1) with an exact f32 representation.
    fn floats(&mut self, n: usize) -> Vec<f32> {
        (0..n)
            .map(|_| (self.next_u32() % 2001) as f32 / 1000.0 - 1.0)
            .collect()
    }
}

/// Every vector block kernel must produce exactly the scalar f32 bits.
#[cfg(target_arch = "x86_64")]
#[test]
fn simd_dequant_is_bit_exact_vs_scalar() {
    use crate::quant::{dequantize_row_sse2, dequantize_row_sse41};
    if !is_x86_feature_detected!("sse4.1") {
        return;
    }
    let mut rng = Rng(0x5eed_1234_5678_9abc);
    for ty in [
        GgmlType::Q4_0,
        GgmlType::Q5_0,
        GgmlType::Q8_0,
        GgmlType::Q4_K,
        GgmlType::Q5_K,
        GgmlType::Q6_K,
        GgmlType::F16,
    ] {
        let n = ty.block_size() * 4;
        let src = rng.bytes(ty.row_bytes(n).unwrap());
        let mut scalar = vec![0f32; n];
        let mut sse2 = vec![0f32; n];
        let mut sse41 = vec![0f32; n];
        dequantize_row(ty, &src, n, &mut scalar).unwrap();
        dequantize_row_sse2(ty, &src, n, &mut sse2).unwrap();
        dequantize_row_sse41(ty, &src, n, &mut sse41).unwrap();
        for i in 0..n {
            assert_eq!(
                sse2[i].to_bits(),
                scalar[i].to_bits(),
                "{ty:?} sse2[{i}]: {} != {}",
                sse2[i],
                scalar[i]
            );
            assert_eq!(
                sse41[i].to_bits(),
                scalar[i].to_bits(),
                "{ty:?} sse41[{i}]: {} != {}",
                sse41[i],
                scalar[i]
            );
        }
    }
}

/// SIMD sums in four accumulators instead of left-to-right; the difference is
/// bounded by 1e-4 relative (plus a 1e-5 absolute floor) on random blocks.
#[cfg(target_arch = "x86_64")]
#[test]
fn simd_matvec_matches_scalar_within_stated_epsilon() {
    const EPS: f32 = 1e-4;
    const ABS: f32 = 1e-5;
    if !is_x86_feature_detected!("sse4.1") {
        return;
    }
    let mut rng = Rng(0xdead_beef_cafe_f00d);
    for ty in [
        GgmlType::Q4_0,
        GgmlType::Q5_0,
        GgmlType::Q8_0,
        GgmlType::Q4_K,
        GgmlType::Q5_K,
        GgmlType::Q6_K,
    ] {
        let (rows, cols) = (3usize, 512usize);
        let mut weights = rng.bytes(rows * ty.row_bytes(cols).unwrap());
        // Random scale bytes could be NaN/Inf; keep the dot finite so the
        // epsilon comparison measures accumulation order, not NaN payloads.
        let bb = ty.block_bytes();
        let blocks = rows * (cols / ty.block_size());
        for b in 0..blocks {
            let base = b * bb;
            let d_off = if ty == GgmlType::Q6_K { 208 } else { 0 };
            weights[base + d_off..base + d_off + 2].copy_from_slice(&0x3C00u16.to_le_bytes());
            if matches!(ty, GgmlType::Q4_K | GgmlType::Q5_K) {
                weights[base + 2..base + 4].copy_from_slice(&0x3800u16.to_le_bytes());
            }
        }
        let x = rng.floats(cols);
        let mut scalar = vec![0f32; rows];
        let mut sse2 = vec![0f32; rows];
        let mut sse41 = vec![0f32; rows];
        matvec(&weights, ty, rows, cols, &x, &mut scalar, CpuCaps::SCALAR).unwrap();
        matvec(&weights, ty, rows, cols, &x, &mut sse2, CpuCaps::SSE2).unwrap();
        matvec(&weights, ty, rows, cols, &x, &mut sse41, CpuCaps::SSE41).unwrap();
        for r in 0..rows {
            let bound = EPS * scalar[r].abs().max(1.0) + ABS;
            assert!(
                (sse2[r] - scalar[r]).abs() <= bound,
                "{ty:?} row {r}: sse2 {} vs scalar {} (bound {bound})",
                sse2[r],
                scalar[r]
            );
            assert!(
                (sse41[r] - scalar[r]).abs() <= bound,
                "{ty:?} row {r}: sse41 {} vs scalar {} (bound {bound})",
                sse41[r],
                scalar[r]
            );
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[test]
fn simd_dot_matches_scalar_including_tail() {
    if !is_x86_feature_detected!("sse4.1") {
        return;
    }
    let mut rng = Rng(0x0123_4567_89ab_cdef);
    for n in [1usize, 3, 4, 17, 64, 131] {
        let a = rng.floats(n);
        let b = rng.floats(n + 5);
        let scalar = crate::quant::dot_f32(&a, &b, CpuCaps::SCALAR).unwrap();
        let sse2 = crate::quant::dot_f32(&a, &b, CpuCaps::SSE2).unwrap();
        let sse41 = crate::quant::dot_f32(&a, &b, CpuCaps::SSE41).unwrap();
        let bound = 1e-5 * scalar.abs().max(1.0) + 1e-6;
        assert!((sse2 - scalar).abs() <= bound, "n={n}: {sse2} vs {scalar}");
        assert!(
            (sse41 - scalar).abs() <= bound,
            "n={n}: {sse41} vs {scalar}"
        );
    }
    assert_eq!(
        crate::quant::dot_f32(&[1.0, 2.0], &[1.0], CpuCaps::SSE2),
        Err(Error::BufferTooSmall)
    );
}

// ---------------------------------------------------------------------------
// GGUF parsing, including adversarial images.
// ---------------------------------------------------------------------------

#[test]
fn parses_header_config_and_tensor_bytes() {
    let bytes = tiny_model([0.0; 4], false);
    let gguf = Gguf::parse(&bytes).unwrap();
    assert_eq!(gguf.version, 3);
    assert_eq!(gguf.tensor_count, 12);
    let cfg = gguf.config().unwrap();
    assert_eq!(cfg.arch, Arch::Llama);
    assert_eq!(cfg.dim, 4);
    assert_eq!(cfg.hidden_dim, 8);
    assert_eq!(cfg.layers, 1);
    assert_eq!(cfg.heads, 2);
    assert_eq!(cfg.kv_heads, 1);
    assert_eq!(cfg.vocab_size, 4);
    assert_eq!(cfg.head_dim(), 2);
    assert_eq!(cfg.kv_dim(), 2);
    assert_eq!(gguf.data_offset() % DEFAULT_ALIGNMENT as usize, 0);
    assert!(gguf.data_len() > 0);

    let emb = gguf.tensor(b"token_embd.weight").unwrap();
    assert_eq!(emb.dtype, GgmlType::F32);
    let raw = gguf.tensor_bytes(&emb).unwrap();
    assert_eq!(raw.len(), 64); // 4 rows x 4 cols x 4 bytes
    let first = f32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]);
    assert_eq!(first, 0.0);
    let row1 = f32::from_le_bytes([raw[16], raw[17], raw[18], raw[19]]);
    assert_eq!(row1, 1.0);
    assert_eq!(
        gguf.tensor(b"missing.weight").unwrap_err(),
        Error::TensorNotFound
    );
}

#[test]
fn rejects_bad_magic_version_and_truncation() {
    let good = tiny_model([0.0; 4], false);
    let mut bad = good.clone();
    bad[0] = b'X';
    assert_eq!(Gguf::parse(&bad).unwrap_err(), Error::BadMagic);

    let mut bad = good.clone();
    bad[4..8].copy_from_slice(&2u32.to_le_bytes());
    assert_eq!(Gguf::parse(&bad).unwrap_err(), Error::UnsupportedVersion(2));

    assert_eq!(Gguf::parse(&good[..10]).unwrap_err(), Error::Truncated);
    assert_eq!(Gguf::parse(&good[..32]).unwrap_err(), Error::Truncated);
}

#[test]
fn rejects_unknown_tensor_type_and_out_of_bounds_offset() {
    let t = |dtype: u32, offset: u64| TensorSpec {
        name: b"bad.weight",
        dims: &[1, 1],
        dtype,
        data: vec![0u8; 4],
        offset_override: Some(offset),
    };
    let bad = assemble(KV_COUNT, standard_kvs, &[t(99, 0)]);
    assert_eq!(
        Gguf::parse(&bad).unwrap_err(),
        Error::UnsupportedGgmlType(99)
    );

    let bad = assemble(KV_COUNT, standard_kvs, &[t(0, 0xFFFF)]);
    assert_eq!(Gguf::parse(&bad).unwrap_err(), Error::TensorOutOfBounds);
}

#[test]
fn canonical_quant_tags_and_innermost_block_alignment() {
    assert_eq!(GgmlType::from_tag(6), Some(GgmlType::Q5_0));
    assert_eq!(GgmlType::from_tag(8), Some(GgmlType::Q8_0));
    assert_eq!(GgmlType::from_tag(12), Some(GgmlType::Q4_K));
    assert_eq!(GgmlType::from_tag(13), Some(GgmlType::Q5_K));
    assert_eq!(GgmlType::from_tag(14), Some(GgmlType::Q6_K));

    // The inner (quantized) dimension is 256-aligned; the outer one is not.
    let ok = assemble(
        KV_COUNT,
        standard_kvs,
        &[TensorSpec {
            name: b"q.weight",
            dims: &[256, 3],
            dtype: GgmlType::Q4_K as u32,
            data: vec![0u8; 3 * 144],
            offset_override: None,
        }],
    );
    assert!(Gguf::parse(&ok).is_ok());

    let bad = assemble(
        KV_COUNT,
        standard_kvs,
        &[TensorSpec {
            name: b"q.weight",
            dims: &[255, 4],
            dtype: GgmlType::Q4_K as u32,
            data: vec![0u8; 4 * 144],
            offset_override: None,
        }],
    );
    assert_eq!(Gguf::parse(&bad).unwrap_err(), Error::TensorOverflow);
}

#[test]
fn rejects_duplicate_keys_and_nested_arrays() {
    let dup = assemble(
        2,
        |w| {
            kv_str(w, b"general.architecture", b"llama");
            kv_str(w, b"general.architecture", b"qwen2");
        },
        &[],
    );
    assert_eq!(Gguf::parse(&dup).unwrap_err(), Error::DuplicateKey);

    let nested = assemble(
        1,
        |w| {
            w.str(b"C");
            w.u32(TYPE_ARRAY);
            w.u32(TYPE_ARRAY);
            w.u64(1);
        },
        &[],
    );
    assert_eq!(Gguf::parse(&nested).unwrap_err(), Error::NestedArray);
}

#[test]
fn qwen2_config_uses_embedding_length_and_token_array_vocab() {
    let bytes = assemble(
        9,
        |w| {
            kv_str(w, b"general.architecture", b"qwen2");
            kv_u32(w, b"general.alignment", DEFAULT_ALIGNMENT);
            kv_u32(w, b"qwen2.embedding_length", 4);
            kv_u32(w, b"qwen2.feed_forward_length", 8);
            kv_u32(w, b"qwen2.block_count", 1);
            kv_u32(w, b"qwen2.attention.head_count", 2);
            kv_u32(w, b"qwen2.attention.head_count_kv", 1);
            kv_f32(w, b"qwen2.rope.freq_base", 10_000.0);
            kv_str_array(w, b"tokenizer.ggml.tokens", &[b"a", b"b", b"c", b"d"]);
        },
        &[],
    );
    let gguf = Gguf::parse(&bytes).unwrap();
    let cfg = gguf.config().unwrap();
    assert_eq!(cfg.arch, Arch::Qwen2);
    assert_eq!(cfg.dim, 4);
    assert_eq!(cfg.vocab_size, 4);
}

#[test]
fn validates_model_geometry_before_use() {
    let bytes = assemble(
        9,
        |w| {
            kv_str(w, b"general.architecture", b"llama");
            kv_u32(w, b"general.alignment", DEFAULT_ALIGNMENT);
            kv_u32(w, b"llama.dimension", 4);
            kv_u32(w, b"llama.feed_forward_length", 8);
            kv_u32(w, b"llama.block_count", 1);
            kv_u32(w, b"llama.attention.head_count", 3);
            kv_u32(w, b"llama.attention.head_count_kv", 2); // 3 % 2 != 0
            kv_u32(w, b"llama.vocab_size", 4);
            kv_f32(w, b"llama.rope.freq_base", 10_000.0);
        },
        &[],
    );
    let gguf = Gguf::parse(&bytes).unwrap();
    assert_eq!(
        gguf.config().unwrap_err(),
        Error::InvalidConfig("head count not divisible by kv_head count")
    );
}

// ---------------------------------------------------------------------------
// Three-zone KV cache: ring eviction and sequence removal in wrapped state.
// ---------------------------------------------------------------------------

#[test]
fn kv_ring_evicts_oldest_and_seq_rm_handles_wrap() {
    let cfg = crate::gguf::config_from_parts(Arch::Llama, 4, 8, 1, 2, 1, 4).unwrap();
    let mut pk = vec![0f32; 4];
    let mut pv = vec![0f32; 4];
    let mut dk = vec![0f32; 4];
    let mut dv = vec![0f32; 4];
    let mut ek = vec![0f32; 8];
    let mut ev = vec![0f32; 8];
    let mut kv = KvCache::new(
        &cfg, &mut pk, &mut pv, &mut dk, &mut dv, &mut ek, &mut ev, 2, 2, 4,
    )
    .unwrap();

    for token in 0..5u32 {
        let k = [token as f32, 0.0];
        let v = [token as f32 + 100.0, 0.0];
        kv.append(Zone::Delta, 0, &k, &v).unwrap();
    }
    let delta = kv.zone(Zone::Delta);
    assert_eq!(delta.len(), 2);
    assert_eq!(delta.cap(), 2);
    let (k0, v0) = delta.row(0, 0).unwrap();
    let (k1, _) = delta.row(0, 1).unwrap();
    assert_eq!((k0[0], v0[0]), (3.0, 103.0)); // oldest two were evicted
    assert_eq!(k1[0], 4.0);

    kv.seq_rm(Zone::Delta, 0, 1).unwrap();
    let delta = kv.zone(Zone::Delta);
    assert_eq!(delta.len(), 1);
    assert_eq!(delta.row(0, 0).unwrap().0[0], 4.0);
    assert_eq!(kv.total_tokens(), 1);

    kv.zone_reset(Zone::Delta);
    assert!(kv.zone(Zone::Delta).is_empty());
    assert_eq!(kv.total_tokens(), 0);
}

#[test]
fn kv_pinned_stays_independent_of_ephemeral() {
    let cfg = crate::gguf::config_from_parts(Arch::Llama, 4, 8, 1, 2, 1, 4).unwrap();
    let mut pk = vec![0f32; 4];
    let mut pv = vec![0f32; 4];
    let mut dk = vec![0f32; 2];
    let mut dv = vec![0f32; 2];
    let mut ek = vec![0f32; 4];
    let mut ev = vec![0f32; 4];
    let mut kv = KvCache::new(
        &cfg, &mut pk, &mut pv, &mut dk, &mut dv, &mut ek, &mut ev, 2, 1, 2,
    )
    .unwrap();

    kv.append(Zone::Pinned, 0, &[7.0, 0.0], &[8.0, 0.0])
        .unwrap();
    kv.append(Zone::Ephemeral, 0, &[9.0, 0.0], &[10.0, 0.0])
        .unwrap();
    assert_eq!(kv.zone(Zone::Pinned).row(0, 0).unwrap().0[0], 7.0);
    assert_eq!(kv.zone(Zone::Ephemeral).row(0, 0).unwrap().1[0], 10.0);
    kv.zone_reset(Zone::Ephemeral);
    assert_eq!(kv.zone(Zone::Pinned).len(), 1);
    assert_eq!(kv.zone(Zone::Ephemeral).len(), 0);
}

#[test]
fn kv_begin_token_counts_one_token_across_all_layers() {
    let cfg = crate::gguf::config_from_parts(Arch::Llama, 4, 8, 2, 2, 1, 4).unwrap();
    let mut pk = vec![0f32; 8];
    let mut pv = vec![0f32; 8];
    let mut dk = vec![0f32; 8];
    let mut dv = vec![0f32; 8];
    let mut ek = vec![0f32; 8];
    let mut ev = vec![0f32; 8];
    let mut kv = KvCache::new(
        &cfg, &mut pk, &mut pv, &mut dk, &mut dv, &mut ek, &mut ev, 2, 2, 2,
    )
    .unwrap();

    kv.begin_token(Zone::Ephemeral).unwrap();
    kv.write_layer(Zone::Ephemeral, 0, &[1.0, 0.0], &[2.0, 0.0])
        .unwrap();
    kv.write_layer(Zone::Ephemeral, 1, &[3.0, 0.0], &[4.0, 0.0])
        .unwrap();
    assert_eq!(kv.zone(Zone::Ephemeral).len(), 1);
    assert_eq!(kv.zone(Zone::Ephemeral).row(0, 0).unwrap().0[0], 1.0);
    assert_eq!(kv.zone(Zone::Ephemeral).row(1, 0).unwrap().1[0], 4.0);

    kv.begin_token(Zone::Ephemeral).unwrap();
    kv.write_layer(Zone::Ephemeral, 0, &[5.0, 0.0], &[6.0, 0.0])
        .unwrap();
    kv.write_layer(Zone::Ephemeral, 1, &[7.0, 0.0], &[8.0, 0.0])
        .unwrap();
    assert_eq!(kv.zone(Zone::Ephemeral).len(), 2);
    assert_eq!(kv.zone(Zone::Ephemeral).row(0, 1).unwrap().0[0], 5.0);
    assert_eq!(kv.zone(Zone::Ephemeral).row(1, 1).unwrap().1[0], 8.0);
}

#[test]
fn kv_zone_accounting_tracks_promotion_and_eviction() {
    let cfg = crate::gguf::config_from_parts(Arch::Llama, 4, 8, 1, 2, 1, 4).unwrap();
    let mut pk = vec![0f32; 4];
    let mut pv = vec![0f32; 4];
    let mut dk = vec![0f32; 4];
    let mut dv = vec![0f32; 4];
    let mut ek = vec![0f32; 8];
    let mut ev = vec![0f32; 8];
    let mut kv = KvCache::new(
        &cfg, &mut pk, &mut pv, &mut dk, &mut dv, &mut ek, &mut ev, 2, 2, 4,
    )
    .unwrap();

    for token in 0..4u32 {
        kv.append(
            Zone::Delta,
            0,
            &[token as f32, 0.0],
            &[token as f32 + 10.0, 0.0],
        )
        .unwrap();
    }
    assert_eq!(kv.zone(Zone::Delta).len(), 2);
    assert_eq!(kv.evictions(), 2);
    kv.promote_delta_to_pinned(0).unwrap();
    assert_eq!(kv.promotions(), 1);
    assert_eq!(kv.zone(Zone::Pinned).row(0, 0).unwrap().0[0], 2.0);
    assert_eq!(kv.zone(Zone::Delta).len(), 1);
}

// ---------------------------------------------------------------------------
// End-to-end scalar forward pass on the in-memory fixture.
// ---------------------------------------------------------------------------

#[test]
fn forward_zero_output_norm_gives_zero_logits() {
    let bytes = tiny_model([0.0; 4], false);
    let gguf = Gguf::parse(&bytes).unwrap();
    let cfg = gguf.config().unwrap();
    let layout = ScratchLayout::new(&cfg, 4).unwrap();
    let mut scratch_buf = vec![0f32; layout.total_floats()];
    let mut scratch = layout.split(&mut scratch_buf).unwrap();
    let mut cos = vec![0f32; crate::model::rope_table_floats(&cfg, 4)];
    let mut sin = vec![0f32; cos.len()];
    let rope = build_rope(&cfg, 4, &mut cos, &mut sin).unwrap();

    let mut pk = vec![0f32; 4];
    let mut pv = vec![0f32; 4];
    let mut dk = vec![0f32; 4];
    let mut dv = vec![0f32; 4];
    let mut ek = vec![0f32; 8];
    let mut ev = vec![0f32; 8];
    let mut kv = KvCache::new(
        &cfg, &mut pk, &mut pv, &mut dk, &mut dv, &mut ek, &mut ev, 2, 2, 4,
    )
    .unwrap();

    forward(
        &gguf,
        &cfg,
        1,
        0,
        &mut kv,
        &mut scratch,
        &rope,
        CpuCaps::BASELINE,
    )
    .unwrap();
    assert!(
        scratch.logits.iter().all(|v| *v == 0.0),
        "{:?}",
        scratch.logits
    );
    assert_eq!(argmax(&scratch.logits).unwrap(), 0);
    assert_eq!(kv.zone(Zone::Ephemeral).len(), 1);
}

#[test]
fn forward_identity_output_recovers_scaled_embedding() {
    let bytes = tiny_model([1.0; 4], true);
    let gguf = Gguf::parse(&bytes).unwrap();
    let cfg = gguf.config().unwrap();
    let layout = ScratchLayout::new(&cfg, 4).unwrap();
    let mut scratch_buf = vec![0f32; layout.total_floats()];
    let mut scratch = layout.split(&mut scratch_buf).unwrap();
    let mut cos = vec![0f32; crate::model::rope_table_floats(&cfg, 4)];
    let mut sin = vec![0f32; cos.len()];
    let rope = build_rope(&cfg, 4, &mut cos, &mut sin).unwrap();

    let mut pk = vec![0f32; 4];
    let mut pv = vec![0f32; 4];
    let mut dk = vec![0f32; 4];
    let mut dv = vec![0f32; 4];
    let mut ek = vec![0f32; 8];
    let mut ev = vec![0f32; 8];
    let mut kv = KvCache::new(
        &cfg, &mut pk, &mut pv, &mut dk, &mut dv, &mut ek, &mut ev, 2, 2, 4,
    )
    .unwrap();

    forward(
        &gguf,
        &cfg,
        1,
        0,
        &mut kv,
        &mut scratch,
        &rope,
        CpuCaps::BASELINE,
    )
    .unwrap();
    // x = [1,0,0,0]; RMS (w=1) scales by 1/sqrt(0.25 + 1e-5) ~= 2.
    assert!(
        (scratch.logits[0] - 1.999_96).abs() < 0.01,
        "{:?}",
        scratch.logits
    );
    assert!(scratch.logits[1..].iter().all(|v| v.abs() < 1e-6));
    assert_eq!(argmax(&scratch.logits).unwrap(), 0);

    let mut top = [usize::MAX; 2];
    assert_eq!(top_k(&scratch.logits, 2, &mut top).unwrap(), 2);
    assert_eq!(top, [0, 1]);
}

#[test]
fn forward_applies_qwen2_style_attention_bias() {
    let bytes = tiny_model_with_v_bias(2.0);
    let gguf = Gguf::parse(&bytes).unwrap();
    let cfg = gguf.config().unwrap();
    let layout = ScratchLayout::new(&cfg, 2).unwrap();
    let mut scratch_buf = vec![0f32; layout.total_floats()];
    let mut scratch = layout.split(&mut scratch_buf).unwrap();
    let mut cos = vec![0f32; crate::model::rope_table_floats(&cfg, 2)];
    let mut sin = vec![0f32; cos.len()];
    let rope = build_rope(&cfg, 2, &mut cos, &mut sin).unwrap();

    let mut pk = vec![0f32; 4];
    let mut pv = vec![0f32; 4];
    let mut dk = vec![0f32; 4];
    let mut dv = vec![0f32; 4];
    let mut ek = vec![0f32; 4];
    let mut ev = vec![0f32; 4];
    let mut kv = KvCache::new(
        &cfg, &mut pk, &mut pv, &mut dk, &mut dv, &mut ek, &mut ev, 2, 2, 2,
    )
    .unwrap();
    forward(
        &gguf,
        &cfg,
        1,
        0,
        &mut kv,
        &mut scratch,
        &rope,
        CpuCaps::BASELINE,
    )
    .unwrap();
    // Embedding [1,0,0,0] + uniform V mean [2,0,2,0] gives x=[3,0,2,0];
    // the final RMSNorm scales it by 1/sqrt(13/4 + 1e-5).
    let scale = 1.0 / (13.0f32 / 4.0 + 1e-5).sqrt();
    assert!(
        (scratch.logits[0] - 3.0 * scale).abs() < 0.01,
        "{:?}",
        scratch.logits
    );
    assert!(scratch.logits[1].abs() < 0.01, "{:?}", scratch.logits);
    assert!(
        (scratch.logits[2] - 2.0 * scale).abs() < 0.01,
        "{:?}",
        scratch.logits
    );
    assert!(scratch.logits[3].abs() < 0.01, "{:?}", scratch.logits);
}

#[test]
fn mixed_q4_k_q5_k_q6_k_fixture_parses_and_runs_forward() {
    let bytes = mixed_quant_model();
    let gguf = Gguf::parse(&bytes).unwrap();
    let cfg = gguf.config().unwrap();
    assert_eq!(cfg.dim, 256);
    assert_eq!(cfg.kv_dim(), 128); // outer dim need not be block aligned

    // Canonical GGUF tags: Q4_K=12, Q5_K=13, Q6_K=14. A real Q4_K_M file
    // mixes all three, so each must be recognized from its tensor header.
    for (name, ty) in [
        (b"token_embd.weight".as_slice(), GgmlType::Q4_K),
        (b"blk.0.attn_q.weight".as_slice(), GgmlType::Q5_K),
        (b"blk.0.attn_k.weight".as_slice(), GgmlType::Q6_K),
        (b"blk.0.attn_v.weight".as_slice(), GgmlType::Q4_K),
        (b"blk.0.attn_output.weight".as_slice(), GgmlType::Q5_K),
        (b"blk.0.ffn_gate.weight".as_slice(), GgmlType::Q6_K),
        (b"blk.0.ffn_up.weight".as_slice(), GgmlType::Q4_K),
        (b"blk.0.ffn_down.weight".as_slice(), GgmlType::Q5_K),
        (b"output.weight".as_slice(), GgmlType::Q6_K),
    ] {
        let info = gguf.tensor(name).unwrap();
        assert_eq!(info.dtype, ty, "{}", core::str::from_utf8(name).unwrap());
        assert_eq!(gguf.tensor_bytes(&info).unwrap().len(), info.len);
    }

    let layout = ScratchLayout::new(&cfg, 1).unwrap();
    let mut scratch_buf = vec![0f32; layout.total_floats()];
    let mut scratch = layout.split(&mut scratch_buf).unwrap();
    let mut cos = vec![0f32; crate::model::rope_table_floats(&cfg, 1)];
    let mut sin = vec![0f32; cos.len()];
    let rope = build_rope(&cfg, 1, &mut cos, &mut sin).unwrap();

    let mut pk = vec![0f32; 128];
    let mut pv = vec![0f32; 128];
    let mut dk = vec![0f32; 128];
    let mut dv = vec![0f32; 128];
    let mut ek = vec![0f32; 128];
    let mut ev = vec![0f32; 128];
    let mut kv = KvCache::new(
        &cfg, &mut pk, &mut pv, &mut dk, &mut dv, &mut ek, &mut ev, 1, 1, 1,
    )
    .unwrap();

    forward(
        &gguf,
        &cfg,
        0,
        0,
        &mut kv,
        &mut scratch,
        &rope,
        CpuCaps::BASELINE,
    )
    .unwrap();
    assert!(
        scratch.logits.iter().all(|v| *v == 0.0),
        "{:?}",
        scratch.logits
    );
    assert_eq!(argmax(&scratch.logits).unwrap(), 0);
    assert_eq!(kv.zone(Zone::Ephemeral).len(), 1);
}

#[test]
fn forward_checks_token_and_buffer_bounds() {
    let bytes = tiny_model([0.0; 4], false);
    let gguf = Gguf::parse(&bytes).unwrap();
    let cfg = gguf.config().unwrap();
    let layout = ScratchLayout::new(&cfg, 4).unwrap();
    let mut buf = vec![0f32; layout.total_floats() - 1];
    assert_eq!(layout.split(&mut buf).unwrap_err(), Error::BufferTooSmall);
    assert_eq!(
        ScratchLayout::new(&cfg, 0).unwrap_err(),
        Error::BufferTooSmall
    );
    assert_eq!(argmax(&[]).unwrap_err(), Error::BufferTooSmall);
    assert_eq!(
        top_k(&[1.0, 2.0], 0, &mut []).unwrap_err(),
        Error::BufferTooSmall
    );
}

// ---------------------------------------------------------------------------
// Borrowed BPE tokenizer.
// ---------------------------------------------------------------------------

fn tokenizer_fixture() -> Vec<u8> {
    assemble(
        7,
        |w| {
            kv_str(w, b"general.architecture", b"llama");
            kv_u32(w, b"general.alignment", DEFAULT_ALIGNMENT);
            kv_str_array(
                w,
                b"tokenizer.ggml.tokens",
                &[b"<0x61>", b"<0x62>", b"<0x61><0x62>", b"<|end|>"],
            );
            kv_str_array(w, b"tokenizer.ggml.merges", &[b"<0x61> <0x62>"]);
            kv_f32_array(w, b"tokenizer.ggml.scores", &[0.0]);
            kv_u32(w, b"tokenizer.ggml.bos_token_id", 0);
            kv_u32(w, b"tokenizer.ggml.eos_token_id", 3);
        },
        &[],
    )
}

#[test]
fn tokenizer_encodes_and_decodes_bpe() {
    let bytes = tokenizer_fixture();
    let gguf = Gguf::parse(&bytes).unwrap();
    let tok = Tokenizer::new(&gguf).unwrap();
    assert_eq!(tok.vocab_size(), 4);
    assert_eq!(tok.eos(), Some(3));
    assert_eq!(tok.token(2).unwrap(), b"<0x61><0x62>");

    let mut ids = [0u32; 8];
    assert_eq!(tok.encode(b"ab", &mut ids).unwrap(), 1);
    assert_eq!(ids[0], 2);

    let mut text = [0u8; 16];
    assert_eq!(tok.decode(&ids[..1], &mut text).unwrap(), 2);
    assert_eq!(&text[..2], b"ab");

    // Byte tokens decode to raw bytes; special tokens are skipped.
    assert_eq!(tok.decode(&[0, 1, 3], &mut text).unwrap(), 2);
    assert_eq!(&text[..2], b"ab");
    assert_eq!(tok.token(9), Err(Error::InvalidToken));
}

#[test]
fn a_special_token_decoded_to_nothing_keeps_chunk_indexes_contiguous() {
    // The real tokenizer drops `<|...|>` control tokens. A sequence that
    // contains one must still publish 0, 1, 2, ... so the panel, which only
    // appends contiguous chunks, keeps the whole reply.
    let bytes = tokenizer_fixture();
    let gguf = Gguf::parse(&bytes).unwrap();
    let tok = Tokenizer::new(&gguf).unwrap();
    let mut text = [0u8; 16];
    let mut stream = crate::par::ChunkStream::new();
    let ids = [0u32, 3, 1, 2]; // "a", <|end|> (no bytes), "b", "ab"
    let expected: [&[u8]; 3] = [b"a", b"b", b"ab"];
    let mut seen = 0usize;
    for end in 1..=ids.len() {
        let written = tok.decode(&ids[..end], &mut text).unwrap();
        match stream.next(&text[..written]) {
            Some((index, chunk)) => {
                assert_eq!(index as usize, seen, "indexes count published chunks");
                assert_eq!(chunk, expected[seen]);
                seen += 1;
            }
            None => assert_eq!(ids[end - 1], 3, "only the special token is empty"),
        }
    }
    assert_eq!(seen, 3);
    assert_eq!(stream.published(), 3);
}

#[test]
fn tokenizer_gpt2_byte_alphabet_and_rank_order() {
    // Qwen2 exports have no `<0xNN>` tokens and no `.scores`: space is U+0120
    // and merge priority is the array rank (lowest index wins).
    let bytes = assemble(
        4,
        |w| {
            kv_str(w, b"general.architecture", b"qwen2");
            kv_u32(w, b"general.alignment", DEFAULT_ALIGNMENT);
            kv_str_array(
                w,
                b"tokenizer.ggml.tokens",
                &[b"\xc4\xa0", b"a", b"\xc4\xa0a", b"<|end|>"],
            );
            kv_str_array(w, b"tokenizer.ggml.merges", &[b"\xc4\xa0 a"]);
        },
        &[],
    );
    let gguf = Gguf::parse(&bytes).unwrap();
    let tok = Tokenizer::new(&gguf).unwrap();
    let mut ids = [0u32; 8];
    assert_eq!(tok.encode(b" a", &mut ids).unwrap(), 1);
    assert_eq!(ids[0], 2);
    let mut text = [0u8; 16];
    assert_eq!(tok.decode(&ids[..1], &mut text).unwrap(), 2);
    assert_eq!(&text[..2], b" a");
    assert_eq!(tok.decode(&[0, 1], &mut text).unwrap(), 2);
    assert_eq!(&text[..2], b" a");
}

// ---------------------------------------------------------------------------
// Prompt length: the context comes from the model, and a prompt that does not
// fit is refused explicitly (never tokenized as zero, never truncated).
// ---------------------------------------------------------------------------

#[test]
fn context_length_is_read_from_the_model_metadata() {
    // `llama.context_length` is the key every llama.cpp/Qwen2 export carries.
    // A constant here would clamp MODEL-1's Qwen 4 to this binary's buffers.
    let bytes = assemble(
        12,
        |w| {
            standard_kvs(w);
            kv_u32(w, b"llama.context_length", 4);
        },
        &[],
    );
    let gguf = Gguf::parse(&bytes).unwrap();
    let cfg = gguf.config().unwrap();
    assert_eq!(cfg.context_len, 4);
    assert_eq!(cfg.max_seq_len(), 4);
    // A buffer sized for this model refuses one token more instead of
    // silently wrapping the RoPE table or the KV rows.
    assert!(ScratchLayout::new(&cfg, 4).is_ok());
    assert_eq!(
        ScratchLayout::new(&cfg, 5).unwrap_err(),
        Error::BufferTooSmall
    );
}

#[test]
fn a_model_without_context_length_falls_back_to_the_parser_ceiling() {
    let bytes = assemble(11, standard_kvs, &[]);
    let gguf = Gguf::parse(&bytes).unwrap();
    let cfg = gguf.config().unwrap();
    assert_eq!(cfg.context_len, DEFAULT_CONTEXT_LEN);
    assert_eq!(cfg.max_seq_len(), DEFAULT_CONTEXT_LEN);
}

#[test]
fn the_tiny_fixture_declares_the_context_the_worker_must_honor() {
    let mut buf = [0u8; 4096];
    let bytes = crate::fixture::tiny(&mut buf).unwrap();
    let gguf = Gguf::parse(bytes).unwrap();
    let cfg = gguf.config().unwrap();
    assert_eq!(
        cfg.context_len,
        crate::fixture::FIXTURE_CONTEXT_LEN as usize
    );
    assert_eq!(cfg.max_seq_len(), 16);
    assert_eq!(
        ScratchLayout::new(&cfg, 17).unwrap_err(),
        Error::BufferTooSmall
    );
}

#[test]
fn prompt_capacity_is_what_the_context_leaves() {
    assert_eq!(prompt_capacity(16, 1), 15);
    assert_eq!(prompt_capacity(16, 16), 0);
    // A context longer than the scratch is clamped to zero, not underflowed.
    assert_eq!(prompt_capacity(16, 99), 0);
}

#[test]
fn tokenizer_refuses_a_prompt_it_cannot_stage_instead_of_returning_zero() {
    let bytes = tokenizer_fixture();
    let gguf = Gguf::parse(&bytes).unwrap();
    let tok = Tokenizer::new(&gguf).unwrap();
    // "ab" is one token; with no room the call must say so. `unwrap_or(0)`
    // around this result is what once turned a long prompt into exit 9.
    assert_eq!(tok.encode(b"ab", &mut []).unwrap_err(), Error::BufferTooSmall);
}

#[test]
fn prompt_too_long_is_distinct_from_a_bad_token_and_names_both_numbers() {
    let tokens = Error::PromptTooLong {
        needed: 40,
        limit: 14,
        bytes: false,
    };
    assert_ne!(tokens, Error::InvalidToken);
    assert_eq!(
        tokens.to_string(),
        "prompt too long: 40 tokens, 14 tokens fit"
    );
    let bytes = Error::PromptTooLong {
        needed: 60,
        limit: 14,
        bytes: true,
    };
    assert_eq!(
        bytes.to_string(),
        "prompt too long: 60 bytes, 14 tokens fit"
    );
}
