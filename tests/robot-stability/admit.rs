//! One complete, valid GGUF per observation. No files, I/O or weights needed.
use std::cell::RefCell;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicU64, Ordering};
use aios_bus::m2::{LlmRequest, LlmResponse, NO_STOP_TOKEN, REQ_FLAG_PROMPT_TOKENS, REQ_FLAG_STOP_ON_EOS};
use aios_gguf::gguf::{DEFAULT_ALIGNMENT, TYPE_ARRAY, TYPE_F32, TYPE_STRING, TYPE_U32};
use aios_gguf::model::{argmax, build_rope, prompt_capacity, rope_table_floats};
use aios_gguf::par::{stop_after, Stop};
use aios_gguf::{forward, CpuCaps, Error, Gguf, KvCache, ModelConfig, ScratchLayout, Zone};

thread_local! {
    static DISK: RefCell<(Vec<u8>, usize, bool)> = const { RefCell::new((Vec::new(), 0, false)) };
}

fn file_open(path: &[u8]) -> Option<u64> {
    assert_eq!(path, MODEL_FILE);
    DISK.with(|d| { let mut f = d.borrow_mut(); assert!(!f.2); f.1 = 0; f.2 = true; });
    Some(7)
}
fn file_read(handle: u64, dst: &mut [u8]) -> Option<usize> {
    assert_eq!(handle, 7);
    DISK.with(|d| {
        let mut f = d.borrow_mut();
        assert!(f.2);
        let n = (f.0.len() - f.1).min(dst.len()).min(3001);
        dst[..n].copy_from_slice(&f.0[f.1..f.1+n]);
        f.1 += n;
        Some(n)
    })
}
fn handle_close(handle: u64) -> isize {
    assert_eq!(handle, 7);
    DISK.with(|d| { let mut f = d.borrow_mut(); assert!(f.2); f.2 = false; });
    0
}
fn clock_ns() -> u64 {
    static T: AtomicU64 = AtomicU64::new(1000);
    T.fetch_add(13, Ordering::Relaxed)
}
fn yield_() {}
include!("selected_disk.rs");

fn string(dst: &mut Vec<u8>, s: &str) {
    dst.extend((s.len() as u64).to_le_bytes());
    dst.extend(s.as_bytes());
}
fn field(dst: &mut Vec<u8>, name: &str, ty: u32) {
    string(dst, name);
    dst.extend(ty.to_le_bytes());
}
fn align(dst: &mut Vec<u8>) {
    let a = DEFAULT_ALIGNMENT as usize;
    dst.resize(dst.len().div_ceil(a) * a, 0);
}

// Four identity embeddings, zero residual branches and a matching output.
// All twelve F32 tensors have their full declared size and independent offsets.
fn file(width: usize, hidden: usize) -> Vec<u8> {
    let dim = 2 * width;
    let mut buf = Vec::with_capacity(MODEL_FILE_BYTES);
    buf.extend(b"GGUF");
    buf.extend(aios_gguf::GGUF_VERSION.to_le_bytes());
    buf.extend(12u64.to_le_bytes());
    buf.extend(15u64.to_le_bytes());
    for (key, text) in [("general.architecture", "llama"), ("general.name", "matrix")] {
        field(&mut buf, key, TYPE_STRING);
        string(&mut buf, text);
    }
    for (k, v) in [
        ("general.alignment", DEFAULT_ALIGNMENT as usize),
        ("llama.dimension", dim), ("llama.feed_forward_length", hidden),
        ("llama.block_count", 1), ("llama.attention.head_count", 2),
        ("llama.attention.head_count_kv", 1), ("llama.vocab_size", 4),
        ("llama.context_length", 16), ("tokenizer.ggml.bos_token_id", 1),
        ("tokenizer.ggml.eos_token_id", 2),
    ] {
        field(&mut buf, k, TYPE_U32);
        buf.extend((v as u32).to_le_bytes());
    }
    for (k, v) in [("llama.rope.freq_base", 10_000f32),
                   ("llama.attention.layer_norm_rms_epsilon", 1e-5)] {
        field(&mut buf, k, TYPE_F32);
        buf.extend(v.to_le_bytes());
    }
    field(&mut buf, "tokenizer.ggml.tokens", TYPE_ARRAY);
    buf.extend(TYPE_STRING.to_le_bytes());
    buf.extend(4u64.to_le_bytes());
    for token in ["<pad>", "<bos>", "<eos>", "A"] { string(&mut buf, token); }
    let mut data = Vec::new();
    for (name, cols, rows) in [
        ("token_embd.weight", dim, 4),
        ("blk.0.attn_norm.weight", dim, 0),
        ("blk.0.attn_q.weight", dim, dim),
        ("blk.0.attn_k.weight", dim, width),
        ("blk.0.attn_v.weight", dim, width),
        ("blk.0.attn_output.weight", dim, dim),
        ("blk.0.ffn_norm.weight", dim, 0),
        ("blk.0.ffn_gate.weight", dim, hidden),
        ("blk.0.ffn_up.weight", dim, hidden),
        ("blk.0.ffn_down.weight", hidden, dim),
        ("output_norm.weight", dim, 0),
        ("output.weight", dim, 4),
    ] {
        align(&mut data);
        string(&mut buf, name);
        buf.extend((if rows == 0 { 1u32 } else { 2u32 }).to_le_bytes());
        buf.extend((cols as u64).to_le_bytes());
        if rows > 0 { buf.extend((rows as u64).to_le_bytes()); }
        buf.extend(0u32.to_le_bytes());
        buf.extend((data.len() as u64).to_le_bytes());
        let start = data.len();
        data.resize(start + cols * rows.max(1) * 4, 0);
        if name == "token_embd.weight" || name == "output.weight" || rows == 0 {
            for i in 0..if rows == 0 { cols } else { 4 } {
                let off = start + (if rows == 0 { i } else { i * cols + i }) * 4;
                data[off..off+4].copy_from_slice(&1f32.to_le_bytes());
            }
        }
    }
    align(&mut buf);
    buf.extend(data);
    assert!(buf.len() <= MODEL_FILE_BYTES);
    buf.resize(MODEL_FILE_BYTES, 0);
    buf
}

fn dynamic(loaded: &Loaded<'_>) {
    let cfg = &loaded.cfg;
    let layout = ScratchLayout::new(cfg, 16).unwrap();
    let mut buf = vec![0.; layout.total_floats()];
    let mut scratch = layout.split(&mut buf).unwrap();
    let mut c = vec![0.; rope_table_floats(cfg, 16)];
    let mut s = vec![0.; c.len()];
    let rope = build_rope(cfg, 16, &mut c, &mut s).unwrap();
    let mut zones = vec![0.; 6 * 16 * cfg.kv_dim()];
    let mut parts = zones.chunks_exact_mut(16 * cfg.kv_dim());
    let mut kv = KvCache::new(cfg, parts.next().unwrap(), parts.next().unwrap(),
        parts.next().unwrap(), parts.next().unwrap(), parts.next().unwrap(),
        parts.next().unwrap(), 16, 16, 16).unwrap();
    for (pos, token) in [1, 3, 3].into_iter().enumerate() {
        forward(&loaded.gguf, cfg, token, pos, &mut kv, &mut scratch, &rope, CpuCaps::BASELINE).unwrap();
        assert!(scratch.logits.iter().all(|v| v.is_finite()));
        assert_eq!(argmax(scratch.logits).unwrap(), token);
    }
}

fn load<'a>(bytes: Vec<u8>, buf: &'a mut [u8]) -> Loaded<'a> {
    DISK.with(|d| { *d.borrow_mut() = (bytes, 0, false); });
    let loaded = load_disk_model(buf).unwrap();
    DISK.with(|d| { let f = d.borrow(); assert!(!f.2); assert_eq!(f.1, MODEL_FILE_BYTES); });
    dynamic(&loaded);
    loaded
}

fn request() -> LlmRequest {
    let mut q = LlmRequest { req_id: 7, trace_id: 8, seq_id: 9, max_tokens: 2,
        flags: 0, prompt: [0; 192], stop_token: NO_STOP_TOKEN };
    q.set_prompt_tokens(&[1, 3]).unwrap();
    q
}

#[test]
fn every_model_is_admitted_or_declined_without_panicking() {
    let req = request();
    let mut buf = vec![0; MODEL_FILE_BYTES];
    let (mut good, mut refused, mut panic, mut wrong, mut exact, mut count) = (0,0,0,0,0,0);
    let mut groups = [[0usize; 3]; 4];
    for width in [2usize, 4, 6, 8, 10, 12, 16, 24, 32] {
        let fit = (1024 - 12 * width - 36) / 2;
        for hidden in [16, 128, fit - 1, fit, fit + 1, 512, 640, 768] {
            let loaded = load(file(width, hidden), &mut buf);
            count += 1;
            let size = ScratchLayout::new(&loaded.cfg, 16).unwrap().total_floats();
            assert_eq!(size, 12 * width + 36 + 2 * hidden);
            let group = usize::from(size > 1024) + 2 * usize::from(width > 8);
            for (zoned, metric) in [(false, false), (false, true), (true, true)] {
                let status = catch_unwind(AssertUnwindSafe(|| generate(&loaded, &req, 3, zoned, metric)));
                match status {
                    Err(_) => { panic += 1; groups[group][2] += 1; }
                    Ok(Ok(reply)) if group == 0 && reply.0.tokens_generated == 2 &&
                        reply.0.text() == b"AA" && reply.6 == 0 => {
                        good += 1;
                        groups[group][0] += 1;
                        if size == 1024 { exact += 1; }
                    }
                    Ok(Err(Error::BufferTooSmall)) if group != 0 => {
                        refused += 1; groups[group][1] += 1;
                    }
                    _ => wrong += 1,
                }
            }
        }
    }
    let mut baseline = vec![0; MODEL_FILE_BYTES];
    aios_gguf::tiny_padded_gguf(&mut baseline, MODEL_FILE_BYTES).unwrap();
    let loaded = load(baseline, &mut buf);
    let recovered = generate(&loaded, &req, 1, false, false).unwrap();
    assert_eq!(recovered.0.text(), b"AA");
    println!("\nSIZING models={count} requests={} good={good} exact={exact} refused={refused} panic={panic} wrong={wrong} recovery=ok", count*3);
    println!("BUDGET fit_scratch_rope_both={groups:?}");
    assert_eq!((count, good, exact, refused, panic, wrong), (72, 48, 12, 168, 0, 0));
}
