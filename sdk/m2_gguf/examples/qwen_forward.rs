//! Host-only real-model runner. This is deliberately an `example`, never a
//! test and never built by `make test`: the GGUF model lives outside the repo.
//!
//! Usage:
//!   cargo run --release --example qwen_forward --manifest-path \
//!       sdk/m2_gguf/Cargo.toml -- <model.gguf> <prompt> <steps> [out.json] [caps]
//!
//! `caps` is `auto` (default), `scalar`, `sse2` or `sse41`; on x86_64 `auto`
//! uses `is_x86_feature_detected!`, which is deliberately host-only (the
//! library itself only trusts `CpuCaps`). It tokenizes with the crate's own
//! BPE, runs the crate's own forward pass, greedy-decodes `steps` tokens and
//! prints JSON (also written to `out.json` when given) so an independent
//! reference can be compared token by token.

use std::env;
use std::fs;
use std::time::Instant;

use aios_gguf::gguf::Gguf;
use aios_gguf::kv::KvCache;
use aios_gguf::model::{argmax, build_rope, forward, rope_table_floats, top_k, ScratchLayout};
use aios_gguf::quant::{selected_kernel, CpuCaps};
use aios_gguf::tokenizer::Tokenizer;

// Peak RSS. macOS reports bytes, Linux reports KiB.
#[repr(C)]
struct Timeval {
    tv_sec: i64,
    tv_usec: i64,
}
#[repr(C)]
struct Rusage {
    utime: Timeval,
    stime: Timeval,
    max_rss: i64,
    rest: [i64; 16],
}
extern "C" {
    fn getrusage(who: i32, usage: *mut Rusage) -> i32;
}

fn peak_rss_bytes() -> i64 {
    unsafe {
        let mut r: Rusage = core::mem::zeroed();
        if getrusage(0, &mut r) != 0 {
            return 0;
        }
        #[cfg(target_os = "linux")]
        {
            r.max_rss * 1024
        }
        #[cfg(not(target_os = "linux"))]
        {
            r.max_rss
        }
    }
}

#[allow(dead_code)]
#[derive(Debug)]
enum RunError {
    Sdk(aios_gguf::Error),
    Io(std::io::Error),
    Msg(String),
}
impl From<aios_gguf::Error> for RunError {
    fn from(e: aios_gguf::Error) -> Self {
        Self::Sdk(e)
    }
}
impl From<std::io::Error> for RunError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}
impl From<std::num::ParseIntError> for RunError {
    fn from(e: std::num::ParseIntError) -> Self {
        Self::Msg(e.to_string())
    }
}
impl From<String> for RunError {
    fn from(e: String) -> Self {
        Self::Msg(e)
    }
}
impl From<&str> for RunError {
    fn from(e: &str) -> Self {
        Self::Msg(e.to_string())
    }
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// Host-only feature probe. The SDK itself never detects CPUID: its kernels
/// are selected solely from the `CpuCaps` the caller supplies.
fn detected_caps() -> CpuCaps {
    #[cfg(target_arch = "x86_64")]
    {
        CpuCaps::from_bits(
            (is_x86_feature_detected!("sse2") as u64) * aios_gguf::FEATURE_SSE2
                | (is_x86_feature_detected!("sse4.1") as u64) * aios_gguf::FEATURE_SSE41
                | (is_x86_feature_detected!("avx2") as u64) * aios_gguf::FEATURE_AVX2
                | (is_x86_feature_detected!("f16c") as u64) * aios_gguf::FEATURE_F16C,
        )
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        CpuCaps::SCALAR
    }
}

fn json_ints(values: &[usize]) -> String {
    let parts: Vec<String> = values.iter().map(usize::to_string).collect();
    format!("[{}]", parts.join(","))
}

fn json_floats(values: &[f32]) -> String {
    let parts: Vec<String> = values.iter().map(|v| v.to_string()).collect();
    format!("[{}]", parts.join(","))
}

fn main() -> Result<(), RunError> {
    let args: Vec<String> = env::args().skip(1).collect();
    let model = args
        .first()
        .ok_or("usage: qwen_forward <model.gguf> <prompt> <steps> [out.json]")?;
    let prompt = args
        .get(1)
        .cloned()
        .unwrap_or_else(|| "The capital of France is".to_string());
    let steps: usize = args.get(2).ok_or("-- steps required")?.parse()?;
    if steps == 0 {
        return Err("steps must be > 0".into());
    }
    let out_path = args.get(3).cloned();
    let available = detected_caps();
    let caps = match args.get(4).map(String::as_str).unwrap_or("auto") {
        "auto" => available,
        "scalar" => CpuCaps::SCALAR,
        "sse2" => CpuCaps::SSE2,
        "sse41" => CpuCaps::SSE41,
        other => return Err(format!("unknown caps {other:?} (use auto/scalar/sse2/sse41)").into()),
    };
    if caps.sse41 && !available.sse41 {
        return Err("sse41 requested but not available on this CPU".into());
    }
    if caps.sse2 && !available.sse2 {
        return Err("sse2 requested but not available on this CPU".into());
    }
    let kernel = selected_kernel(caps);

    let bytes = fs::read(model)?;
    let gguf = Gguf::parse(&bytes)?;
    let cfg = gguf.config()?;
    cfg.validate()?;
    let tok = Tokenizer::new(&gguf)?;

    let mut prompt_ids = vec![0u32; prompt.len()];
    let prompt_len = tok.encode(prompt.as_bytes(), &mut prompt_ids)?;
    prompt_ids.truncate(prompt_len);
    let seq_len = prompt_len + steps;
    let layout = ScratchLayout::new(&cfg, seq_len)?;
    let mut scratch_buf = vec![0f32; layout.total_floats()];
    let mut scratch = layout.split(&mut scratch_buf)?;

    let pairs = rope_table_floats(&cfg, seq_len);
    let mut cos = vec![0f32; pairs];
    let mut sin = vec![0f32; pairs];
    let rope = build_rope(&cfg, seq_len, &mut cos, &mut sin)?;

    let kv_floats = cfg
        .layers
        .checked_mul(seq_len)
        .and_then(|n| n.checked_mul(cfg.kv_dim()))
        .ok_or("KV size overflow")?;
    let mut pk = vec![0f32; kv_floats];
    let mut pv = vec![0f32; kv_floats];
    let mut dk = vec![0f32; kv_floats];
    let mut dv = vec![0f32; kv_floats];
    let mut ek = vec![0f32; kv_floats];
    let mut ev = vec![0f32; kv_floats];
    let mut kv = KvCache::new(
        &cfg, &mut pk, &mut pv, &mut dk, &mut dv, &mut ek, &mut ev, seq_len, seq_len, seq_len,
    )?;

    let prefill_start = Instant::now();
    for (pos, &id) in prompt_ids.iter().enumerate() {
        forward(
            &gguf,
            &cfg,
            id as usize,
            pos,
            &mut kv,
            &mut scratch,
            &rope,
            caps,
        )?;
    }
    let prefill_seconds = prefill_start.elapsed().as_secs_f64();
    let mut first_logits = vec![0f32; cfg.vocab_size];
    first_logits.copy_from_slice(scratch.logits);
    let mut first_top = vec![0usize; 5];
    let ntop = top_k(&first_logits, 5, &mut first_top)?;
    first_top.truncate(ntop);

    let gen_start = Instant::now();
    let mut tokens = Vec::with_capacity(steps);
    for i in 0..steps {
        let id = argmax(scratch.logits)?;
        tokens.push(id);
        if i + 1 < steps {
            let pos = prompt_len + i;
            forward(&gguf, &cfg, id, pos, &mut kv, &mut scratch, &rope, caps)?;
        }
    }
    let gen_seconds = gen_start.elapsed().as_secs_f64();

    let mut out_text = vec![0u8; steps * 16 + 64];
    let n = tok.decode(
        &tokens.iter().map(|&id| id as u32).collect::<Vec<_>>(),
        &mut out_text,
    )?;
    let text = String::from_utf8_lossy(&out_text[..n]).into_owned();

    let tps = if gen_seconds > 0.0 {
        steps as f64 / gen_seconds
    } else {
        0.0
    };
    let json = format!(
        concat!(
            "{{\"prompt_ids\":{},\"tokens\":{},\"first_logits\":{},",
            "\"first_top5\":{},\"text\":\"{}\",\"seconds\":{},",
            "\"prefill_seconds\":{},\"tokens_per_second\":{},",
            "\"peak_rss_bytes\":{},\"arch\":\"{:?}\",\"dim\":{},",
            "\"layers\":{},\"vocab_size\":{},\"model\":\"{}\",\"prompt\":\"{}\",",
            "\"caps_bits\":{},\"kernel\":\"{:?}\",\"available_caps_bits\":{}}}"
        ),
        json_ints(&prompt_ids.iter().map(|&id| id as usize).collect::<Vec<_>>()),
        json_ints(&tokens),
        json_floats(&first_logits),
        json_ints(&first_top),
        json_escape(&text),
        gen_seconds,
        prefill_seconds,
        tps,
        peak_rss_bytes(),
        cfg.arch,
        cfg.dim,
        cfg.layers,
        cfg.vocab_size,
        json_escape(model),
        json_escape(&prompt),
        caps.bits(),
        kernel,
        available.bits(),
    );
    if let Some(path) = out_path {
        fs::write(&path, json.as_bytes())?;
    }
    println!("{json}");
    Ok(())
}
