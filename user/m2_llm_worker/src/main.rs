#![no_std]
#![no_main]

//! M2 native ring-3 GGUF LLM worker (SchedClass::BestEffort).
//!
//! `run <now_h> <ddata_h> <dtail_h> <req_data_h> <req_tail_h>
//! <resp_data_h> <resp_tail_h> [requests]`: reads `aios/context/now` and
//! `aios/context/deltas`, drains one `agent/llm/request`, runs a tiny generated
//! GGUF through the three-zone KV lifecycle, yields between tokens, and emits
//! `LlmResponse` records onto `agent/llm/response`.
//!
//! `request <req_data_h> <req_tail_h>` publishes a canned pre-tokenized
//! request (used by the guest harness to drive `run`).
//!
//! `verify <resp_data_h> <resp_tail_h> <req_id> <tokens> <first_byte>` reads the
//! reply from a separate read-only mapping and checks it end to end.
//!
//! `quota_probe [attempts]` tries to create more SHM pages than a process may
//! hold and prints the first refusal; it never leaks handles.
//!
//! `rogue_write <h>` maps a granted handle read-only and stores to it; the
//! store must raise a ring-3 page fault.
//!
//! `live <now_h> <dd_h> <dt_h> <req_d_h> <req_t_h> <resp_d_h> <resp_t_h>
//! <metric_h>` (M3-6): one worker lifetime, two turns. Zone 1 is pinned once
//! from the `now` snapshot, zone 2 trickle-prefills ring deltas as they
//! arrive, zone 3 resets per request; per-turn token hashes and counters
//! land in the metric region so the kernel can judge that a delta changed
//! the tokens without any zone-1 re-prefill or per-turn discovery.
//!
//! No GGUF weights are compiled into this ELF: [`load_model`] is the single
//! seam that a later streaming loader can replace. The spawner picks the
//! scheduler class; this binary does not.

use aios_bus::m2::{
    topic_config, ContextDelta, ContextSnapshot, LlmRequest, LlmResponse, NO_STOP_TOKEN,
    REQ_FLAG_PROMPT_TOKENS, REQ_FLAG_STOP_ON_EOS, RESP_STATUS_DONE, TOPIC_CONTEXT_DELTAS,
    TOPIC_CONTEXT_NOW, TOPIC_LLM_REQUEST, TOPIC_LLM_RESPONSE,
};
use aios_bus::schema::SchemaExpectation;
use aios_bus::sys::{LatestSubscriber, Mapping, RingPublisher, RingSubscriber};
use aios_gguf::model::{argmax, build_rope, forward_zone, prompt_capacity, rope_table_floats};
use aios_gguf::{
    context_gguf, forward, tiny_gguf, CpuCaps, Error, Gguf, KvCache, ModelConfig, ScratchLayout,
    Zone,
};
use userlib::{
    clock_ns, file_open, file_read, handle_close, ipc_grant, out, out_dec, shm_create, shm_map,
    shm_unmap, sleep_ticks, yield_, SHM_PROT_READ, SHM_PROT_RW, WAIT_ERR,
};

const PROMPT_IDS: &[u32] = &[1, 3]; // <bos>, "A"
/// Static capacity of this binary's KV zones and rope tables, in tokens. The
/// effective sequence length is the smaller of this and the model's own
/// `context_len` (GGUF `context_length`), so the model decides its context and
/// this only says how much of it these fixed buffers can hold. MODEL-1's
/// streaming loader replaces the static buffers and lifts this bound.
const MAX_SEQ: usize = 16;
const TOKENS: usize = 4;
const REQ_ID: u64 = 0x4D32_4D32;
const EXPECTED_BYTE: u8 = b'A';
/// Metric-region layout for `run`/`disk_run`: words 0..8 are the per-request
/// zone record the M2 battery reads; words 8..13 accumulate across requests
/// for the M3-5 real-stream test (total tokens, zoned/baseline checksums,
/// checksum-match flag, non-finite logit count); words 13..16 carry the phase
/// timings the M2 load/decode split reports (load_done_ns, prefill_ns,
/// decode_ns). `live` uses words 0..8.
const KV_METRIC_WORDS: usize = 16;

/// Read-only disk fixture. The file is generated at disk-build time from the
/// same formula as `tiny_gguf`; no weights are compiled into this ELF.
const MODEL_FILE: &[u8] = b"/data/M2_MICRO.GGUF";
/// 2 MiB is 512 pages: well inside the M2-1 BestEffort 16 MiB page quota and
/// the current 4 MiB per-region hard cap, leaving room for KV/scratch.
const MODEL_FILE_BYTES: usize = 2 * 1024 * 1024;
const MODEL_PAGES: u64 = (MODEL_FILE_BYTES / 4096) as u64;
const FILE_CHUNK: usize = 4096;

struct Loaded<'a> {
    gguf: Gguf<'a>,
    cfg: ModelConfig,
}

/// The one model-loading seam. A future M2-3 streaming loader reads the disk
/// GGUF into a quota-bounded SHM region here; callers do not change.
fn load_model(buf: &mut [u8]) -> Result<Loaded<'_>, Error> {
    let bytes = tiny_gguf(buf)?;
    let gguf = Gguf::parse(bytes)?;
    let cfg = gguf.config()?;
    cfg.validate()?;
    Ok(Loaded { gguf, cfg })
}

/// The context-sensitive in-memory variant for `live`: same seam as
/// [`load_model`], but attention carries zone content into the logits so a
/// delta event can genuinely change the generated tokens (M3-6).
fn load_context_model(buf: &mut [u8]) -> Result<Loaded<'_>, Error> {
    let bytes = context_gguf(buf)?;
    let gguf = Gguf::parse(bytes)?;
    let cfg = gguf.config()?;
    cfg.validate()?;
    Ok(Loaded { gguf, cfg })
}

/// Stream the generated fixture from the read-only disk into a caller-owned
/// SHM window, then parse it through the same seam as `load_model()`.
///
/// The kernel caps `file_read` at one page per call, so the loop is needed for
/// a multi-page image. Trailing zero padding after the declared tensor data is
/// ignored by the GGUF parser; the fixture is deterministic and host-tested.
fn load_disk_model(buf: &mut [u8]) -> Result<Loaded<'_>, isize> {
    if buf.len() != MODEL_FILE_BYTES {
        return Err(20);
    }
    let handle = file_open(MODEL_FILE).ok_or(21isize)?;
    let mut off = 0usize;
    let mut read_ok = true;
    while off < MODEL_FILE_BYTES {
        match file_read(
            handle,
            &mut buf[off..off.saturating_add(FILE_CHUNK).min(MODEL_FILE_BYTES)],
        ) {
            Some(0) | None => {
                read_ok = false;
                break;
            }
            Some(n) => off += n,
        }
    }
    let mut extra = [0u8; FILE_CHUNK];
    let exact_len = read_ok && off == MODEL_FILE_BYTES && file_read(handle, &mut extra) == Some(0);
    let _ = handle_close(handle);
    if !exact_len {
        return Err(22);
    }
    let gguf = Gguf::parse(&buf[..MODEL_FILE_BYTES]).map_err(|_| 23isize)?;
    let cfg = gguf.config().map_err(|_| 24isize)?;
    cfg.validate().map_err(|_| 25isize)?;
    Ok(Loaded { gguf, cfg })
}

unsafe fn arg_str<'a>(argv: *const *const u8, idx: usize) -> &'a str {
    if argv.is_null() {
        return "";
    }
    let p = *argv.add(idx);
    if p.is_null() {
        return "";
    }
    let mut n = 0usize;
    while n < 128 && *p.add(n) != 0 {
        n += 1;
    }
    core::str::from_utf8(core::slice::from_raw_parts(p, n)).unwrap_or("")
}

fn parse_u64(s: &str, default: u64) -> u64 {
    let mut v = 0u64;
    let mut any = false;
    for b in s.bytes() {
        if !b.is_ascii_digit() {
            break;
        }
        any = true;
        v = v.saturating_mul(10).saturating_add((b - b'0') as u64);
    }
    if any {
        v
    } else {
        default
    }
}

/// Publish one canned request into a granted request ring.
fn issue_request(data_h: u64, tail_h: u64, count: u64) -> isize {
    let cfg = match topic_config(TOPIC_LLM_REQUEST) {
        Some(c) => c,
        None => return 3,
    };
    let len = match cfg.required_bytes() {
        Ok(n) => n,
        Err(_) => return 3,
    };
    // One publisher for the whole burst: re-opening per request would
    // re-init the ring and wipe earlier samples.
    let mut pub_ = match RingPublisher::open(data_h, len, tail_h, cfg) {
        Ok(p) => p,
        Err(_) => return 4,
    };
    let mut raw = [0u8; LlmRequest::BYTES];
    for i in 0..count.max(1) {
        let mut req = LlmRequest {
            req_id: REQ_ID,
            trace_id: 0xA11CE,
            max_tokens: TOKENS as u32,
            flags: REQ_FLAG_PROMPT_TOKENS | REQ_FLAG_STOP_ON_EOS,
            prompt: [0; 192],
            seq_id: 7 + i as u32,
            stop_token: NO_STOP_TOKEN,
        };
        if req.set_prompt_tokens(PROMPT_IDS).is_err() {
            return 5;
        }
        if req.to_bytes(&mut raw).is_err() {
            return 5;
        }
        if pub_.publish(&raw, clock_ns(), REQ_ID).is_err() {
            return 6;
        }
    }
    0
}

/// Publish an explicit "prompt too long" reply and return its distinct exit
/// code. A caller that only reads the exit code can tell a refusal (16) from a
/// crash (9) or a bad token (13/14), and a panel that reads the response sees
/// `RESP_STATUS_PROMPT_TOO_LONG` and the numbers instead of a dead worker.
fn refuse_too_long(
    resp_pub: &mut RingPublisher,
    req: &LlmRequest,
    needed: u32,
    limit: u32,
    bytes: bool,
) -> isize {
    let Ok(resp) = LlmResponse::prompt_too_long(
        req.req_id,
        req.trace_id,
        req.seq_id,
        needed,
        limit,
        if bytes { b" bytes" } else { b" tokens" },
    ) else {
        return 16;
    };
    let mut raw = [0u8; LlmResponse::BYTES];
    if resp.to_bytes(&mut raw).is_err()
        || resp_pub.publish(&raw, clock_ns(), req.req_id).is_err()
    {
        return 10;
    }
    out("m2: llm_worker prompt too long: ");
    out_dec(u64::from(needed));
    out(if bytes { " bytes, " } else { " tokens, " });
    out_dec(u64::from(limit));
    out(" fit\n");
    16
}

/// Run one request through the allocation-free GGUF path.
fn generate(
    loaded: &Loaded<'_>,
    req: &LlmRequest,
    delta_tokens: usize,
    three_zone: bool,
    metric: bool,
) -> Result<(LlmResponse, u64, u64, u64, u64, u64, u64, u64), Error> {
    let cfg = &loaded.cfg;
    // The model declares its own context; this binary's fixed KV/rope buffers
    // may hold less of it, and the smaller is the real limit.
    let seq_len = cfg.context_len.min(MAX_SEQ);
    let layout = ScratchLayout::new(cfg, seq_len)?;
    let mut scratch_buf = [0f32; 1024];
    let mut scratch = layout.split(&mut scratch_buf[..layout.total_floats()])?;
    let pairs = rope_table_floats(cfg, seq_len);
    let mut cos = [0f32; 64];
    let mut sin = [0f32; 64];
    let rope = build_rope(cfg, seq_len, &mut cos[..pairs], &mut sin[..pairs])?;

    let mut pk = [0f32; 64];
    let mut pv = [0f32; 64];
    let mut dk = [0f32; 64];
    let mut dv = [0f32; 64];
    let mut ek = [0f32; 128];
    let mut ev = [0f32; 128];
    let mut kv = KvCache::new(
        cfg, &mut pk, &mut pv, &mut dk, &mut dv, &mut ek, &mut ev, 2, 2, seq_len,
    )?;

    // Zone 1 is hot pinned context, zone 2 is the warm delta ring, and zone 3
    // is the cold request-local turn. The baseline keeps the same rows in one
    // cold zone so the generated token sequence is an independent reference.
    let context_tokens = 1 + if metric { delta_tokens.max(3).min(4) } else { delta_tokens.min(2) };
    let dim = cfg.kv_dim().min(8);
    for index in 0..context_tokens {
        let zone = if three_zone || !metric {
            if index == 0 { Zone::Pinned } else { Zone::Delta }
        } else {
            Zone::Ephemeral
        };
        kv.begin_token(zone)?;
        for layer in 0..cfg.layers {
            let zeros = [0f32; 8];
            kv.write_layer(zone, layer, &zeros[..dim], &zeros[..dim])?;
        }
    }
    if three_zone {
        kv.promote_delta_to_pinned(0)?;
    }

    let prefill_start = clock_ns();
    let mut prompt_ids = [0u32; 48];
    let prompt_len = if req.flags & REQ_FLAG_PROMPT_TOKENS != 0 {
        let mut n = 0usize;
        while n < prompt_ids.len() {
            match req.prompt_token(n) {
                Some(id) => {
                    prompt_ids[n] = id;
                    n += 1;
                }
                None => break,
            }
        }
        n
    } else {
        let text = req.prompt_text();
        let tokenizer = aios_gguf::Tokenizer::new(&loaded.gguf)?;
        match tokenizer.encode(text, &mut prompt_ids) {
            Ok(n) => n,
            // The staging buffer could not hold the prompt, so no token count
            // exists: refuse it by its byte size. `unwrap_or(0)` here used to
            // turn this into an "invalid token" failure deep in the decode.
            Err(Error::BufferTooSmall) => {
                return Err(Error::PromptTooLong {
                    needed: u32::try_from(text.len()).unwrap_or(u32::MAX),
                    limit: u32::try_from(
                        prompt_capacity(seq_len, context_tokens).min(prompt_ids.len()),
                    )
                    .unwrap_or(u32::MAX),
                    bytes: true,
                });
            }
            // A byte outside the model's vocabulary is a genuine bad request,
            // never a length problem.
            Err(e) => return Err(e),
        }
    };
    if prompt_len == 0 {
        return Err(Error::InvalidToken);
    }
    // Pinned context and warm deltas share the sequence budget with this
    // turn's prompt (the attention scratch is `seq_len` tokens across all
    // zones). A longer prompt must be refused here, explicitly: the prefill
    // loop below can only silently truncate or overflow the scratch.
    let available = prompt_capacity(seq_len, context_tokens);
    if prompt_len > available {
        return Err(Error::PromptTooLong {
            needed: u32::try_from(prompt_len).unwrap_or(u32::MAX),
            limit: u32::try_from(available).unwrap_or(u32::MAX),
            bytes: false,
        });
    }
    let mut pos = 0usize;
    for &id in &prompt_ids[..prompt_len] {
        if pos >= available {
            break;
        }
        forward(
            &loaded.gguf,
            cfg,
            id as usize,
            pos,
            &mut kv,
            &mut scratch,
            &rope,
            CpuCaps::BASELINE,
        )?;
        pos += 1;
    }
    let prefill_ns = clock_ns().saturating_sub(prefill_start);

    let decode_start = clock_ns();
    let max_tokens = (req.max_tokens as usize).min(TOKENS).max(1);
    let mut ids = [0u32; TOKENS];
    let mut generated = 0usize;
    let mut nan_bad: u64 = 0;
    for _ in 0..max_tokens {
        // Count non-finite logits before argmax consumes them: a corrupt
        // logit must be visible to the M3-5 gate, never silently argmaxed.
        nan_bad += scratch.logits.iter().filter(|v| !v.is_finite()).count() as u64;
        let id = argmax(scratch.logits)? as u32;
        if req.flags & REQ_FLAG_STOP_ON_EOS != 0
            && Some(id as usize)
                == aios_gguf::Tokenizer::new(&loaded.gguf)
                    .ok()
                    .and_then(|t| t.eos())
        {
            break;
        }
        ids[generated] = id;
        generated += 1;
        yield_();
        if pos < available && generated < max_tokens {
            forward(
                &loaded.gguf,
                cfg,
                id as usize,
                pos,
                &mut kv,
                &mut scratch,
                &rope,
                CpuCaps::BASELINE,
            )?;
            pos += 1;
        }
    }
    let decode_ns = clock_ns().saturating_sub(decode_start);
    // FNV-1a over the generated token ids (plus the count), so the caller can
    // checksum-verify a whole decode stream, not just its first token.
    let mut csum: u64 = 0xcbf2_9ce4_8422_2325;
    for &id in &ids[..generated] {
        for b in id.to_le_bytes() {
            csum ^= u64::from(b);
            csum = csum.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    csum ^= generated as u64;
    csum = csum.wrapping_mul(0x0000_0100_0000_01b3);

    let tokenizer = aios_gguf::Tokenizer::new(&loaded.gguf)?;
    let mut text = [0u8; LlmResponse::TEXT_BYTES];
    let written = tokenizer.decode(&ids[..generated], &mut text)?;
    let rate = if decode_ns == 0 {
        0
    } else {
        ((generated as u64) * 100_000_000 / decode_ns) as u32
    };
    let resp = LlmResponse::final_reply(
        req.req_id,
        req.trace_id,
        req.seq_id,
        generated as u32,
        prefill_ns,
        decode_ns,
        rate,
        &text[..written],
    )
    .map_err(|_| Error::InvalidToken)?;
    let hot = kv.pinned.len() as u64;
    let warm = kv.delta.len() as u64;
    let cold = kv.ephemeral.len() as u64;
    // Zone 3 tail is reset on completion, ready for the next request.
    kv.zone_reset(Zone::Ephemeral);
    Ok((
        resp,
        kv.promotions(),
        kv.evictions(),
        hot,
        warm,
        cold,
        nan_bad,
        csum,
    ))
}

fn run(
    now_h: u64,
    delta_data_h: u64,
    delta_tail_h: u64,
    req_data_h: u64,
    req_tail_h: u64,
    resp_data_h: u64,
    resp_tail_h: u64,
    requests: u64,
    from_disk: bool,
    metric_h: u64,
) -> isize {
    let now_cfg = match topic_config(TOPIC_CONTEXT_NOW) {
        Some(c) => c,
        None => return 3,
    };
    let now = match unsafe {
        LatestSubscriber::open_sized(
            now_h,
            now_cfg.required_bytes().unwrap_or(0),
            Some(SchemaExpectation::new(
                aios_bus::m2::CONTEXT_NOW_SCHEMA_ID,
                aios_bus::m2::SCHEMA_VERSION,
            )),
        )
    } {
        Ok(s) => s,
        Err(_) => return 4,
    };

    let delta_cfg = match topic_config(TOPIC_CONTEXT_DELTAS) {
        Some(c) => c,
        None => return 3,
    };
    let deltas = match unsafe {
        RingSubscriber::open_sized(
            delta_data_h,
            delta_cfg.required_bytes().unwrap_or(0),
            delta_tail_h,
            Some(SchemaExpectation::new(
                aios_bus::m2::CONTEXT_DELTAS_SCHEMA_ID,
                aios_bus::m2::SCHEMA_VERSION,
            )),
        )
    } {
        Ok(s) => s,
        Err(_) => return 5,
    };
    let mut delta_raw = [0u8; ContextDelta::BYTES];
    let mut delta_tokens = 0usize;
    while let Ok(read) = deltas.read(&mut delta_raw) {
        match read {
            aios_bus::ring::Read::Sample(_) => {
                if ContextDelta::from_bytes(&delta_raw).is_ok() {
                    delta_tokens += 1;
                }
            }
            aios_bus::ring::Read::Empty => break,
        }
    }
    let mut now_raw = [0u8; ContextSnapshot::BYTES];
    let _ = now.latest(clock_ns(), &mut now_raw);

    let req_cfg = match topic_config(TOPIC_LLM_REQUEST) {
        Some(c) => c,
        None => return 3,
    };
    let requests_sub = match unsafe {
        RingSubscriber::open_sized(
            req_data_h,
            req_cfg.required_bytes().unwrap_or(0),
            req_tail_h,
            Some(SchemaExpectation::new(
                aios_bus::m2::LLM_REQUEST_SCHEMA_ID,
                aios_bus::m2::SCHEMA_VERSION,
            )),
        )
    } {
        Ok(s) => s,
        Err(_) => return 6,
    };

    let resp_cfg = match topic_config(TOPIC_LLM_RESPONSE) {
        Some(c) => c,
        None => return 3,
    };
    let mut resp_pub = match RingPublisher::open(
        resp_data_h,
        resp_cfg.required_bytes().unwrap_or(0),
        resp_tail_h,
        resp_cfg,
    ) {
        Ok(p) => p,
        Err(_) => return 7,
    };

    // `model_map` is declared before `loaded` so the borrowed GGUF bytes stay
    // mapped for the whole serve loop and are unmapped on every exit path.
    let mut model_map: Option<Mapping> = if from_disk {
        Some(
            match Mapping::create(MODEL_PAGES, SHM_PROT_READ | SHM_PROT_RW) {
                Ok(m) => m,
                Err(_) => return 8,
            },
        )
    } else {
        None
    };
    let mut model_buf = [0u8; 4096];
    let loaded = match model_map.as_mut() {
        Some(map) => {
            let bytes = unsafe { core::slice::from_raw_parts_mut(map.base(), MODEL_FILE_BYTES) };
            match load_disk_model(bytes) {
                Ok(l) => l,
                Err(c) => return c,
            }
        }
        None => match load_model(&mut model_buf) {
            Ok(l) => l,
            Err(_) => return 8,
        },
    };
    // Timestamp once the weights are in memory: the M2 gate subtracts its own
    // pre-spawn clock from this to report load_ms (spawn + FAT read + parse).
    let load_done_ns = clock_ns();

    // Map the metric region ONCE for the whole run: Mapping::drop closes
    // the granted handle, so re-mapping per request would fail from the
    // second request on ("handle not allocated").
    let metric_map = if metric_h != 0 {
        match Mapping::map(metric_h, SHM_PROT_RW) {
            Ok(m) => Some(m),
            Err(_) => return 9,
        }
    } else {
        None
    };

    // Cross-request accumulators for the M3-5 stream evidence (words 8..13).
    let mut total_tokens: u64 = 0;
    let mut csum_z: u64 = 0xcbf2_9ce4_8422_2325;
    let mut csum_b: u64 = 0xcbf2_9ce4_8422_2325;
    let mut nan_total: u64 = 0;
    let mut served = 0u64;
    let deadline = clock_ns() + 2_000_000_000;
    while served < requests {
        let mut req_raw = [0u8; LlmRequest::BYTES];
        let mut req = None;
        loop {
            match requests_sub.read(&mut req_raw) {
                Ok(aios_bus::ring::Read::Sample(_)) => {
                    if let Ok(r) = LlmRequest::from_bytes(&req_raw) {
                        req = Some(r);
                        break;
                    }
                }
                Ok(aios_bus::ring::Read::Empty) => {
                    if clock_ns() >= deadline {
                        break;
                    }
                    yield_();
                }
                Err(_) => break,
            }
        }
        let Some(req) = req else {
            break;
        };
        let (
            resp,
            promotions,
            evictions,
            hot,
            warm,
            cold,
            baseline_tokens,
            nan_z,
            csum_zoned,
            nan_b,
            csum_base,
        ) = if metric_h != 0 {
            let baseline = match generate(&loaded, &req, delta_tokens, false, metric_h != 0) {
                Ok(r) => r,
                Err(Error::PromptTooLong {
                    needed,
                    limit,
                    bytes,
                }) => return refuse_too_long(&mut resp_pub, &req, needed, limit, bytes),
                Err(_) => return 9,
            };
            let zoned = match generate(&loaded, &req, delta_tokens, true, true) {
                Ok(r) => r,
                Err(Error::PromptTooLong {
                    needed,
                    limit,
                    bytes,
                }) => return refuse_too_long(&mut resp_pub, &req, needed, limit, bytes),
                Err(_) => return 9,
            };
            if baseline.0.tokens_generated != zoned.0.tokens_generated
                || baseline.0.text != zoned.0.text
            {
                return 9;
            }
            (
                zoned.0,
                zoned.1,
                zoned.2,
                zoned.3,
                zoned.4,
                zoned.5,
                baseline.0.tokens_generated as u64,
                zoned.6,
                zoned.7,
                baseline.6,
                baseline.7,
            )
        } else {
            match generate(&loaded, &req, delta_tokens, false, metric_h != 0) {
                Ok(r) => (
                    r.0, r.1, r.2, r.3, r.4, r.5, r.0.tokens_generated as u64, r.6, r.7, r.6, r.7,
                ),
                Err(Error::PromptTooLong {
                    needed,
                    limit,
                    bytes,
                }) => return refuse_too_long(&mut resp_pub, &req, needed, limit, bytes),
                Err(_) => return 9,
            }
        };
        if let Some(map) = &metric_map {
            let metrics = unsafe {
                core::slice::from_raw_parts_mut(map.base() as *mut u64, KV_METRIC_WORDS)
            };
            metrics[0] = promotions;
            metrics[1] = evictions;
            metrics[2] = hot;
            metrics[3] = warm;
            metrics[4] = cold;
            metrics[5] = resp.tokens_generated as u64;
            metrics[6] = baseline_tokens;
            metrics[7] = u64::from(resp.tokens_generated as u64 == baseline_tokens);
            total_tokens += resp.tokens_generated as u64;
            csum_z = csum_z.wrapping_mul(0x0000_0100_0000_01b3) ^ csum_zoned;
            csum_b = csum_b.wrapping_mul(0x0000_0100_0000_01b3) ^ csum_base;
            nan_total += nan_z + nan_b;
            metrics[8] = total_tokens;
            metrics[9] = csum_z;
            metrics[10] = csum_b;
            metrics[11] = u64::from(csum_z == csum_b && total_tokens > 0);
            metrics[12] = nan_total;
            // Phase timings for the M2 load/decode split: absolute clock at
            // load completion, then the real prefill/decode windows of the
            // request that produced `resp` (the zoned path in metric mode).
            metrics[13] = load_done_ns;
            metrics[14] = resp.prefill_ns;
            metrics[15] = resp.decode_ns;
        }
        let mut raw = [0u8; LlmResponse::BYTES];
        if resp.to_bytes(&mut raw).is_err()
            || resp_pub.publish(&raw, clock_ns(), req.req_id).is_err()
        {
            return 10;
        }
        served += 1;
        yield_();
    }

    out("m2: llm_worker served=");
    out_dec(served);
    out(" deltas=");
    out_dec(delta_tokens as u64);
    out(" layers=");
    out_dec(loaded.cfg.layers as u64);
    out("\n");
    if served == 0 {
        return 11;
    }
    0
}

/// M3-6 live-context serve loop: persistent three-zone KV across two turns.
///
/// Zone 1 (pinned) is prefilled exactly once, from the `now` snapshot (or the
/// empty-context slot when no snapshot has been published yet). Each turn
/// trickle-prefills only newly arrived `aios/context/deltas` records into
/// zone 2 (delta), resets zone 3 (ephemeral), then decodes one request. The
/// metric region receives, per turn, the FNV hash of the generated token
/// ids plus the pinned/delta forward counts, the post-setup discovery count
/// (the loop opens nothing, so it must stay zero), and torn-record count.
fn live(
    now_h: u64,
    delta_data_h: u64,
    delta_tail_h: u64,
    req_data_h: u64,
    req_tail_h: u64,
    resp_data_h: u64,
    resp_tail_h: u64,
    metric_h: u64,
) -> isize {
    // All topic discovery happens in this setup block; the serve loop never
    // re-opens a topic, so `discovery` after setup is the per-turn IPC count.
    let mut discovery: u64 = 0;
    let now_cfg = match topic_config(TOPIC_CONTEXT_NOW) {
        Some(c) => c,
        None => return 3,
    };
    let now = match unsafe {
        LatestSubscriber::open_sized(
            now_h,
            now_cfg.required_bytes().unwrap_or(0),
            Some(SchemaExpectation::new(
                aios_bus::m2::CONTEXT_NOW_SCHEMA_ID,
                aios_bus::m2::SCHEMA_VERSION,
            )),
        )
    } {
        Ok(s) => s,
        Err(_) => return 4,
    };
    discovery += 1;
    let delta_cfg = match topic_config(TOPIC_CONTEXT_DELTAS) {
        Some(c) => c,
        None => return 3,
    };
    // The stimulus publisher (re)initialises these rings concurrently, so
    // attach may race its header init; retry briefly instead of failing
    // setup on a transient torn header.
    let deltas = {
        let open_deadline = clock_ns().saturating_add(10_000_000_000);
        loop {
            match unsafe {
                RingSubscriber::open_sized(
                    delta_data_h,
                    delta_cfg.required_bytes().unwrap_or(0),
                    delta_tail_h,
                    Some(SchemaExpectation::new(
                        aios_bus::m2::CONTEXT_DELTAS_SCHEMA_ID,
                        aios_bus::m2::SCHEMA_VERSION,
                    )),
                )
            } {
                Ok(s) => break s,
                Err(_) => {
                    if clock_ns() >= open_deadline {
                        return 5;
                    }
                    yield_();
                }
            }
        }
    };
    discovery += 1;
    let req_cfg = match topic_config(TOPIC_LLM_REQUEST) {
        Some(c) => c,
        None => return 3,
    };
    let requests_sub = {
        let open_deadline = clock_ns().saturating_add(10_000_000_000);
        loop {
            match unsafe {
                RingSubscriber::open_sized(
                    req_data_h,
                    req_cfg.required_bytes().unwrap_or(0),
                    req_tail_h,
                    Some(SchemaExpectation::new(
                        aios_bus::m2::LLM_REQUEST_SCHEMA_ID,
                        aios_bus::m2::SCHEMA_VERSION,
                    )),
                )
            } {
                Ok(s) => break s,
                Err(_) => {
                    if clock_ns() >= open_deadline {
                        return 6;
                    }
                    yield_();
                }
            }
        }
    };
    discovery += 1;
    let resp_cfg = match topic_config(TOPIC_LLM_RESPONSE) {
        Some(c) => c,
        None => return 3,
    };
    let mut resp_pub = match RingPublisher::open(
        resp_data_h,
        resp_cfg.required_bytes().unwrap_or(0),
        resp_tail_h,
        resp_cfg,
    ) {
        Ok(p) => p,
        Err(_) => return 7,
    };
    discovery += 1;

    let mut model_buf = [0u8; 4096];
    let loaded = match load_context_model(&mut model_buf) {
        Ok(l) => l,
        Err(_) => return 8,
    };
    let cfg = &loaded.cfg;
    let seq_len = cfg.context_len.min(MAX_SEQ);
    let layout = match ScratchLayout::new(cfg, seq_len) {
        Ok(l) => l,
        Err(_) => return 8,
    };
    let mut scratch_buf = [0f32; 1024];
    let mut scratch = match layout.split(&mut scratch_buf[..layout.total_floats()]) {
        Ok(s) => s,
        Err(_) => return 8,
    };
    let pairs = rope_table_floats(cfg, seq_len);
    let mut cos = [0f32; 64];
    let mut sin = [0f32; 64];
    let rope = match build_rope(cfg, seq_len, &mut cos[..pairs], &mut sin[..pairs]) {
        Ok(r) => r,
        Err(_) => return 8,
    };
    let mut pk = [0f32; 64];
    let mut pv = [0f32; 64];
    let mut dk = [0f32; 64];
    let mut dv = [0f32; 64];
    let mut ek = [0f32; 128];
    let mut ev = [0f32; 128];
    let mut kv = match KvCache::new(
        cfg, &mut pk, &mut pv, &mut dk, &mut dv, &mut ek, &mut ev, 2, 4, seq_len,
    ) {
        Ok(k) => k,
        Err(_) => return 8,
    };

    let metric_map = match Mapping::map(metric_h, SHM_PROT_RW) {
        Ok(m) => m,
        Err(_) => return 9,
    };
    let words =
        unsafe { core::slice::from_raw_parts_mut(metric_map.base() as *mut u64, KV_METRIC_WORDS) };
    for w in words.iter_mut() {
        *w = 0;
    }

    // Zone 1 pinned ONCE per worker lifetime. With no live snapshot yet the
    // pinned slot is the empty-context token; a real snapshot contributes a
    // token derived from its observed-distance field.
    let vocab = cfg.vocab_size as u64;
    let pinned_token = {
        let mut raw = [0u8; ContextSnapshot::BYTES];
        match now.latest(clock_ns(), &mut raw) {
            Ok(_) => match ContextSnapshot::from_bytes(&raw) {
                Ok(snap) if snap.seq > 0 => {
                    ((snap.obs_dist_mm.unsigned_abs() / 500) % vocab) as usize
                }
                _ => 2usize.min(cfg.vocab_size.saturating_sub(1) as usize),
            },
            Err(_) => 2usize.min(cfg.vocab_size.saturating_sub(1) as usize),
        }
    };
    if forward_zone(
        &loaded.gguf,
        cfg,
        pinned_token,
        0,
        &mut kv,
        &mut scratch,
        &rope,
        Zone::Pinned,
        CpuCaps::BASELINE,
    )
    .is_err()
    {
        return 13;
    }
    let pinned_forwards: u64 = 1;
    let mut delta_forwards: u64 = 0;
    let mut torn: u64 = 0;
    let discovery_base = discovery;

    let deadline = clock_ns().saturating_add(600_000_000_000);
    let mut hashes = [0u64; 2];
    let mut generated_total: u64 = 0;
    let mut delta_raw = [0u8; ContextDelta::BYTES];
    for turn in 0..2 {
        // 1) Read the request first: serve2 publishes delta THEN request for
        // each turn, so the request is the synchronisation point. When the
        // request read returns, this turn's delta is already in the ring.
        let mut req_raw = [0u8; LlmRequest::BYTES];
        let mut req_opt = None;
        loop {
            match requests_sub.read(&mut req_raw) {
                Ok(aios_bus::ring::Read::Sample(_)) => {
                    if let Ok(r) = LlmRequest::from_bytes(&req_raw) {
                        req_opt = Some(r);
                        break;
                    }
                }
                Ok(aios_bus::ring::Read::Empty) => {
                    if clock_ns() >= deadline {
                        break;
                    }
                    yield_();
                }
                Err(_) => break,
            }
        }
        let Some(req) = req_opt else {
            return 12;
        };

        // 2) Drain deltas published for this turn. The drain breaks on Empty,
        // which is correct: deltas arrive before their turn's request, and
        // serve2 waits for the prior turn's metric word before publishing the
        // next delta, so no extra deltas should be pending yet.
        loop {
            match deltas.read(&mut delta_raw) {
                Ok(aios_bus::ring::Read::Sample(_)) => {
                    match ContextDelta::from_bytes(&delta_raw) {
                        Ok(rec) => {
                            let tok = (rec.value_a.unsigned_abs() % vocab) as usize;
                            let pos = kv.pinned.len() + kv.delta.len();
                            if forward_zone(
                                &loaded.gguf,
                                cfg,
                                tok,
                                pos,
                                &mut kv,
                                &mut scratch,
                                &rope,
                                Zone::Delta,
                                CpuCaps::BASELINE,
                            )
                            .is_err()
                            {
                                return 13;
                            }
                            delta_forwards += 1;
                        }
                        Err(_) => torn += 1,
                    }
                }
                Ok(aios_bus::ring::Read::Empty) => break,
                Err(_) => {
                    torn += 1;
                    break;
                }
            }
        }
        kv.zone_reset(Zone::Ephemeral);

        let prefill_start = clock_ns();
        let mut prompt_ids = [0u32; 48];
        // Zone 1 and zone 2 already occupy sequence positions; the prompt shares
        // the scratch's `seq_len` budget with them.
        let mut pos = kv.pinned.len() + kv.delta.len();
        let prompt_len = if req.flags & REQ_FLAG_PROMPT_TOKENS != 0 {
            let mut n = 0usize;
            while n < prompt_ids.len() {
                match req.prompt_token(n) {
                    Some(id) => {
                        prompt_ids[n] = id;
                        n += 1;
                    }
                    None => break,
                }
            }
            n
        } else {
            let tokenizer = match aios_gguf::Tokenizer::new(&loaded.gguf) {
                Ok(t) => t,
                Err(_) => return 13,
            };
            match tokenizer.encode(req.prompt_text(), &mut prompt_ids) {
                Ok(n) => n,
                // No token count exists for a prompt this binary cannot stage:
                // refuse it by byte size with an explicit reply.
                Err(Error::BufferTooSmall) => {
                    let limit = prompt_capacity(seq_len, pos).min(prompt_ids.len());
                    return refuse_too_long(
                        &mut resp_pub,
                        &req,
                        u32::try_from(req.prompt_text().len()).unwrap_or(u32::MAX),
                        u32::try_from(limit).unwrap_or(u32::MAX),
                        true,
                    );
                }
                Err(_) => return 14,
            }
        };
        if prompt_len == 0 {
            return 14;
        }
        // Refuse a prompt the remaining sequence cannot hold, instead of
        // stopping the prefill early and decoding from a partial prompt.
        if prompt_len > prompt_capacity(seq_len, pos) {
            return refuse_too_long(
                &mut resp_pub,
                &req,
                u32::try_from(prompt_len).unwrap_or(u32::MAX),
                u32::try_from(prompt_capacity(seq_len, pos)).unwrap_or(u32::MAX),
                false,
            );
        }
        for &id in &prompt_ids[..prompt_len] {
            if pos >= seq_len {
                break;
            }
            if forward(
                &loaded.gguf,
                cfg,
                id as usize,
                pos,
                &mut kv,
                &mut scratch,
                &rope,
                CpuCaps::BASELINE,
            )
            .is_err()
            {
                return 13;
            }
            pos += 1;
        }
        let prefill_ns = clock_ns().saturating_sub(prefill_start);

        let decode_start = clock_ns();
        let max_tokens = (req.max_tokens as usize).min(TOKENS).max(1);
        let mut ids = [0u32; TOKENS];
        let mut generated = 0usize;
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for _ in 0..max_tokens {
            let id = match argmax(scratch.logits) {
                Ok(v) => v as u32,
                Err(_) => return 13,
            };
            if req.flags & REQ_FLAG_STOP_ON_EOS != 0
                && Some(id as usize)
                    == aios_gguf::Tokenizer::new(&loaded.gguf)
                        .ok()
                        .and_then(|t| t.eos())
            {
                break;
            }
            ids[generated] = id;
            generated += 1;
            for b in id.to_le_bytes() {
                hash ^= u64::from(b);
                hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
            }
            yield_();
            if pos < seq_len && generated < max_tokens {
                if forward(
                    &loaded.gguf,
                    cfg,
                    id as usize,
                    pos,
                    &mut kv,
                    &mut scratch,
                    &rope,
                    CpuCaps::BASELINE,
                )
                .is_err()
                {
                    return 13;
                }
                pos += 1;
            }
        }
        let decode_ns = clock_ns().saturating_sub(decode_start);
        hash ^= generated as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);

        let tokenizer = match aios_gguf::Tokenizer::new(&loaded.gguf) {
            Ok(t) => t,
            Err(_) => return 13,
        };
        let mut text = [0u8; LlmResponse::TEXT_BYTES];
        let written = match tokenizer.decode(&ids[..generated], &mut text) {
            Ok(w) => w,
            Err(_) => return 13,
        };
        let rate = if decode_ns == 0 {
            0
        } else {
            ((generated as u64) * 100_000_000 / decode_ns) as u32
        };
        let resp = match LlmResponse::final_reply(
            req.req_id,
            req.trace_id,
            req.seq_id,
            generated as u32,
            prefill_ns,
            decode_ns,
            rate,
            &text[..written],
        ) {
            Ok(r) => r,
            Err(_) => return 13,
        };
        let mut raw = [0u8; LlmResponse::BYTES];
        if resp.to_bytes(&mut raw).is_err()
            || resp_pub.publish(&raw, clock_ns(), req.req_id).is_err()
        {
            return 10;
        }

        hashes[turn] = hash;
        generated_total += generated as u64;
        words[0] = (turn + 1) as u64;
        words[1] = pinned_forwards;
        words[2] = delta_forwards;
        words[3] = discovery - discovery_base;
        words[4] = torn;
        words[5] = hashes[0];
        words[6] = hashes[1];
        words[7] = generated_total;
        yield_();
    }

    out("m2: live_context turns=2 pinned=");
    out_dec(pinned_forwards);
    out(" delta=");
    out_dec(delta_forwards);
    out("\n");
    if generated_total == 0 {
        return 11;
    }
    0
}

fn verify(data_h: u64, tail_h: u64, req_id: u64, tokens: u64, first: u8) -> isize {
    let cfg = match topic_config(TOPIC_LLM_RESPONSE) {
        Some(c) => c,
        None => return 3,
    };
    let len = match cfg.required_bytes() {
        Ok(n) => n,
        Err(_) => return 3,
    };
    let sub = match unsafe {
        RingSubscriber::open_sized(
            data_h,
            len,
            tail_h,
            Some(SchemaExpectation::new(
                aios_bus::m2::LLM_RESPONSE_SCHEMA_ID,
                aios_bus::m2::SCHEMA_VERSION,
            )),
        )
    } {
        Ok(s) => s,
        Err(_) => return 4,
    };
    let mut raw = [0u8; LlmResponse::BYTES];
    match sub.read(&mut raw) {
        Ok(aios_bus::ring::Read::Sample(_)) => {}
        _ => return 5,
    }
    let resp = match LlmResponse::from_bytes(&raw) {
        Ok(r) => r,
        Err(_) => return 6,
    };
    if resp.req_id != req_id
        || resp.status != RESP_STATUS_DONE
        || resp.tokens_generated != tokens as u32
        || resp.text().first().copied() != Some(first)
    {
        out("m2: verify mismatch req=");
        out_dec(resp.req_id);
        out(" tokens=");
        out_dec(resp.tokens_generated as u64);
        out("\n");
        return 7;
    }
    out("m2: llm_response verified tokens=");
    out_dec(resp.tokens_generated as u64);
    out(" text=");
    out(core::str::from_utf8(resp.text()).unwrap_or("?"));
    out("\n");
    0
}

/// Open `path` repeatedly, holding every handle, until the kernel refuses.
///
/// Returns the number opened. The per-process `max_open_files` ceiling must
/// STORAGE-2 guest probe: stream `path` (the model file) through the kernel
/// VFS — i.e. through the /data mount, tiered when the fixture is exFAT —
/// clock the load, and return the milliseconds as the exit code so the
/// guest harness can compare a cold (exFAT) load against a warm (RAM) one
/// without parsing the console.
fn load_probe(path: &[u8]) -> isize {
    let t0 = clock_ns();
    let handle = match file_open(path) {
        Some(h) => h,
        None => return 21,
    };
    let mut off = 0usize;
    let mut buf = [0u8; FILE_CHUNK];
    let mut ok = true;
    while off < MODEL_FILE_BYTES {
        let end = off.saturating_add(FILE_CHUNK).min(MODEL_FILE_BYTES);
        match file_read(handle, &mut buf[..end - off]) {
            Some(0) | None => {
                ok = false;
                break;
            }
            Some(n) => off += n,
        }
    }
    let exact = ok && off == MODEL_FILE_BYTES && file_read(handle, &mut buf) == Some(0);
    let _ = handle_close(handle);
    if !exact {
        return 22;
    }
    let ms = ((clock_ns().saturating_sub(t0)) / 1_000_000).min(600_000);
    out("m2: load_probe load_ms=");
    out_dec(ms);
    out("\n");
    ms as isize
}

/// stop this long before `fileio::MAX_OPEN_FILES`, even though the process is
/// `BestEffort`: the exit code is the count, so the guest harness can assert
/// the ceiling without parsing the console.
fn file_probe(path: &[u8], attempts: u64) -> isize {
    let mut held = [u64::MAX; 64];
    let mut opened = 0u64;
    let mut refused_at = attempts;
    for i in 0..attempts.min(held.len() as u64) {
        match file_open(path) {
            Some(h) => {
                held[i as usize] = h;
                opened += 1;
            }
            None => {
                refused_at = i;
                break;
            }
        }
    }
    out("m2: file_probe opened=");
    out_dec(opened);
    out(" refused_at=");
    out_dec(refused_at);
    out("\n");
    for h in held.iter() {
        if *h != u64::MAX {
            let _ = handle_close(*h);
        }
    }
    opened as isize
}

/// Create a region, grant it to `target`, and drop the creator's handle, in a
/// loop. Returns how many cycles succeeded.
///
/// This is the `MUST 2` shape: the grantee's handle pins the frames after the
/// creator closes, so the creator's `max_shm_pages` charge must stay until the
/// region retires. A count equal to the page budget is the pass; anything more
/// means close credited pages the frames still occupy.
fn shm_grant_probe(pages: u64, target: u64, attempts: u64) -> isize {
    let mut created = 0u64;
    for _ in 0..attempts {
        let Some(h) = shm_create(pages, 0) else {
            break;
        };
        if ipc_grant(h, target, 0xB).is_none() {
            let _ = handle_close(h);
            break;
        }
        let _ = handle_close(h);
        created += 1;
    }
    out("m2: shm_grant_probe created=");
    out_dec(created);
    out("\n");
    created as isize
}

/// Stay alive, holding whatever handles were granted to this process, until the
/// harness kills it. Used as the grant target in `shm_grant_probe`.
fn hold(_ms: u64) -> isize {
    // ~200 us per tick, so this is far longer than any test needs.
    sleep_ticks(300_000);
    0
}

fn quota_probe(attempts: u64) -> isize {
    let mut held: [Option<Mapping>; 64] = core::array::from_fn(|_| None);
    let mut created = 0u64;
    let mut refused_at = None;
    for i in 0..attempts.min(64) {
        match Mapping::create(1, SHM_PROT_READ) {
            Ok(m) => {
                held[i as usize] = Some(m);
                created += 1;
            }
            Err(_) => {
                refused_at = Some(i);
                break;
            }
        }
    }
    out("m2: quota_probe created=");
    out_dec(created);
    out(" refused_at=");
    out_dec(refused_at.unwrap_or(attempts));
    out("\n");
    drop(held);
    0
}

fn rogue_write(handle: u64) -> isize {
    let Some(va) = shm_map(handle, 0, SHM_PROT_READ) else {
        return 10;
    };
    if userlib::wake_word(va, 1) != WAIT_ERR {
        let _ = shm_unmap(va);
        return 11;
    }
    unsafe {
        core::ptr::write_volatile(va as *mut u32, 0xCAFE_BABE);
    }
    99
}

#[no_mangle]
pub extern "C" fn prog_main(argc: isize, argv: *const *const u8) -> isize {
    if argc < 2 {
        return 2;
    }
    let mode = unsafe { arg_str(argv, 1) };
    match mode {
        "request" if argc >= 4 => issue_request(
            parse_u64(unsafe { arg_str(argv, 2) }, 0),
            parse_u64(unsafe { arg_str(argv, 3) }, 0),
            if argc >= 5 {
                parse_u64(unsafe { arg_str(argv, 4) }, 1)
            } else {
                1
            },
        ),
        "run" if argc >= 8 => run(
            parse_u64(unsafe { arg_str(argv, 2) }, 0),
            parse_u64(unsafe { arg_str(argv, 3) }, 0),
            parse_u64(unsafe { arg_str(argv, 4) }, 0),
            parse_u64(unsafe { arg_str(argv, 5) }, 0),
            parse_u64(unsafe { arg_str(argv, 6) }, 0),
            parse_u64(unsafe { arg_str(argv, 7) }, 0),
            parse_u64(unsafe { arg_str(argv, 8) }, 0),
            parse_u64(unsafe { arg_str(argv, 9) }, 1),
            false,
            0,
        ),
        "disk_run" if argc >= 8 => run(
            parse_u64(unsafe { arg_str(argv, 2) }, 0),
            parse_u64(unsafe { arg_str(argv, 3) }, 0),
            parse_u64(unsafe { arg_str(argv, 4) }, 0),
            parse_u64(unsafe { arg_str(argv, 5) }, 0),
            parse_u64(unsafe { arg_str(argv, 6) }, 0),
            parse_u64(unsafe { arg_str(argv, 7) }, 0),
            parse_u64(unsafe { arg_str(argv, 8) }, 0),
            parse_u64(unsafe { arg_str(argv, 9) }, 1),
            true,
            parse_u64(unsafe { arg_str(argv, 10) }, 0),
        ),
        "verify" if argc >= 6 => verify(
            parse_u64(unsafe { arg_str(argv, 2) }, 0),
            parse_u64(unsafe { arg_str(argv, 3) }, 0),
            parse_u64(unsafe { arg_str(argv, 4) }, 0),
            parse_u64(unsafe { arg_str(argv, 5) }, 0),
            parse_u64(unsafe { arg_str(argv, 6) }, EXPECTED_BYTE as u64) as u8,
        ),
        "live" if argc >= 10 => live(
            parse_u64(unsafe { arg_str(argv, 2) }, 0),
            parse_u64(unsafe { arg_str(argv, 3) }, 0),
            parse_u64(unsafe { arg_str(argv, 4) }, 0),
            parse_u64(unsafe { arg_str(argv, 5) }, 0),
            parse_u64(unsafe { arg_str(argv, 6) }, 0),
            parse_u64(unsafe { arg_str(argv, 7) }, 0),
            parse_u64(unsafe { arg_str(argv, 8) }, 0),
            parse_u64(unsafe { arg_str(argv, 9) }, 0),
        ),
        "quota_probe" => quota_probe(parse_u64(unsafe { arg_str(argv, 2) }, 64)),
        "file_probe" if argc >= 4 => file_probe(
            unsafe { arg_str(argv, 2) }.as_bytes(),
            parse_u64(unsafe { arg_str(argv, 3) }, 16),
        ),
        "load_probe" if argc >= 3 => load_probe(unsafe { arg_str(argv, 2) }.as_bytes()),
        "shm_grant_probe" if argc >= 5 => shm_grant_probe(
            parse_u64(unsafe { arg_str(argv, 2) }, 1),
            parse_u64(unsafe { arg_str(argv, 3) }, 0),
            parse_u64(unsafe { arg_str(argv, 4) }, 32),
        ),
        "hold" => hold(parse_u64(unsafe { arg_str(argv, 2) }, 60_000)),
        "rogue_write" if argc >= 3 => rogue_write(parse_u64(unsafe { arg_str(argv, 2) }, 0)),
        _ => 2,
    }
}
