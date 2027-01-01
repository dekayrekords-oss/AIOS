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
    REQ_FLAG_PROMPT_TOKENS, REQ_FLAG_STOP_ON_EOS, RESP_STATUS_DONE, RESP_STATUS_ERROR,
    TOPIC_CONTEXT_DELTAS, TOPIC_CONTEXT_NOW, TOPIC_LLM_REQUEST, TOPIC_LLM_RESPONSE,
};
use aios_bus::schema::SchemaExpectation;
use aios_bus::sys::{LatestSubscriber, Mapping, RingPublisher, RingSubscriber};
use aios_gguf::model::{argmax, build_rope, forward_zone, prompt_capacity, rope_table_floats};
use aios_gguf::par::{stop_after, Batch, ChunkStream, Step, Stop, MAX_SLOTS, PREFILL_CHUNK};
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
/// Continuous batching (`par`): each sequence samples at most this many
/// tokens, so the fixed per-sequence id buffer stays small.
const PAR_MAX_TOKENS: usize = TOKENS;
/// One `par` worker serves this long without a request before exiting. The
/// desktop supervisor spawns another when a prompt arrives; a guest test can
/// pass an explicit request count instead.
const PAR_IDLE_NS: u64 = 30_000_000_000;
/// The per-sequence KV arena and the shared forward scratch must fit these
/// fixed buffers. The fixture needs well under them; MODEL-1's loader sizes a
/// real arena and lifts both bounds.
const PAR_ARENA_FLOATS: usize = 1024;
const PAR_SCRATCH_FLOATS: usize = 1024;
const PAR_ROPE_FLOATS: usize = 64;
/// A streamed chunk that cannot enter a full response ring is retried for this
/// long before the worker is declared broken; the helper drains continuously,
/// so reaching it means the transport died.
const PAR_PUBLISH_NS: u64 = 5_000_000_000;
const PAR_RETRY_LIMIT: usize = 256;
const PAR_ADMISSIONS: usize = 4;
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

/// Embedded four-token demo for legacy M2 and desktop par. The opt-in
/// status path has a separate exact-file loader and can never call this.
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
    // Valid disk models can exceed the worker's fixed arena. Let the
    // checked layout and rotation builders refuse them before slicing.
    let mut scratch = layout.split(&mut scratch_buf)?;
    let mut cos = [0f32; 64];
    let mut sin = [0f32; 64];
    let rope = build_rope(cfg, seq_len, &mut cos, &mut sin)?;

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
        if nan_bad != 0 {
            // A numerical failure invalidates the entire turn, including
            // any earlier tokens. Keep the bad-logit count for metrics.
            generated = 0;
            break;
        }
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
        if stop_after(pos, available, generated as u32, max_tokens as u32) != Stop::Continue {
            break;
        }
        if generated < max_tokens {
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
    let mut resp = LlmResponse::final_reply(
        req.req_id,
        req.trace_id,
        req.seq_id,
        generated as u32,
        prefill_ns,
        decode_ns,
        rate,
        if nan_bad == 0 { &text[..written] } else { b"Invalid model output." },
    )
    .map_err(|_| Error::InvalidToken)?;
    if nan_bad != 0 {
        resp.status = aios_bus::m2::RESP_STATUS_ERROR;
    }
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

// Emit a single record only after generating the response. Decimal u64s
// require at most 20 bytes each, so this also fits at u64::MAX.
fn report_live_model(disk: bool, snapshot: u64, start: u64, end: u64) -> bool {
    let mut line = [0u8; 112];
    let mut n = 0;
    for (label, mut v) in [
        (if disk { "M1_DISK ctx_ns=" } else { "M1_MODEL ctx_ns=" }, snapshot),
        (" start_ns=", start),
        (" end_ns=", end),
    ] {
        line[n..n + label.len()].copy_from_slice(label.as_bytes());
        n += label.len();
        let first = n;
        loop {
            line[n] = b'0' + (v % 10) as u8;
            n += 1;
            v /= 10;
            if v == 0 {
                break;
            }
        }
        line[first..n].reverse();
    }
    line[n] = b'\n';
    userlib::write(1, &line[..=n]) == (n + 1) as i64
}

fn projected_stamp(now: &LatestSubscriber) -> Option<u64> {
    let deadline = clock_ns().saturating_add(5_000_000_000);
    let mut raw = [0u8; ContextSnapshot::BYTES];
    for _ in 0..50_000 {
        if clock_ns() >= deadline {
            break;
        }
        if now.latest_seq() != 0 {
            let info = now.latest(clock_ns(), &mut raw).ok()?.info()?;
            let ctx = ContextSnapshot::from_bytes(&raw).ok()?;
            return (info.len == raw.len() && ctx.seq != 0 && ctx.seq == info.trace_id
                && ctx.stamp_ns != 0 && ctx.stamp_ns == info.stamp_ns)
                .then_some(ctx.stamp_ns);
        }
        sleep_ticks(1);
    }
    None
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
    live: bool,
) -> isize {
    // The disk fixture starts its clock just before spawning this ELF.
    // Announce entry before any disk I/O, not after successful inference.
    let launch_map = if live && from_disk {
        use core::sync::atomic::{AtomicU64, Ordering};
        let Ok(m) = Mapping::map(metric_h, SHM_PROT_RW) else { return 9 };
        if m.mapped_len() < (KV_METRIC_WORDS + 1) * 8 || m.base() as usize % 8 != 0 {
            return 9;
        }
        // SAFETY: word 16 is aligned in the mapped page and disjoint from
        // all 16 ordinary metrics. The controller only does atomic loads.
        let ready = unsafe { &*m.base().cast::<AtomicU64>().add(KV_METRIC_WORDS) };
        if ready.compare_exchange(0, 1, Ordering::Release, Ordering::Relaxed).is_err() {
            return 9;
        }
        Some(m)
    } else {
        None
    };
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
    // Only the gated projector can write this new, initially empty topic.
    // For disk_run with a live observer, timestamp the weight load first.
    let mut ctx_ns = 0;
    if live && !from_disk {
        let Some(stamp) = projected_stamp(&now) else { return 12 };
        ctx_ns = stamp;
    }
    let mut delta_raw = [0u8; ContextDelta::BYTES];
    let mut delta_tokens = 0usize;
    while let Ok(read) = deltas.read(&mut delta_raw) {
        match read {
            aios_bus::ring::Read::Sample(info) => {
                if info.len == ContextDelta::BYTES && ContextDelta::from_bytes(&delta_raw).is_ok() {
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
    let metric_map = if let Some(m) = launch_map {
        let Some(stamp) = projected_stamp(&now) else { return 12 };
        ctx_ns = stamp;
        Some(m)
    } else if metric_h != 0 {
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
                Ok(aios_bus::ring::Read::Sample(info)) if info.len == LlmRequest::BYTES => {
                    if let Ok(r) = LlmRequest::from_bytes(&req_raw) {
                        req = Some(r);
                        break;
                    }
                }
                // A partial record cannot supply an identity or extend the deadline.
                Ok(_) => {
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
        let inference_start = if live { clock_ns() } else { 0 };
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
        if live && !report_live_model(from_disk, ctx_ns, inference_start, clock_ns()) {
            return 12;
        }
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

// ---------------------------------------------------------------------------
// `par`: continuous batching
// ---------------------------------------------------------------------------

/// One sequence's private KV and request state. The weights, RoPE tables and
/// forward scratch are shared by the batch; only K/V and the sampler state are
/// per sequence.
// BEGIN PAR ENGINE
struct ParSeq<'a> {
    kv: KvCache<'a>,
    active: bool,
    req_id: u64,
    trace_id: u64,
    seq_id: u32,
    flags: u32,
    prompt_ids: [u32; 48],
    prompt_len: usize,
    prompt_next: usize,
    pos: usize,
    available: usize,
    max_tokens: usize,
    ids: [u32; PAR_MAX_TOKENS],
    generated: usize,
    /// Decoded-prefix streaming: bytes emitted so far and the next chunk index.
    /// The index counts published chunks, so a token that decodes to no bytes
    /// leaves no gap in the stream.
    chunks: ChunkStream,
    prefill_start: u64,
    prefill_ns: u64,
    decode_start: u64,
    admitted_ns: u64,
    first_ns: u64,
    /// The last token sampled for this sequence, still to be forwarded. The
    /// shared forward scratch holds one slot's logits at a time, so a unit
    /// forwards and then samples without another slot in between; the sample
    /// waits here for the next unit.
    pending: u32,
}

impl<'a> ParSeq<'a> {
    fn new(kv: KvCache<'a>) -> Self {
        Self {
            kv,
            active: false,
            req_id: 0,
            trace_id: 0,
            seq_id: 0,
            flags: 0,
            prompt_ids: [0; 48],
            prompt_len: 0,
            prompt_next: 0,
            pos: 0,
            available: 0,
            max_tokens: 0,
            ids: [0; PAR_MAX_TOKENS],
            generated: 0,
            chunks: ChunkStream::new(),
            prefill_start: 0,
            prefill_ns: 0,
            decode_start: 0,
            admitted_ns: 0,
            first_ns: 0,
            pending: 0,
        }
    }

    /// Retire even a refused, partially initialized or already idle slot.
    /// The next sequence must never inherit the previous caller's values.
    fn cancel(&mut self) {
        self.kv.retire_request();
        self.prompt_ids.fill(0);
        self.ids.fill(0);
        self.req_id = 0;
        self.trace_id = 0;
        self.seq_id = 0;
        self.flags = 0;
        self.prompt_len = 0;
        self.prompt_next = 0;
        self.pos = 0;
        self.available = 0;
        self.max_tokens = 0;
        self.generated = 0;
        self.chunks.reset();
        self.prefill_start = 0;
        self.prefill_ns = 0;
        self.decode_start = 0;
        self.admitted_ns = 0;
        self.first_ns = 0;
        self.pending = 0;
        self.active = false;
        core::hint::black_box(&*self);
    }
}


fn clear_par_scratch(s: &mut aios_gguf::Scratch<'_>) {
    for buf in [
        &mut *s.x, &mut *s.xb, &mut *s.xb2, &mut *s.hb, &mut *s.hb2,
        &mut *s.q, &mut *s.k, &mut *s.v, &mut *s.norm, &mut *s.att, &mut *s.logits,
    ] {
        buf.fill(0.0);
        core::hint::black_box(&*buf);
    }
}

/// Carve one sequence's six KV slices out of its arena chunk.
fn carve_kv<'a>(
    cfg: &ModelConfig,
    chunk: &'a mut [f32],
    seq_len: usize,
) -> Result<KvCache<'a>, Error> {
    let row = |cap: usize| -> Result<usize, Error> {
        cap.checked_mul(cfg.layers)
            .and_then(|n| n.checked_mul(cfg.kv_dim()))
            .ok_or(Error::Overflow)
    };
    let pinned = row(2)?;
    let delta = row(2)?;
    let ephemeral = row(seq_len)?;
    let need = pinned
        .checked_add(delta)
        .and_then(|n| n.checked_add(ephemeral))
        .and_then(|n| n.checked_mul(2))
        .ok_or(Error::Overflow)?;
    if chunk.len() < need {
        return Err(Error::BufferTooSmall);
    }
    let (pk, rest) = chunk.split_at_mut(pinned);
    let (pv, rest) = rest.split_at_mut(pinned);
    let (dk, rest) = rest.split_at_mut(delta);
    let (dv, rest) = rest.split_at_mut(delta);
    let (ek, rest) = rest.split_at_mut(ephemeral);
    let (ev, _) = rest.split_at_mut(ephemeral);
    KvCache::new(cfg, pk, pv, dk, dv, ek, ev, 2, 2, seq_len)
}

/// Publish one response, yielding while the ring is full. A streamed token is
/// never dropped for a full ring; only a transport that stays full until the
/// deadline is treated as dead.
fn publish_par(resp_pub: &mut RingPublisher, raw: &[u8], req_id: u64) -> Result<(), isize> {
    let deadline = clock_ns().saturating_add(PAR_PUBLISH_NS);
    // Apply both bounds. A frozen clock must not trap a control thread,
    // and a closed/corrupt mapping cannot recover by busy retry.
    for _ in 0..PAR_RETRY_LIMIT {
        match resp_pub.publish(raw, clock_ns(), req_id) {
            Ok(_) => return Ok(()),
            Err(aios_bus::Error::Full) => {}
            Err(_) => return Err(10),
        }
        if clock_ns() >= deadline { return Err(10); }
        yield_();
        if resp_pub.is_closed() { return Err(10); }
    }
    Err(10)
}

/// A per-request failure (bad prompt) settles that one request without taking
/// the batch down.
fn reply_par_error(
    resp_pub: &mut RingPublisher,
    req: &LlmRequest,
    reason: &[u8],
) -> Result<(), isize> {
    publish_par_error(resp_pub, req.req_id, req.trace_id, req.seq_id, reason)
}

fn publish_par_error(
    resp_pub: &mut RingPublisher,
    req_id: u64,
    trace_id: u64,
    seq_id: u32,
    reason: &[u8],
) -> Result<(), isize> {
    let mut resp = LlmResponse {
        req_id,
        trace_id,
        seq_id,
        tokens_generated: 0,
        prefill_ns: 0,
        decode_ns: 0,
        tok_per_sec_x100: 0,
        status: RESP_STATUS_ERROR,
        chunk_index: 0,
        chunk_token_count: 0,
        text: [0u8; LlmResponse::TEXT_BYTES],
        chunk_tokens: [0u32; 2],
    };
    let n = reason.len().min(resp.text.len());
    resp.text[..n].copy_from_slice(&reason[..n]);
    let mut raw = [0u8; LlmResponse::BYTES];
    resp.to_bytes(&mut raw).map_err(|_| 10isize)?;
    publish_par(resp_pub, &raw, req_id)
}

/// Refuse one request whose prompt does not fit, using the same reply text as
/// the prompt-length fix. Unlike the `run` path this cannot end the worker: a
/// full response ring is retried like any streamed token, so a refusal that
/// arrives while four sequences are decoding does not take the batch down.
fn refuse_par_too_long(
    resp_pub: &mut RingPublisher,
    req: &LlmRequest,
    needed: u32,
    limit: u32,
    bytes: bool,
) -> Result<(), isize> {
    let resp = LlmResponse::prompt_too_long(
        req.req_id,
        req.trace_id,
        req.seq_id,
        needed,
        limit,
        if bytes { b" bytes" } else { b" tokens" },
    )
    .map_err(|_| 10isize)?;
    let mut raw = [0u8; LlmResponse::BYTES];
    resp.to_bytes(&mut raw).map_err(|_| 10isize)?;
    publish_par(resp_pub, &raw, req.req_id)
}

fn read_par_request(sub: &RingSubscriber, raw: &mut [u8; LlmRequest::BYTES]) -> Option<LlmRequest> {
    // Return to the scheduler after a short read so another active slot
    // can make progress even if the producer keeps sending partial records.
    match sub.read(raw) {
        Ok(aios_bus::ring::Read::Sample(info)) if info.len == LlmRequest::BYTES => {
            LlmRequest::from_bytes(raw).ok()
        }
        _ => None,
    }
}

/// Prepare one admitted request: reset its zones, add the context rows, and
/// stage the prompt. A refusal publishes one reply and leaves the slot free.
#[allow(clippy::too_many_arguments)]
fn admit_par(
    seq: &mut ParSeq<'_>,
    batch: &mut Batch,
    loaded: &Loaded<'_>,
    req: &LlmRequest,
    delta_tokens: usize,
    resp_pub: &mut RingPublisher,
    seq_len: usize,
) -> Result<bool, isize> {
    let cfg = &loaded.cfg;
    let context_tokens = 1 + delta_tokens.min(2);
    let units = aios_bus::m2::prompt_len(req.flags);
    let bytes_per_unit = if req.flags & REQ_FLAG_PROMPT_TOKENS != 0 { 4 } else { 1 };
    if units > req.prompt.len() / bytes_per_unit {
        reply_par_error(resp_pub, req, b"invalid prompt length")?;
        return Ok(false);
    }
    seq.cancel();
    let dim = cfg.kv_dim().min(8);
    for index in 0..context_tokens {
        let zone = if index == 0 {
            Zone::Pinned
        } else {
            Zone::Delta
        };
        if seq.kv.begin_token(zone).is_err() {
            return Err(9);
        }
        for layer in 0..cfg.layers {
            let zeros = [0f32; 8];
            if seq
                .kv
                .write_layer(zone, layer, &zeros[..dim], &zeros[..dim])
                .is_err()
            {
                return Err(9);
            }
        }
    }

    let mut prompt_len = 0usize;
    if req.flags & REQ_FLAG_PROMPT_TOKENS != 0 {
        while prompt_len < seq.prompt_ids.len() {
            match req.prompt_token(prompt_len) {
                Some(id) => {
                    seq.prompt_ids[prompt_len] = id;
                    prompt_len += 1;
                }
                None => break,
            }
        }
    } else {
        let text = req.prompt_text();
        let tokenizer = match aios_gguf::Tokenizer::new(&loaded.gguf) {
            Ok(t) => t,
            Err(_) => {
                reply_par_error(resp_pub, req, b"the model has no tokenizer")?;
                return Ok(false);
            }
        };
        match tokenizer.encode(text, &mut seq.prompt_ids) {
            Ok(n) => prompt_len = n,
            Err(Error::BufferTooSmall) => {
                let limit = prompt_capacity(seq_len, context_tokens).min(seq.prompt_ids.len());
                refuse_par_too_long(
                    resp_pub,
                    req,
                    u32::try_from(text.len()).unwrap_or(u32::MAX),
                    u32::try_from(limit).unwrap_or(u32::MAX),
                    true,
                )?;
                return Ok(false);
            }
            Err(_) => {
                reply_par_error(
                    resp_pub,
                    req,
                    b"the prompt is not in the model's vocabulary",
                )?;
                return Ok(false);
            }
        }
    }
    if prompt_len == 0 {
        reply_par_error(resp_pub, req, b"the prompt has no tokens")?;
        return Ok(false);
    }
    let available = prompt_capacity(seq_len, context_tokens);
    if prompt_len > available {
        refuse_par_too_long(
            resp_pub,
            req,
            u32::try_from(prompt_len).unwrap_or(u32::MAX),
            u32::try_from(available).unwrap_or(u32::MAX),
            false,
        )?;
        return Ok(false);
    }
    for &id in &seq.prompt_ids[..prompt_len] {
        if id as usize >= cfg.vocab_size {
            reply_par_error(
                resp_pub,
                req,
                b"the prompt contains a token the model does not know",
            )?;
            return Ok(false);
        }
    }

    let max_tokens = (req.max_tokens as usize).min(PAR_MAX_TOKENS).max(1);
    if batch.admit(prompt_len, max_tokens as u32).is_none() {
        // The caller only admits while `free_slots() > 0`, so this is a policy
        // bug, never a busy refusal. A request that does not fit waits in the
        // request ring, in FIFO order.
        return Err(12);
    }
    seq.active = true;
    seq.req_id = req.req_id;
    seq.trace_id = req.trace_id;
    seq.seq_id = req.seq_id;
    seq.flags = req.flags;
    seq.prompt_len = prompt_len;
    seq.prompt_next = 0;
    seq.pos = context_tokens;
    seq.available = available;
    seq.max_tokens = max_tokens;
    seq.generated = 0;
    seq.chunks.reset();
    seq.prefill_start = clock_ns();
    seq.prefill_ns = 0;
    seq.decode_start = 0;
    seq.admitted_ns = seq.prefill_start;
    seq.first_ns = 0;
    Ok(true)
}

/// Finish one sequence: a DONE reply (its text already streamed in chunks),
/// then free the slot so a queued request can join on the next pass.
fn finish_par(
    seq: &mut ParSeq<'_>,
    slot: usize,
    batch: &mut Batch,
    resp_pub: &mut RingPublisher,
) -> Result<(), isize> {
    let now = clock_ns();
    let decode_ns = if seq.decode_start == 0 {
        0
    } else {
        now.saturating_sub(seq.decode_start)
    };
    let rate = if decode_ns == 0 {
        0
    } else {
        ((seq.generated as u64) * 100_000_000 / decode_ns) as u32
    };
    let resp = LlmResponse::final_reply(
        seq.req_id,
        seq.trace_id,
        seq.seq_id,
        seq.generated as u32,
        seq.prefill_ns,
        decode_ns,
        rate,
        b"",
    )
    .map_err(|_| 10isize)?;
    let mut raw = [0u8; LlmResponse::BYTES];
    resp.to_bytes(&mut raw).map_err(|_| 10isize)?;
    publish_par(resp_pub, &raw, seq.req_id)?;

    let first_ns = if seq.first_ns == 0 { now } else { seq.first_ns };
    out("m2: par req=");
    out_dec(seq.req_id);
    out(" tokens=");
    out_dec(seq.generated as u64);
    out(" first_ms=");
    out_dec(first_ns.saturating_sub(seq.admitted_ns) / 1_000_000);
    out(" total_ms=");
    out_dec(now.saturating_sub(seq.admitted_ns) / 1_000_000);
    out("\n");

    seq.cancel();
    batch.complete(slot);
    Ok(())
}

/// One unit of work for one sequence. `Step::Prefill` forwards a bounded
/// prompt chunk; `Step::Decode` samples and streams one token, then forwards it
/// for the next step.
#[allow(clippy::too_many_arguments)]
/// Sample from the logits of the forward that just ran for `seq`, stream the
/// new text, and remember the token for the next unit. Returns `false` when the
/// sequence is finished (end of text, budget or context) and its slot is free.
fn sample_par(
    seq: &mut ParSeq<'_>,
    slot: usize,
    batch: &mut Batch,
    loaded: &Loaded<'_>,
    scratch: &mut aios_gguf::Scratch<'_>,
    resp_pub: &mut RingPublisher,
    seq_len: usize,
) -> Result<bool, isize> {
    let id = match argmax(scratch.logits) {
        Ok(id) => id as u32,
        Err(Error::NonFiniteLogits) => {
            // Earlier valid chunks may already be visible. End only this
            // request, before advancing its token count or publishing DONE.
            publish_par_error(
                resp_pub,
                seq.req_id,
                seq.trace_id,
                seq.seq_id,
                b"Invalid model output.",
            )?;
            seq.cancel();
            batch.complete(slot);
            return Ok(false);
        }
        Err(_) => return Err(9),
    };
    let eos = if seq.flags & REQ_FLAG_STOP_ON_EOS != 0 {
        aios_gguf::Tokenizer::new(&loaded.gguf)
            .ok()
            .and_then(|t| t.eos())
    } else {
        None
    };
    if Some(id as usize) == eos {
        finish_par(seq, slot, batch, resp_pub)?;
        return Ok(false);
    }
    seq.ids[seq.generated] = id;
    seq.generated += 1;
    seq.pending = id;
    batch.note_decoded(slot);
    if seq.first_ns == 0 {
        seq.first_ns = clock_ns();
    }

    // The panel gets the new text bytes, not the whole prefix: decode the
    // growing sequence and send only what is new.
    let tokenizer = aios_gguf::Tokenizer::new(&loaded.gguf).map_err(|_| 9isize)?;
    let mut text = [0u8; LlmResponse::TEXT_BYTES];
    let written = tokenizer
        .decode(&seq.ids[..seq.generated], &mut text)
        .map_err(|_| 9isize)?;
    if let Some((index, new_text)) = seq.chunks.next(&text[..written]) {
        // The panel receives chunks numbered by what was published, so a
        // token that decodes to nothing does not leave a hole it would reject.
        let chunk = LlmResponse::chunk(
            seq.req_id,
            seq.trace_id,
            seq.seq_id,
            index,
            &seq.ids[seq.generated - 1..seq.generated],
            new_text,
        )
        .map_err(|_| 10isize)?;
        let mut raw = [0u8; LlmResponse::BYTES];
        chunk.to_bytes(&mut raw).map_err(|_| 10isize)?;
        publish_par(resp_pub, &raw, seq.req_id)?;
    }
    yield_();
    // A peer can close while its last chunk is being consumed. Check now
    // instead of generating a final frame or yielding a second time.
    if resp_pub.is_closed() { return Err(10); }

    if stop_after(
        seq.pos,
        seq_len,
        seq.generated as u32,
        seq.max_tokens as u32,
    ) != Stop::Continue
    {
        finish_par(seq, slot, batch, resp_pub)?;
        return Ok(false);
    }
    Ok(true)
}

/// One unit of work for one sequence, with the shared scratch kept coherent.
///
/// `Step::Prefill` forwards a bounded prompt chunk; when that chunk finishes
/// the prompt, the logits of its last token are live, so the first token is
/// sampled right there. `Step::Decode` forwards the token sampled by the
/// previous unit and samples the next one. Forwarding and sampling always sit
/// next to each other, so no other slot can overwrite the logits in between.
#[allow(clippy::too_many_arguments)]
fn step_par(
    seq: &mut ParSeq<'_>,
    step: Step,
    slot: usize,
    batch: &mut Batch,
    loaded: &Loaded<'_>,
    scratch: &mut aios_gguf::Scratch<'_>,
    rope: &aios_gguf::model::RopeTables<'_>,
    resp_pub: &mut RingPublisher,
    seq_len: usize,
) -> Result<(), isize> {
    let cfg = &loaded.cfg;
    match step {
        Step::Prefill { count } => {
            debug_assert!(count <= PREFILL_CHUNK);
            for _ in 0..count {
                let id = seq.prompt_ids[seq.prompt_next] as usize;
                forward_zone(
                    &loaded.gguf,
                    cfg,
                    id,
                    seq.pos,
                    &mut seq.kv,
                    scratch,
                    rope,
                    Zone::Ephemeral,
                    CpuCaps::BASELINE,
                )
                .map_err(|_| 9isize)?;
                seq.prompt_next += 1;
                seq.pos += 1;
            }
            if seq.prompt_next < seq.prompt_len {
                return Ok(());
            }
            let now = clock_ns();
            seq.prefill_ns = now.saturating_sub(seq.prefill_start);
            seq.decode_start = now;
            let _ = sample_par(seq, slot, batch, loaded, scratch, resp_pub, seq_len)?;
        }
        Step::Decode => {
            if seq.pos >= seq_len {
                finish_par(seq, slot, batch, resp_pub)?;
                return Ok(());
            }
            forward(
                &loaded.gguf,
                cfg,
                seq.pending as usize,
                seq.pos,
                &mut seq.kv,
                scratch,
                rope,
                CpuCaps::BASELINE,
            )
            .map_err(|_| 9isize)?;
            seq.pos += 1;
            let _ = sample_par(seq, slot, batch, loaded, scratch, resp_pub, seq_len)?;
        }
    }
    Ok(())
}

// END PAR ENGINE
// BEGIN STATUS CORE
// Host coverage extracts this complete module. No OS calls, allocator,
// grant acquisition, actuation or demo fallback are available here.
mod status {
    use aios_bus::m2::{
        prompt_len, with_prompt_len, LlmRequest, LlmResponse, NO_STOP_TOKEN, RESP_STATUS_ERROR,
    };
    use aios_gguf::fixture::{status as reference, STATUS_BYTES};
    use aios_gguf::model::{argmax, build_rope};
    use aios_gguf::{forward, CpuCaps, Gguf, KvCache, ScratchLayout, Tokenizer};

    const MODEL: &[u8] = b"/data/STATUS.GGUF";
    const CTX: usize = 16;

    // No partial reads, trailing data, implicit zero fill or unchecked close.
    // Only the caller's private copy is consumed by the model.
    fn read_exact(
        out: &mut [u8],
        open: impl FnOnce(&[u8]) -> Option<u64>,
        mut read: impl FnMut(u64, &mut [u8]) -> Option<usize>,
        close: impl FnOnce(u64) -> bool,
    ) -> Option<()> {
        let handle = open(MODEL)?;
        let count = (|| {
            let mut at = 0;
            while at < out.len() {
                let n = read(handle, &mut out[at..])?;
                if n == 0 || n > out.len() - at {
                    return None;
                }
                at += n;
            }
            read(handle, &mut [0])
        })();
        if !close(handle) || count != Some(0) {
            return None;
        }
        let mut known = [0; STATUS_BYTES];
        (reference(&mut known).ok()? == out).then_some(())
    }

    fn classify<'a>(bytes: &'a [u8], req: &LlmRequest) -> Option<&'a [u8]> {
        let len = prompt_len(req.flags);
        if req.flags != with_prompt_len(0, len)? || req.max_tokens != 1
            || req.stop_token != NO_STOP_TOKEN || len > req.prompt.len()
            || req.prompt[len..].iter().any(|&b| b != 0)
        {
            return None;
        }
        let prompt = core::str::from_utf8(&req.prompt[..len]).ok()?;
        let gguf = Gguf::parse(bytes).ok()?;
        let cfg = gguf.config().ok()?;
        cfg.validate().ok()?;
        let words = Tokenizer::new(&gguf).ok()?;
        let mut ids = [0; CTX];
        ids[0] = words.bos()?;
        let mut n = 1;
        for word in prompt.split_ascii_whitespace() {
            if n >= CTX - 1 {
                return None;
            }
            // Special and output-only tokens are never legal inputs.
            ids[n] = (8..words.vocab_size()).find(|&id| {
                words.token(id).is_ok_and(|w| w.eq_ignore_ascii_case(word.as_bytes()))
            })?;
            n += 1;
        }
        if n == 1 {
            return None;
        }
        ids[n] = 3; // Every query ends at <class>, independent of the prompt.
        let mut scratch_buf = [0.0; 128];
        let mut scratch = ScratchLayout::new(&cfg, CTX).ok()?.split(&mut scratch_buf).ok()?;
        let (mut cos, mut sin) = ([0.0; 64], [0.0; 64]);
        let rope = build_rope(&cfg, CTX, &mut cos, &mut sin).ok()?;
        let (mut pk, mut pv, mut dk, mut dv) = ([0.0; 4], [0.0; 4], [0.0; 4], [0.0; 4]);
        let (mut ek, mut ev) = ([0.0; 4 * CTX], [0.0; 4 * CTX]);
        let mut kv = KvCache::new(
            &cfg, &mut pk, &mut pv, &mut dk, &mut dv, &mut ek, &mut ev, 1, 1, CTX,
        ).ok()?;
        for (pos, &id) in ids[..=n].iter().enumerate() {
            forward(&gguf, &cfg, id, pos, &mut kv, &mut scratch, &rope, CpuCaps::BASELINE).ok()?;
        }
        let win = argmax(scratch.logits).ok()?;
        let best = scratch.logits[win];
        if !(4..8).contains(&win) || best <= 0.0
            || (4..8).any(|i| i != win && best - scratch.logits[i] < 0.01)
        {
            return None;
        }
        words.token(win).ok()
    }

    pub(super) fn reply(
        req: &LlmRequest,
        open: impl FnOnce(&[u8]) -> Option<u64>,
        read: impl FnMut(u64, &mut [u8]) -> Option<usize>,
        close: impl FnOnce(u64) -> bool,
    ) -> Option<LlmResponse> {
        let mut file = [0; STATUS_BYTES];
        let (text, count): (&[u8], u32) = if read_exact(&mut file, open, read, close).is_none() {
            (b"model unavailable", 0)
        } else if let Some(answer) = classify(&file, req) {
            (answer, 1)
        } else {
            (b"no classification", 0)
        };
        let mut resp = LlmResponse::final_reply(
            req.req_id, req.trace_id, req.seq_id, count, 0, 0, 0, text,
        ).ok()?;
        if count == 0 {
            resp.status = RESP_STATUS_ERROR;
        }
        Some(resp)
    }
}
// END STATUS CORE

// The trusted supervisor supplies four distinct, correctly sized M2 grants.
// As in par, the request tail is exclusive, and the response pair is fresh
// and single writer. There is no desktop switch to supply these to status.
fn worker_io(
    [req_data_h, req_tail_h, resp_data_h, resp_tail_h]: [u64; 4],
) -> Result<(RingSubscriber, RingPublisher), isize> {
    let req_cfg = topic_config(TOPIC_LLM_REQUEST).ok_or(3isize)?;
    let requests = unsafe {
        RingSubscriber::open_sized(
            req_data_h,
            req_cfg.required_bytes().map_err(|_| 3isize)?,
            req_tail_h,
            Some(SchemaExpectation::new(
                aios_bus::m2::LLM_REQUEST_SCHEMA_ID,
                aios_bus::m2::SCHEMA_VERSION,
            )),
        )
    }.map_err(|_| 6isize)?;
    let resp_cfg = topic_config(TOPIC_LLM_RESPONSE).ok_or(3isize)?;
    let publisher = RingPublisher::open(
        resp_data_h,
        resp_cfg.required_bytes().map_err(|_| 3isize)?,
        resp_tail_h,
        resp_cfg,
    ).map_err(|_| 7isize)?;
    Ok((requests, publisher))
}

// Explicit, advisory-only, one prequeued request. No snapshot, delta, output
// control or metric grants. Invalid model or input publishes zero tokens and
// exits nonzero. Timings stay zero because this is no throughput benchmark.
fn status_once(handles: [u64; 4]) -> isize {
    let (requests, mut publisher) = match worker_io(handles) {
        Ok(pair) => pair,
        Err(code) => return code,
    };
    let Some(req) = read_par_request(&requests, &mut [0; LlmRequest::BYTES]) else {
        return 8;
    };
    let Some(resp) = status::reply(&req, file_open, file_read, handle_close) else {
        return 9;
    };
    let mut raw = [0; LlmResponse::BYTES];
    let ok = resp.status == RESP_STATUS_DONE;
    if resp.to_bytes(&mut raw).is_err() || publisher.publish(&raw, clock_ns(), req.trace_id).is_err() {
        return 10;
    }
    if ok { 0 } else { 11 }
}

/// `par`: one model load, as many sequences as the arena holds, and
/// each request streamed as it decodes.
///
/// `requests == 0` means serve until `idle_ms` passes without activity (the
/// desktop case); a positive count makes a guest check deterministic.
#[allow(clippy::too_many_arguments)]
fn par(
    now_h: u64,
    delta_data_h: u64,
    delta_tail_h: u64,
    req_data_h: u64,
    req_tail_h: u64,
    resp_data_h: u64,
    resp_tail_h: u64,
    metric_h: u64,
    requests: u64,
    idle_ms: u64,
) -> isize {
    let _ = now_h; // par reads the delta ring; the snapshot is the live path's job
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
    // Drain at most the ring capacity even with a continuously writing peer.
    for _ in 0..aios_bus::m2::RING_SLOTS {
        let Ok(aios_bus::ring::Read::Sample(info)) = deltas.read(&mut delta_raw) else { break };
        if info.len == ContextDelta::BYTES && ContextDelta::from_bytes(&delta_raw).is_ok() {
            delta_tokens += 1;
        }
    }

    let (requests_sub, mut resp_pub) =
        match worker_io([req_data_h, req_tail_h, resp_data_h, resp_tail_h]) {
            Ok(pair) => pair,
            Err(code) => return code,
        };

    let mut model_buf = [0u8; 4096];
    let loaded = match load_model(&mut model_buf) {
        Ok(l) => l,
        Err(_) => return 8,
    };
    let cfg = &loaded.cfg;
    let seq_len = cfg.context_len.min(MAX_SEQ);
    let layout = match ScratchLayout::new(cfg, seq_len) {
        Ok(l) => l,
        Err(_) => return 8,
    };
    if layout.total_floats() > PAR_SCRATCH_FLOATS {
        return 8;
    }
    let mut scratch_buf = [0f32; PAR_SCRATCH_FLOATS];
    let mut scratch = match layout.split(&mut scratch_buf[..layout.total_floats()]) {
        Ok(s) => s,
        Err(_) => return 8,
    };
    let pairs = rope_table_floats(cfg, seq_len);
    if pairs > PAR_ROPE_FLOATS {
        return 8;
    }
    let mut cos = [0f32; PAR_ROPE_FLOATS];
    let mut sin = [0f32; PAR_ROPE_FLOATS];
    let rope = match build_rope(cfg, seq_len, &mut cos[..pairs], &mut sin[..pairs]) {
        Ok(r) => r,
        Err(_) => return 8,
    };

    // One arena carved into whole per-sequence KV chunks. The admission
    // policy computes how many fit; this loop builds exactly that many
    // sequences and leaves the rest of the fixed bookkeeping idle.
    let mut arena = [0f32; PAR_ARENA_FLOATS];
    let per_seq_bytes =
        aios_gguf::par::per_seq_kv_bytes(cfg.layers as usize, cfg.kv_dim(), seq_len);
    if per_seq_bytes == 0 || per_seq_bytes > core::mem::size_of_val(&arena) {
        return 8;
    }
    // BEGIN PAR CAPACITY
    let mut batch = Batch::for_arena(core::mem::size_of_val(&arena), per_seq_bytes);
    // END PAR CAPACITY
    let max_active = batch.capacity();
    let chunk = PAR_ARENA_FLOATS / max_active;
    let mut seqs: [Option<ParSeq<'_>>; MAX_SLOTS] = core::array::from_fn(|_| None);
    {
        let mut chunks = arena.chunks_mut(chunk);
        for slot in seqs.iter_mut().take(max_active) {
            let Some(chunk) = chunks.next() else {
                return 8;
            };
            let kv = match carve_kv(cfg, chunk, seq_len) {
                Ok(kv) => kv,
                Err(_) => return 8,
            };
            *slot = Some(ParSeq::new(kv));
        }
    }

    let metric_map = if metric_h != 0 {
        match Mapping::map(metric_h, SHM_PROT_RW) {
            Ok(m) => Some(m),
            Err(_) => return 9,
        }
    } else {
        None
    };

    // BEGIN PAR SERVICE LOOP
    let mut served = 0u64;
    let mut done = 0u64;
    let mut refused = 0u64;
    let idle_ns = if idle_ms == 0 {
        PAR_IDLE_NS
    } else {
        idle_ms.saturating_mul(1_000_000)
    };
    let mut last_activity = clock_ns();
    let mut exit_code = 0isize;
    'batch: loop {
        if resp_pub.is_closed() {
            exit_code = 10;
            break;
        }
        // Admission between steps: a request that arrived while the batch was
        // decoding joins as soon as a slot is free. A request that does not
        // fit stays in the ring, in FIFO order; it is never refused for being
        // busy.
        // Charge every attempt to this round, including refusals. Otherwise
        // a stream of invalid prompts can indefinitely starve active slots.
        for _ in 0..batch.free_slots().min(PAR_ADMISSIONS) {
            // Leave later requests in the ring for their intended consumer.
            if resp_pub.is_closed() {
                exit_code = 10;
                break 'batch;
            }
            if requests != 0 && served >= requests {
                break;
            }
            let Some(slot) = seqs
                .iter()
                .position(|s| !s.as_ref().is_some_and(|seq| seq.active))
            else {
                break;
            };
            let mut raw = [0u8; LlmRequest::BYTES];
            let Some(req) = read_par_request(&requests_sub, &mut raw) else {
                break;
            };
            let Some(seq) = seqs[slot].as_mut() else {
                exit_code = 12;
                break 'batch;
            };
            match admit_par(
                seq,
                &mut batch,
                &loaded,
                &req,
                delta_tokens,
                &mut resp_pub,
                seq_len,
            ) {
                Ok(true) => {
                    served += 1;
                    last_activity = clock_ns();
                }
                Ok(false) => {
                    seq.cancel();
                    refused += 1;
                    last_activity = clock_ns();
                }
                Err(code) => {
                    exit_code = code;
                    break 'batch;
                }
            }
        }

        // Yield to the control plane and admit fresh work between every
        // bounded chunk, even when only one long sequence is runnable.
        let mut stepped = false;
        if batch.active() != 0 {
            let Some((slot, step)) = batch.step() else {
                exit_code = 12;
                break 'batch;
            };
            stepped = true;
            let Some(seq) = seqs[slot].as_mut() else {
                exit_code = 12;
                break 'batch;
            };
            if let Err(code) = step_par(
                seq,
                step,
                slot,
                &mut batch,
                &loaded,
                &mut scratch,
                &rope,
                &mut resp_pub,
                seq_len,
            ) {
                exit_code = code;
                break 'batch;
            }
            clear_par_scratch(&mut scratch);
            if !seq.active {
                done += 1;
            }
            last_activity = clock_ns();
        }
        if requests > 0 && done >= requests {
            break;
        }
        if !stepped && clock_ns().saturating_sub(last_activity) >= idle_ns {
            break;
        }
        yield_();
    }

    // Cancellation path: every exit — idle, request count, or a transport
    // error — releases the running sequences and their KV in one place.
    for seq in seqs.iter_mut().flatten() {
        seq.cancel();
    }
    batch.cancel_all();
    clear_par_scratch(&mut scratch);

    // END PAR SERVICE LOOP
    // Publish the counters before any exit path returns: a failed run is the
    // one whose numbers matter most, and returning early used to leave the
    // metric region reading all zeroes.
    if let Some(map) = &metric_map {
        let words = unsafe { core::slice::from_raw_parts_mut(map.base() as *mut u64, 8) };
        words[0] = done;
        words[1] = batch.max_active_seen() as u64;
        words[2] = served;
        words[3] = refused;
        words[4] = exit_code as u64;
    }
    if exit_code != 0 {
        return exit_code;
    }
    out("m2: llm_par served=");
    out_dec(served);
    out(" done=");
    out_dec(done);
    out(" max_active=");
    out_dec(batch.max_active_seen() as u64);
    out(" refused=");
    out_dec(refused);
    out("\n");
    if requests > 0 && done == 0 {
        return 11;
    }
    0
}

/// Seed `count` distinct requests for the continuous-batching guest check.
fn issue_par_requests(data_h: u64, tail_h: u64, count: u64, base_id: u64) -> isize {
    let cfg = match topic_config(TOPIC_LLM_REQUEST) {
        Some(c) => c,
        None => return 3,
    };
    let len = match cfg.required_bytes() {
        Ok(n) => n,
        Err(_) => return 3,
    };
    let mut pub_ = match RingPublisher::open(data_h, len, tail_h, cfg) {
        Ok(p) => p,
        Err(_) => return 4,
    };
    let mut raw = [0u8; LlmRequest::BYTES];
    for i in 0..count.max(1) {
        let mut req = LlmRequest {
            req_id: base_id.wrapping_add(i),
            trace_id: 0xA11CE,
            max_tokens: TOKENS as u32,
            flags: REQ_FLAG_PROMPT_TOKENS | REQ_FLAG_STOP_ON_EOS,
            prompt: [0; 192],
            seq_id: 7 + i as u32,
            stop_token: NO_STOP_TOKEN,
        };
        if req.set_prompt_tokens(PROMPT_IDS).is_err() || req.to_bytes(&mut raw).is_err() {
            return 5;
        }
        if pub_.publish(&raw, clock_ns(), req.req_id).is_err() {
            return 6;
        }
    }
    0
}

/// Read the response ring from an independent process and require `expected`
/// distinct DONE replies. Prints per-request stream latency and total text.
fn par_verify(data_h: u64, tail_h: u64, expected: u64) -> isize {
    let cfg = match topic_config(TOPIC_LLM_RESPONSE) {
        Some(c) => c,
        None => return 3,
    };
    let len = match cfg.required_bytes() {
        Ok(n) => n,
        Err(_) => return 3,
    };
    // The publisher initialises the ring; retry until the par worker's open
    // has happened (or the deadline passes). The verifier starts BEFORE the
    // worker, so the first attempts map an uninitialised header and fail.
    // `open_sized_borrowed` leaves the granted handles intact across a failed
    // attach; `open_sized` (owned) would close them on the first failure and
    // every retry would then read a dead handle.
    let open_deadline = clock_ns().saturating_add(10_000_000_000);
    let sub = loop {
        match unsafe {
            RingSubscriber::open_sized_borrowed(
                data_h,
                len,
                tail_h,
                Some(SchemaExpectation::new(
                    aios_bus::m2::LLM_RESPONSE_SCHEMA_ID,
                    aios_bus::m2::SCHEMA_VERSION,
                )),
            )
        } {
            Ok(s) => break s,
            Err(_) => {
                if clock_ns() >= open_deadline {
                    return 4;
                }
                // A runnable Normal verifier outranks the BestEffort publisher.
                // Leave the run queue while it initializes the response ring.
                sleep_ticks(5);
            }
        }
    };

    const CAP: usize = 32;
    let mut ids = [0u64; CAP];
    let mut first_ns = [0u64; CAP];
    let mut tokens = [0u64; CAP];
    let mut seen = 0usize;
    let mut done = 0usize;
    let mut chunks = 0u64;
    let mut text_bytes = 0usize;
    let mut raw = [0u8; LlmResponse::BYTES];
    let wait_deadline = clock_ns().saturating_add(20_000_000_000);
    while (done as u64) < expected && clock_ns() < wait_deadline {
        match sub.read(&mut raw) {
            Ok(aios_bus::ring::Read::Sample(_)) => {
                let Ok(resp) = LlmResponse::from_bytes(&raw) else {
                    continue;
                };
                let mut index = None;
                for i in 0..seen {
                    if ids[i] == resp.req_id {
                        index = Some(i);
                        break;
                    }
                }
                let i = match index {
                    Some(i) => i,
                    None if seen < CAP => {
                        ids[seen] = resp.req_id;
                        first_ns[seen] = clock_ns();
                        seen += 1;
                        seen - 1
                    }
                    None => return 7,
                };
                match resp.status {
                    aios_bus::m2::RESP_STATUS_RUNNING => {
                        chunks += 1;
                        text_bytes += resp.text().len();
                    }
                    RESP_STATUS_DONE => {
                        tokens[i] = resp.tokens_generated as u64;
                        let now = clock_ns();
                        out("m2: par_verify req=");
                        out_dec(resp.req_id);
                        out(" stream_ms=");
                        out_dec(now.saturating_sub(first_ns[i]) / 1_000_000);
                        out(" tokens=");
                        out_dec(tokens[i]);
                        out("\n");
                        done += 1;
                    }
                    _ => return 8,
                }
            }
            Ok(aios_bus::ring::Read::Empty) => {
                // Give the producer CPU time between response chunks too.
                sleep_ticks(5);
            }
            Err(_) => return 5,
        }
    }
    let mut total_tokens = 0u64;
    for &t in &tokens[..seen] {
        total_tokens += t;
    }
    out("m2: par_verify done=");
    out_dec(done as u64);
    out(" expected=");
    out_dec(expected);
    out(" chunks=");
    out_dec(chunks);
    out(" text=");
    out_dec(text_bytes as u64);
    out(" tokens=");
    out_dec(total_tokens);
    out("\n");
    if done as u64 == expected
        && seen as u64 == expected
        && chunks > 0
        && text_bytes > 0
        && total_tokens == expected * TOKENS as u64
    {
        0
    } else {
        7
    }
}

/// M3-6 live-context serve loop: persistent three-zone KV across two turns.
///
/// Zone 1 (pinned) is prefilled exactly once, from the `now` snapshot (or the
/// empty-context slot when no snapshot has been published yet). Each turn
/// resets zone 3 (ephemeral), trickle-prefills only newly arrived
/// `aios/context/deltas` records into zone 2, then decodes one request. The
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
            Ok(aios_bus::latest::Sample::Fresh(info)) if info.len == ContextSnapshot::BYTES => {
                match ContextSnapshot::from_bytes(&raw) {
                    Ok(snap) if snap.seq > 0 && snap.summary().is_some() => {
                        ((snap.obs_dist_mm.unsigned_abs() / 500) % vocab) as usize
                    }
                    _ => 2usize.min(cfg.vocab_size.saturating_sub(1) as usize),
                }
            }
            _ => 2usize.min(cfg.vocab_size.saturating_sub(1) as usize),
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
                Ok(aios_bus::ring::Read::Sample(info)) if info.len == LlmRequest::BYTES => {
                    if let Ok(r) = LlmRequest::from_bytes(&req_raw) {
                        req_opt = Some(r);
                        break;
                    }
                }
                // A partial record cannot supply an identity or extend the deadline.
                Ok(_) => {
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

        // Attention counts all three zones, including during delta prefill.
        // Retire the previous prompt and decode before the first new delta.
        kv.zone_reset(Zone::Ephemeral);

        // 2) Drain deltas published for this turn. The drain breaks on Empty,
        // which is correct: deltas arrive before their turn's request, and
        // serve2 waits for the prior turn's metric word before publishing the
        // next delta, so no extra deltas should be pending yet.
        loop {
            match deltas.read(&mut delta_raw) {
                Ok(aios_bus::ring::Read::Sample(info)) => {
                    if info.len != ContextDelta::BYTES {
                        torn += 1;
                        continue;
                    }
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
            if stop_after(pos, seq_len, generated as u32, max_tokens as u32) != Stop::Continue {
                break;
            }
            if generated < max_tokens {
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
        "status" if argc == 6 => {
            let mut handles = [0u64; 4];
            for i in 0..4 {
                let digits = unsafe { arg_str(argv, i + 2) };
                if !digits.bytes().all(|b| b.is_ascii_digit()) {
                    return 2;
                }
                let Ok(h) = digits.parse::<u64>() else { return 2 };
                if h == u64::MAX || handles[..i].contains(&h) {
                    return 2;
                }
                handles[i] = h;
            }
            status_once(handles)
        }
        "request" if argc >= 4 => issue_request(
            parse_u64(unsafe { arg_str(argv, 2) }, 0),
            parse_u64(unsafe { arg_str(argv, 3) }, 0),
            if argc >= 5 {
                parse_u64(unsafe { arg_str(argv, 4) }, 1)
            } else {
                1
            },
        ),
        "run" | "live_run" if argc >= 8 && (mode == "run" || argc == 10) => run(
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
            mode == "live_run",
        ),
        "disk_run" if argc >= 8 => {
            // Seven region handles, then optional count, metrics and "live".
            // Only the concurrent disk test supplies the final flag.
            if argc < 9 || argc > 12 {
                return 2;
            }
            let arg = |i: usize, default| {
                if i < argc as usize {
                    parse_u64(unsafe { arg_str(argv, i) }, default)
                } else {
                    default
                }
            };
            let metric = arg(10, 0);
            let live = argc == 12;
            if live && (metric == 0 || unsafe { arg_str(argv, 11) } != "live") {
                return 2;
            }
            run(
                arg(2, 0), arg(3, 0), arg(4, 0), arg(5, 0),
                arg(6, 0), arg(7, 0), arg(8, 0), arg(9, 1),
                true, metric, live,
            )
        }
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
        "par" if argc >= 8 => {
            // Optional argv[9] = metric handle, argv[10] = request count,
            // argv[11] = idle milliseconds. `argc` is checked for each so a
            // short desktop spawn never reads past the vector.
            let opt = |index: isize, default: u64| -> u64 {
                if index < argc {
                    parse_u64(unsafe { arg_str(argv, index as usize) }, default)
                } else {
                    default
                }
            };
            par(
                parse_u64(unsafe { arg_str(argv, 2) }, 0),
                parse_u64(unsafe { arg_str(argv, 3) }, 0),
                parse_u64(unsafe { arg_str(argv, 4) }, 0),
                parse_u64(unsafe { arg_str(argv, 5) }, 0),
                parse_u64(unsafe { arg_str(argv, 6) }, 0),
                parse_u64(unsafe { arg_str(argv, 7) }, 0),
                parse_u64(unsafe { arg_str(argv, 8) }, 0),
                opt(9, 0),
                opt(10, 0),
                opt(11, 0),
            )
        }
        "par_seed" if argc >= 6 => issue_par_requests(
            parse_u64(unsafe { arg_str(argv, 2) }, 0),
            parse_u64(unsafe { arg_str(argv, 3) }, 0),
            parse_u64(unsafe { arg_str(argv, 4) }, 1),
            parse_u64(unsafe { arg_str(argv, 5) }, REQ_ID),
        ),
        "par_verify" if argc >= 5 => par_verify(
            parse_u64(unsafe { arg_str(argv, 2) }, 0),
            parse_u64(unsafe { arg_str(argv, 3) }, 0),
            parse_u64(unsafe { arg_str(argv, 4) }, 1),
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
