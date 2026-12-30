//! Tiny, generated GGUF v3 fixture (no weights stored in the binary).
//!
//! The guest worker needs a real GGUF but must not ship weights in its ELF.
//! This builder emits a well-formed one-layer, dim-4, vocab-4 `llama` image
//! into a caller-owned buffer at runtime. Every value is computed from a
//! formula (identity embedding/output, zero attention/FFN), so there is no
//! weight blob to compile in. The resulting model maps token `t` to token `t`,
//! which makes an end-to-end decode hand-checkable.
//!
//! [`tiny`] is the single load seam for a generated in-memory image;
//! [`tiny_padded`] writes the same deterministic image into a fixed-size disk
//! fixture (`/data/M2_MICRO.GGUF`) with zero padding. Zero bytes after the
//! declared tensor data are outside the GGUF image and ignored by the parser.

use crate::error::Error;
use crate::gguf::{DEFAULT_ALIGNMENT, TYPE_ARRAY, TYPE_F32, TYPE_STRING, TYPE_U32};

/// Metadata keys: 9 geometry/rope/eps/context/name keys + alignment/architecture
/// (2) + tokenizer tokens/bos/eos (3) = 15.
const KV_COUNT: u64 = 15;

/// The fixture's context, in tokens. It is a real GGUF metadata field
/// (`llama.context_length`), so the workers read their sequence limit from the
/// model instead of a compiled-in constant. The whole-image fixture has no
/// weights to make a longer context meaningful, so 16 is its honest size.
pub const FIXTURE_CONTEXT_LEN: u32 = 16;

const TENSOR_NAMES: &[&[u8]] = &[
    b"token_embd.weight",
    b"blk.0.attn_norm.weight",
    b"blk.0.attn_q.weight",
    b"blk.0.attn_k.weight",
    b"blk.0.attn_v.weight",
    b"blk.0.attn_output.weight",
    b"blk.0.ffn_norm.weight",
    b"blk.0.ffn_gate.weight",
    b"blk.0.ffn_up.weight",
    b"blk.0.ffn_down.weight",
    b"output_norm.weight",
    b"output.weight",
];

const TENSOR_DIMS: &[&[u64]] = &[
    &[4, 4],
    &[4],
    &[4, 4],
    &[4, 2],
    &[4, 2],
    &[4, 4],
    &[4],
    &[4, 8],
    &[4, 8],
    &[8, 4],
    &[4],
    &[4, 4],
];

const TOKENS: &[&[u8]] = &[b"<pad>", b"<bos>", b"<eos>", b"A"];

/// A fixed-size, allocation-free byte writer.
struct Fixed<'a> {
    buf: &'a mut [u8],
    len: usize,
}

impl<'a> Fixed<'a> {
    fn new(buf: &'a mut [u8]) -> Self {
        Self { buf, len: 0 }
    }

    fn bytes(&mut self, src: &[u8]) -> Result<(), Error> {
        let end = self.len.checked_add(src.len()).ok_or(Error::Overflow)?;
        let dst = self
            .buf
            .get_mut(self.len..end)
            .ok_or(Error::BufferTooSmall)?;
        dst.copy_from_slice(src);
        self.len = end;
        Ok(())
    }

    fn u8(&mut self, v: u8) -> Result<(), Error> {
        self.bytes(&[v])
    }

    fn u32(&mut self, v: u32) -> Result<(), Error> {
        self.bytes(&v.to_le_bytes())
    }

    fn u64(&mut self, v: u64) -> Result<(), Error> {
        self.bytes(&v.to_le_bytes())
    }

    fn f32(&mut self, v: f32) -> Result<(), Error> {
        self.bytes(&v.to_le_bytes())
    }

    fn string(&mut self, s: &[u8]) -> Result<(), Error> {
        self.u64(s.len() as u64)?;
        self.bytes(s)
    }

    fn pad(&mut self, align: usize) -> Result<(), Error> {
        while self.len % align != 0 {
            self.u8(0)?;
        }
        Ok(())
    }
}

fn kv_str(w: &mut Fixed<'_>, key: &[u8], value: &[u8]) -> Result<(), Error> {
    w.string(key)?;
    w.u32(TYPE_STRING)?;
    w.string(value)
}

fn kv_u32(w: &mut Fixed<'_>, key: &[u8], value: u32) -> Result<(), Error> {
    w.string(key)?;
    w.u32(TYPE_U32)?;
    w.u32(value)
}

fn kv_f32(w: &mut Fixed<'_>, key: &[u8], value: f32) -> Result<(), Error> {
    w.string(key)?;
    w.u32(TYPE_F32)?;
    w.f32(value)
}

fn kv_tokens(w: &mut Fixed<'_>) -> Result<(), Error> {
    w.string(b"tokenizer.ggml.tokens")?;
    w.u32(TYPE_ARRAY)?;
    w.u32(TYPE_STRING)?;
    w.u64(TOKENS.len() as u64)?;
    for token in TOKENS {
        w.string(token)?;
    }
    Ok(())
}

fn tensor_elems(dims: &[u64]) -> usize {
    dims.iter()
        .fold(1usize, |acc, &d| acc.saturating_mul(d as usize))
}

/// Build the tiny GGUF into `out`, returning the used prefix.
///
/// `out` should be at least 4 KiB; a 2 KiB image is typical. No allocation and
/// no global state: the caller owns the buffer for as long as the parsed
/// `Gguf<'_>` borrows it.
pub fn tiny(out: &mut [u8]) -> Result<&[u8], Error> {
    let align = DEFAULT_ALIGNMENT as usize;

    // Tensor data is laid out in declaration order, each row block aligned.
    let mut offsets = [0usize; 12];
    let mut data_len = 0usize;
    for (i, dims) in TENSOR_DIMS.iter().enumerate() {
        let aligned = (data_len + align - 1) & !(align - 1);
        offsets[i] = aligned;
        data_len = aligned
            .checked_add(tensor_elems(dims).checked_mul(4).ok_or(Error::Overflow)?)
            .ok_or(Error::Overflow)?;
    }

    let data_start = {
        let mut w = Fixed::new(out);
        w.bytes(b"GGUF")?;
        w.u32(crate::GGUF_VERSION)?;
        w.u64(TENSOR_NAMES.len() as u64)?;
        w.u64(KV_COUNT)?;

        kv_str(&mut w, b"general.architecture", b"llama")?;
        kv_str(&mut w, b"general.name", b"tiny-m2")?;
        kv_u32(&mut w, b"general.alignment", DEFAULT_ALIGNMENT)?;
        kv_u32(&mut w, b"llama.dimension", 4)?;
        kv_u32(&mut w, b"llama.feed_forward_length", 8)?;
        kv_u32(&mut w, b"llama.block_count", 1)?;
        kv_u32(&mut w, b"llama.attention.head_count", 2)?;
        kv_u32(&mut w, b"llama.attention.head_count_kv", 1)?;
        kv_u32(&mut w, b"llama.vocab_size", 4)?;
        kv_u32(&mut w, b"llama.context_length", FIXTURE_CONTEXT_LEN)?;
        kv_f32(&mut w, b"llama.rope.freq_base", 10_000.0)?;
        kv_f32(&mut w, b"llama.attention.layer_norm_rms_epsilon", 1e-5)?;
        kv_tokens(&mut w)?;
        kv_u32(&mut w, b"tokenizer.ggml.bos_token_id", 1)?;
        kv_u32(&mut w, b"tokenizer.ggml.eos_token_id", 2)?;

        for (i, name) in TENSOR_NAMES.iter().enumerate() {
            w.string(name)?;
            w.u32(TENSOR_DIMS[i].len() as u32)?;
            for &d in TENSOR_DIMS[i] {
                w.u64(d)?;
            }
            w.u32(crate::gguf::GgmlType::F32 as u32)?;
            w.u64(offsets[i] as u64)?;
        }
        w.pad(align)?;
        w.len
    };

    let data = out
        .get_mut(data_start..data_start.checked_add(data_len).ok_or(Error::Overflow)?)
        .ok_or(Error::BufferTooSmall)?;
    for tensor in data.iter_mut() {
        *tensor = 0;
    }

    fn set_f32(data: &mut [u8], off: usize, value: f32) {
        data[off..off + 4].copy_from_slice(&value.to_le_bytes());
    }

    // Identity embedding: token t -> one-hot[t]. All attention/FFN weights are
    // zero, so the residual stream stays equal to that embedding.
    for t in 0..4 {
        set_f32(data, offsets[0] + t * 16 + t * 4, 1.0);
    }
    // RMSNorm weight = ones, output projection = identity: logits == x, so the
    // greedy token equals the prompt token for every id 0..4.
    for i in 0..4 {
        set_f32(data, offsets[10] + i * 4, 1.0);
        set_f32(data, offsets[11] + i * 16 + i * 4, 1.0);
    }

    let used = data_start.checked_add(data_len).ok_or(Error::Overflow)?;
    out.get(..used).ok_or(Error::BufferTooSmall)
}

/// Context-sensitive variant of [`tiny`] for the M3-6 live-context test:
/// same shape and identity embeddings, but attention actually carries zone
/// content into the logits (see the weight block inside).
pub fn context(out: &mut [u8]) -> Result<&[u8], Error> {
    let align = DEFAULT_ALIGNMENT as usize;

    // Tensor data is laid out in declaration order, each row block aligned.
    let mut offsets = [0usize; 12];
    let mut data_len = 0usize;
    for (i, dims) in TENSOR_DIMS.iter().enumerate() {
        let aligned = (data_len + align - 1) & !(align - 1);
        offsets[i] = aligned;
        data_len = aligned
            .checked_add(tensor_elems(dims).checked_mul(4).ok_or(Error::Overflow)?)
            .ok_or(Error::Overflow)?;
    }

    let data_start = {
        let mut w = Fixed::new(out);
        w.bytes(b"GGUF")?;
        w.u32(crate::GGUF_VERSION)?;
        w.u64(TENSOR_NAMES.len() as u64)?;
        w.u64(KV_COUNT)?;

        kv_str(&mut w, b"general.architecture", b"llama")?;
        kv_str(&mut w, b"general.name", b"tiny-m2")?;
        kv_u32(&mut w, b"general.alignment", DEFAULT_ALIGNMENT)?;
        kv_u32(&mut w, b"llama.dimension", 4)?;
        kv_u32(&mut w, b"llama.feed_forward_length", 8)?;
        kv_u32(&mut w, b"llama.block_count", 1)?;
        kv_u32(&mut w, b"llama.attention.head_count", 2)?;
        kv_u32(&mut w, b"llama.attention.head_count_kv", 1)?;
        kv_u32(&mut w, b"llama.vocab_size", 4)?;
        kv_u32(&mut w, b"llama.context_length", FIXTURE_CONTEXT_LEN)?;
        kv_f32(&mut w, b"llama.rope.freq_base", 10_000.0)?;
        kv_f32(&mut w, b"llama.attention.layer_norm_rms_epsilon", 1e-5)?;
        kv_tokens(&mut w)?;
        kv_u32(&mut w, b"tokenizer.ggml.bos_token_id", 1)?;
        kv_u32(&mut w, b"tokenizer.ggml.eos_token_id", 2)?;

        for (i, name) in TENSOR_NAMES.iter().enumerate() {
            w.string(name)?;
            w.u32(TENSOR_DIMS[i].len() as u32)?;
            for &d in TENSOR_DIMS[i] {
                w.u64(d)?;
            }
            w.u32(crate::gguf::GgmlType::F32 as u32)?;
            w.u64(offsets[i] as u64)?;
        }
        w.pad(align)?;
        w.len
    };

    let data = out
        .get_mut(data_start..data_start.checked_add(data_len).ok_or(Error::Overflow)?)
        .ok_or(Error::BufferTooSmall)?;
    for tensor in data.iter_mut() {
        *tensor = 0;
    }

    fn set_f32(data: &mut [u8], off: usize, value: f32) {
        data[off..off + 4].copy_from_slice(&value.to_le_bytes());
    }

    // Identity embedding: token t -> one-hot[t]. All attention/FFN weights are
    // zero, so the residual stream stays equal to that embedding.
    for t in 0..4 {
        set_f32(data, offsets[0] + t * 16 + t * 4, 1.0);
    }
    // RMSNorm weight = ones, output projection = identity: logits == x, so the
    // greedy token equals the prompt token for every id 0..4.
    for i in 0..4 {
        set_f32(data, offsets[10] + i * 4, 1.0);
        set_f32(data, offsets[11] + i * 16 + i * 4, 1.0);
    }

    // Context-sensitive variant (M3-6): nonzero V/output projections so the
    // zone contents genuinely steer the logits. Q/K stay zero (uniform
    // attention); the mean V over pinned+delta+ephemeral rows is routed back
    // into the residual at gain 0.8, so appending a delta token can flip the
    // greedy argmax. The identity fixture's zero attention cannot do this.
    for i in 0..4 {
        set_f32(data, offsets[1] + i * 4, 1.0);
    }
    set_f32(data, offsets[4], 1.0);
    set_f32(data, offsets[4] + 20, 1.0);
    set_f32(data, offsets[5], 0.8);
    set_f32(data, offsets[5] + 8, 0.8);
    set_f32(data, offsets[5] + 20, 0.8);
    set_f32(data, offsets[5] + 28, 0.8);

    let used = data_start.checked_add(data_len).ok_or(Error::Overflow)?;
    out.get(..used).ok_or(Error::BufferTooSmall)
}

/// Build [`tiny`] and zero-pad it to `target_len` for the read-only disk
/// fixture. The parser uses declared tensor offsets, so trailing padding is
/// outside the model image and never dequantized.
pub fn tiny_padded(out: &mut [u8], target_len: usize) -> Result<&[u8], Error> {
    let used = tiny(out)?.len();
    if target_len < used || target_len > out.len() {
        return Err(Error::BufferTooSmall);
    }
    for byte in &mut out[used..target_len] {
        *byte = 0;
    }
    out.get(..target_len).ok_or(Error::BufferTooSmall)
}


/// A separate, reproducible local classification fixture. Fit one signed
/// word/class embedding from 16 labeled synthetic observations. Four prompt
/// words shared across classes have zero weight. A single uniform attention
/// layer pools the normalized embeddings at the final <class> token. Only
/// the four label rows participate in the output projection. This is a small
/// bag-of-words baseline, with no conversation or movement authority.
///
/// Export on a host into a fresh file. The worker accepts *only* these exact
/// bytes from its reader, and never runs inference against this export buffer.
pub const STATUS_BYTES: usize = 3360;

pub fn status(out: &mut [u8]) -> Result<&[u8], Error> {
    const WORDS: [&[u8]; 28] = [
        b"<pad>", b"<bos>", b"<eos>", b"<class>",
        b"timing", b"vision", b"energy", b"network",
        b"battery", b"charge", b"check", b"current",
        b"frame", b"image", b"jitter", b"latency",
        b"lens", b"miss", b"packet", b"pixel",
        b"route", b"sensor", b"show", b"slot",
        b"socket", b"status", b"volt", b"wake",
    ];
    const SAMPLES: [(usize, &str); 16] = [
        (0, "slot jitter show"),
        (0, "jitter wake status"),
        (0, "wake miss check"),
        (0, "miss slot sensor"),
        (1, "frame pixel show"),
        (1, "pixel image status"),
        (1, "image lens check"),
        (1, "lens frame sensor"),
        (2, "battery charge show"),
        (2, "charge volt status"),
        (2, "volt current check"),
        (2, "current battery sensor"),
        (3, "packet socket show"),
        (3, "socket latency status"),
        (3, "latency route check"),
        (3, "route packet sensor"),
    ];
    let mut counts = [[0i32; 4]; WORDS.len()];
    for (label, sentence) in SAMPLES {
        for word in sentence.split_ascii_whitespace() {
            let id = WORDS.iter().position(|&w| w == word.as_bytes()).ok_or(Error::Overflow)?;
            counts[id][label] += 1;
        }
    }
    const DIMS: [&[u64]; 12] = [
        &[4, 28], &[4], &[4, 4], &[4, 4], &[4, 4], &[4, 4],
        &[4], &[4, 8], &[4, 8], &[8, 4], &[4], &[4, 28],
    ];
    let mut w = Fixed::new(out.get_mut(..STATUS_BYTES).ok_or(Error::BufferTooSmall)?);
    w.bytes(b"GGUF")?;
    w.u32(crate::GGUF_VERSION)?;
    w.u64(TENSOR_NAMES.len() as u64)?;
    w.u64(KV_COUNT)?;
    kv_str(&mut w, b"general.architecture", b"llama")?;
    kv_str(&mut w, b"general.name", b"status-counts-v1")?;
    kv_u32(&mut w, b"general.alignment", DEFAULT_ALIGNMENT)?;
    kv_u32(&mut w, b"llama.dimension", 4)?;
    kv_u32(&mut w, b"llama.feed_forward_length", 8)?;
    kv_u32(&mut w, b"llama.block_count", 1)?;
    kv_u32(&mut w, b"llama.attention.head_count", 2)?;
    kv_u32(&mut w, b"llama.attention.head_count_kv", 2)?;
    kv_u32(&mut w, b"llama.vocab_size", WORDS.len() as u32)?;
    kv_u32(&mut w, b"llama.context_length", 16)?;
    kv_f32(&mut w, b"llama.rope.freq_base", 10_000.0)?;
    kv_f32(&mut w, b"llama.attention.layer_norm_rms_epsilon", 1e-5)?;
    w.string(b"tokenizer.ggml.tokens")?;
    w.u32(TYPE_ARRAY)?;
    w.u32(TYPE_STRING)?;
    w.u64(WORDS.len() as u64)?;
    for word in WORDS {
        w.string(word)?;
    }
    kv_u32(&mut w, b"tokenizer.ggml.bos_token_id", 1)?;
    kv_u32(&mut w, b"tokenizer.ggml.eos_token_id", 2)?;
    let mut offset = 0;
    for (&name, dims) in TENSOR_NAMES.iter().zip(DIMS) {
        w.string(name)?;
        w.u32(dims.len() as u32)?;
        for &d in dims {
            w.u64(d)?;
        }
        w.u32(crate::gguf::GgmlType::F32 as u32)?;
        offset = (offset + 31) & !31usize;
        w.u64(offset as u64)?;
        offset += tensor_elems(dims) * 4;
    }
    for (i, dims) in DIMS.into_iter().enumerate() {
        w.pad(DEFAULT_ALIGNMENT as usize)?;
        for j in 0..tensor_elems(dims) {
            let (row, col) = (j / 4, j % 4);
            let weight = match i {
                0 => 4 * counts[row][col] - counts[row].iter().sum::<i32>(),
                1 | 6 | 10 => 1,
                4 | 5 => (row == col) as i32,
                11 => (row == 4 + col) as i32,
                _ => 0,
            };
            w.f32(weight as f32)?;
        }
    }
    if w.len != STATUS_BYTES {
        return Err(Error::Overflow);
    }
    Ok(&out[..STATUS_BYTES])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gguf::{Arch, Gguf};
    use crate::kv::Zone;
    use crate::model::{argmax, build_rope, forward, rope_table_floats, ScratchLayout};
    use crate::{CpuCaps, KvCache, Tokenizer};

    #[test]
    fn tiny_fixture_parses_and_decodes_identity() {
        let mut buf = [0u8; 4096];
        let bytes = tiny(&mut buf).unwrap();
        assert!(bytes.len() < 4096);
        let gguf = Gguf::parse(bytes).unwrap();
        let cfg = gguf.config().unwrap();
        assert_eq!(cfg.arch, Arch::Llama);
        assert_eq!((cfg.dim, cfg.vocab_size, cfg.layers), (4, 4, 1));
        let tok = Tokenizer::new(&gguf).unwrap();
        assert_eq!(tok.token(3).unwrap(), b"A");
        // The embedding/output weights are the identity, so each token's logits
        // peak at itself without running the transformer.
        let emb = gguf.tensor(b"token_embd.weight").unwrap();
        let row = gguf.tensor_bytes(&emb).unwrap();
        for t in 0..4 {
            let mut xs = [0f32; 4];
            for (i, x) in xs.iter_mut().enumerate() {
                let b = &row[t * 16 + i * 4..t * 16 + i * 4 + 4];
                *x = f32::from_le_bytes(b.try_into().unwrap());
            }
            assert_eq!(argmax(&xs).unwrap(), t);
        }
    }

    /// The exact allocation-free path the guest worker uses: build the fixture
    /// into a stack buffer, parse it, run forward, and check greedy decode.
    #[test]
    fn tiny_fixture_runs_forward_without_allocating() {
        let mut model = [0u8; 4096];
        let bytes = tiny(&mut model).unwrap();
        let gguf = Gguf::parse(bytes).unwrap();
        let cfg = gguf.config().unwrap();
        let seq_len = 4;
        let layout = ScratchLayout::new(&cfg, seq_len).unwrap();
        let mut scratch_buf = [0f32; 512];
        let mut scratch = layout
            .split(&mut scratch_buf[..layout.total_floats()])
            .unwrap();
        let mut cos = [0f32; 8];
        let mut sin = [0f32; 8];
        let rope = build_rope(
            &cfg,
            seq_len,
            &mut cos[..rope_table_floats(&cfg, seq_len)],
            &mut sin[..rope_table_floats(&cfg, seq_len)],
        )
        .unwrap();

        let mut pk = [0f32; 8];
        let mut pv = [0f32; 8];
        let mut dk = [0f32; 8];
        let mut dv = [0f32; 8];
        let mut ek = [0f32; 16];
        let mut ev = [0f32; 16];
        let mut kv = KvCache::new(
            &cfg, &mut pk, &mut pv, &mut dk, &mut dv, &mut ek, &mut ev, 2, 2, 4,
        )
        .unwrap();

        // The identity fixture maps token t -> token t at every position.
        for pos in 0..seq_len {
            let token = pos % 4;
            kv.begin_token(Zone::Ephemeral).unwrap();
            forward(
                &gguf,
                &cfg,
                token,
                pos,
                &mut kv,
                &mut scratch,
                &rope,
                CpuCaps::BASELINE,
            )
            .unwrap();
            assert_eq!(argmax(&scratch.logits).unwrap(), token, "pos={pos}");
        }
        assert_eq!(kv.zone(Zone::Ephemeral).len(), seq_len);
    }

    /// M3-6 premise, host-checked: with pinned token 2 and delta token 0 the
    /// context variant greedily emits token 3; appending ONE delta token 1
    /// (ephemeral reset, pinned untouched) flips the greedy stream to 1s.
    /// The guest live-mode test drives the identical token sequence.
    #[test]
    fn context_variant_delta_flips_greedy_tokens() {
        use crate::model::{forward_zone, RopeTables, Scratch};
        use crate::ModelConfig;
        let mut model = [0u8; 4096];
        let bytes = context(&mut model).unwrap();
        let gguf = Gguf::parse(bytes).unwrap();
        let cfg = gguf.config().unwrap();
        let seq_len = 16;
        let layout = ScratchLayout::new(&cfg, seq_len).unwrap();
        let mut scratch_buf = [0f32; 1024];
        let mut scratch = layout.split(&mut scratch_buf[..layout.total_floats()]).unwrap();
        let mut cos = [0f32; 64];
        let mut sin = [0f32; 64];
        let rope = build_rope(
            &cfg,
            seq_len,
            &mut cos[..rope_table_floats(&cfg, seq_len)],
            &mut sin[..rope_table_floats(&cfg, seq_len)],
        )
        .unwrap();

        let mut pk = [0f32; 64];
        let mut pv = [0f32; 64];
        let mut dk = [0f32; 64];
        let mut dv = [0f32; 64];
        let mut ek = [0f32; 128];
        let mut ev = [0f32; 128];
        let mut kv = KvCache::new(
            &cfg, &mut pk, &mut pv, &mut dk, &mut dv, &mut ek, &mut ev, 2, 4, seq_len,
        )
        .unwrap();

        fn decode(
            kv: &mut KvCache<'_>,
            gguf: &Gguf<'_>,
            cfg: &ModelConfig,
            scratch: &mut Scratch<'_>,
            rope: &RopeTables<'_>,
            mut pos: usize,
        ) -> [usize; 4] {
            for &id in &[1usize, 3] {
                forward(gguf, cfg, id, pos, kv, scratch, rope, CpuCaps::BASELINE).unwrap();
                pos += 1;
            }
            let mut out = [0usize; 4];
            for (i, slot) in out.iter_mut().enumerate() {
                let id = argmax(&scratch.logits).unwrap();
                *slot = id;
                if i + 1 < 4 && pos < 16 {
                    forward(gguf, cfg, id, pos, kv, scratch, rope, CpuCaps::BASELINE).unwrap();
                    pos += 1;
                }
            }
            out
        }

        forward_zone(&gguf, &cfg, 2, 0, &mut kv, &mut scratch, &rope, Zone::Pinned, CpuCaps::BASELINE).unwrap();
        forward_zone(&gguf, &cfg, 0, 1, &mut kv, &mut scratch, &rope, Zone::Delta, CpuCaps::BASELINE).unwrap();
        let t1 = decode(&mut kv, &gguf, &cfg, &mut scratch, &rope, 2);
        kv.zone_reset(Zone::Ephemeral);
        forward_zone(&gguf, &cfg, 1, 2, &mut kv, &mut scratch, &rope, Zone::Delta, CpuCaps::BASELINE).unwrap();
        let t2 = decode(&mut kv, &gguf, &cfg, &mut scratch, &rope, 3);
        assert_ne!(t1, t2, "one delta event must change generated tokens: {t1:?} vs {t2:?}");
    }

    /// The 2 MiB disk fixture is the same image plus ignored zero padding.
    #[test]
    fn tiny_padded_fixture_parses_as_the_same_model() {
        let mut small = [0u8; 4096];
        let base = tiny(&mut small).unwrap().to_vec();
        let disk_len = 2 * 1024 * 1024;
        let mut disk = vec![0u8; disk_len];
        let padded = tiny_padded(&mut disk, disk_len).unwrap();
        assert_eq!(padded.len(), 2 * 1024 * 1024);
        assert_eq!(&padded[..base.len()], base.as_slice());
        assert!(padded[base.len()..].iter().all(|&b| b == 0));
        let gguf = Gguf::parse(padded).unwrap();
        let cfg = gguf.config().unwrap();
        assert_eq!((cfg.dim, cfg.vocab_size, cfg.layers), (4, 4, 1));
        let tok = Tokenizer::new(&gguf).unwrap();
        assert_eq!(tok.token(3).unwrap(), b"A");
    }
}
