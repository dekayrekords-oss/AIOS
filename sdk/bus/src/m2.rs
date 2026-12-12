//! Milestone 2 wire records and the registry admission table for them.
//!
//! The shape and rules mirror [`crate::m1`]: fixed-size `#[repr(C)]`
//! little-endian payloads, copy-based encode/decode (no unaligned casts), no
//! allocation, and exact-topic grants rather than the registry's prefix match.
//! A grant for `aios/context/now` does not imply `aios/context/now/extra`.
//!
//! Records are deliberately shaped for `sdk/m2_gguf::forward`: an
//! [`LlmRequest`] carries either UTF-8 prompt text or pre-tokenized ids plus
//! `max_tokens`, a stop token and a KV `seq_id`; an [`LlmResponse`] reports
//! decode timing and carries either a streamed token chunk or the final text.
//! All four payloads fit the current kernel SHM cap (one region is at most
//! 1024 pages / 4 MiB; the largest config here needs well under 16 KiB).

use crate::header::{Config, Kind, SAMPLE_HEADER};
use crate::registry::{Lookup, LookupError, ReadPolicy, RegisterError, Registry};
use crate::schema::{schema_id, SchemaExpectation};

/// Schema major for every M2 record. A different major is a mismatch.
pub const SCHEMA_VERSION: u32 = 2;

pub const TOPIC_CONTEXT_NOW: &str = "aios/context/now";
pub const TOPIC_CONTEXT_DELTAS: &str = "aios/context/deltas";
pub const TOPIC_LLM_REQUEST: &str = "agent/llm/request";
pub const TOPIC_LLM_RESPONSE: &str = "agent/llm/response";

pub const CONTEXT_NOW_SCHEMA_ID: u64 = schema_id(TOPIC_CONTEXT_NOW, SCHEMA_VERSION);
pub const CONTEXT_DELTAS_SCHEMA_ID: u64 = schema_id(TOPIC_CONTEXT_DELTAS, SCHEMA_VERSION);
pub const LLM_REQUEST_SCHEMA_ID: u64 = schema_id(TOPIC_LLM_REQUEST, SCHEMA_VERSION);
pub const LLM_RESPONSE_SCHEMA_ID: u64 = schema_id(TOPIC_LLM_RESPONSE, SCHEMA_VERSION);

/// Kind 1 slot: 32-byte sample header plus a 224-byte record.
pub const CONTEXT_NOW_SLOT: u32 = 256;
/// Kind 2 slot: 32-byte header plus a 96-byte delta record.
pub const CONTEXT_DELTAS_SLOT: u32 = 128;
/// Kind 2 slots: the full 256-byte slot is a 224-byte record plus header.
pub const LLM_REQUEST_SLOT: u32 = 256;
pub const LLM_RESPONSE_SLOT: u32 = 256;

/// Ring depth for the three M2 Kind 2 topics.
pub const RING_SLOTS: u32 = 16;
/// `aios/context/now` is advisory state; older than this it is stale.
pub const CONTEXT_MAX_AGE_NS: u64 = 100_000_000;

const CONTEXT_NOW_BYTES: usize = 224;
const CONTEXT_DELTA_BYTES: usize = 96;
const LLM_REQUEST_BYTES: usize = 224;
const LLM_RESPONSE_BYTES: usize = 224;

/// Compact ASCII summary of the 3-zone context. `summary_len` counts the used
/// prefix; bytes past it are zero-filled and ignored on decode.
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ContextSnapshot {
    pub seq: u64,
    pub stamp_ns: u64,
    pub plant_tick: u64,
    pub pos_mm: i64,
    pub vel_mm_s: i64,
    pub obs_dist_mm: i64,
    pub veto_count: u32,
    pub stale_count: u32,
    pub flags: u32,
    pub summary_len: u32,
    pub summary_bytes: [u8; 160],
}

/// One compact 3-zone context event (veto / stale / goal / thermal / fault).
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ContextDelta {
    pub stamp_ns: u64,
    pub trace_id: u64,
    /// Monotonic delta sequence, for gap detection across the ring.
    pub seq: u64,
    pub kind: u32,
    pub flags: u32,
    pub value_a: i64,
    pub value_b: i64,
    pub tag: [u8; 48],
}

pub const DELTA_VETO: u32 = 1;
pub const DELTA_STALE: u32 = 2;
pub const DELTA_GOAL: u32 = 3;
pub const DELTA_THERMAL: u32 = 4;
pub const DELTA_FAULT: u32 = 5;

/// A generation request for the GGUF worker.
///
/// `prompt` is UTF-8 text by default. With [`REQ_FLAG_PROMPT_TOKENS`] it is
/// instead packed little-endian `u32` token ids, which lets `m2_gguf` skip the
/// BPE encode. Either way the used length lives in the high 16 bits of
/// `flags` (bytes for text, token count for ids); see [`prompt_len`].
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LlmRequest {
    pub req_id: u64,
    pub trace_id: u64,
    pub max_tokens: u32,
    pub flags: u32,
    pub prompt: [u8; 192],
    /// KV-zone sequence id; the worker keys its pinned/ring/ephemeral state on
    /// this so a reply can be correlated with the right context window.
    pub seq_id: u32,
    /// Explicit stop token id. [`NO_STOP_TOKEN`] means stop on EOS / context
    /// limit only.
    pub stop_token: u32,
}

pub const REQ_FLAG_PROMPT_TOKENS: u32 = 1 << 0;
pub const REQ_FLAG_STREAM: u32 = 1 << 1;
pub const REQ_FLAG_STOP_ON_EOS: u32 = 1 << 2;
pub const REQ_PROMPT_LEN_SHIFT: u32 = 16;
pub const REQ_PROMPT_LEN_MASK: u32 = 0xFFFF << REQ_PROMPT_LEN_SHIFT;
pub const NO_STOP_TOKEN: u32 = u32::MAX;

/// Used length of `LlmRequest.prompt`: bytes of UTF-8 or number of `u32` ids.
pub const fn prompt_len(flags: u32) -> usize {
    ((flags & REQ_PROMPT_LEN_MASK) >> REQ_PROMPT_LEN_SHIFT) as usize
}

/// Insert a used length into a flags word. `None` if it does not fit 16 bits.
pub const fn with_prompt_len(flags: u32, len: usize) -> Option<u32> {
    if len > (REQ_PROMPT_LEN_MASK >> REQ_PROMPT_LEN_SHIFT) as usize {
        return None;
    }
    Some((flags & !REQ_PROMPT_LEN_MASK) | ((len as u32) << REQ_PROMPT_LEN_SHIFT))
}

/// A worker reply. `chunk_token_count > 0` marks a streamed chunk: `text`
/// holds that chunk's decoded bytes and `chunk_tokens` its token ids, ordered
/// by `chunk_index`. `chunk_token_count == 0` marks the final reply, whose
/// `text` holds the complete generated output.
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LlmResponse {
    pub req_id: u64,
    pub trace_id: u64,
    /// Mirrors the request's `seq_id`.
    pub seq_id: u32,
    pub tokens_generated: u32,
    pub prefill_ns: u64,
    pub decode_ns: u64,
    pub tok_per_sec_x100: u32,
    pub status: u32,
    pub chunk_index: u32,
    /// 0 for a final reply; otherwise the number of valid `chunk_tokens`.
    pub chunk_token_count: u32,
    pub text: [u8; 160],
    pub chunk_tokens: [u32; 2],
}

pub const RESP_STATUS_OK: u32 = 0;
pub const RESP_STATUS_RUNNING: u32 = 1;
pub const RESP_STATUS_DONE: u32 = 2;
pub const RESP_STATUS_ERROR: u32 = 3;
pub const RESP_STATUS_ABORTED: u32 = 4;
/// The request was understood and refused: its prompt needs more context than
/// the model/worker can hold. `text` names the requirement and the limit, and
/// `tokens_generated` is 0. Never reported as a generic error, so a desktop can
/// show "prompt too long" and a caller can shorten the prompt and retry.
pub const RESP_STATUS_PROMPT_TOO_LONG: u32 = 5;
pub const MAX_CHUNK_TOKENS: usize = 2;

const _: () = assert!(core::mem::size_of::<ContextSnapshot>() == CONTEXT_NOW_BYTES);
const _: () = assert!(core::mem::align_of::<ContextSnapshot>() == 8);
const _: () = assert!(core::mem::offset_of!(ContextSnapshot, seq) == 0);
const _: () = assert!(core::mem::offset_of!(ContextSnapshot, stamp_ns) == 8);
const _: () = assert!(core::mem::offset_of!(ContextSnapshot, plant_tick) == 16);
const _: () = assert!(core::mem::offset_of!(ContextSnapshot, pos_mm) == 24);
const _: () = assert!(core::mem::offset_of!(ContextSnapshot, vel_mm_s) == 32);
const _: () = assert!(core::mem::offset_of!(ContextSnapshot, obs_dist_mm) == 40);
const _: () = assert!(core::mem::offset_of!(ContextSnapshot, veto_count) == 48);
const _: () = assert!(core::mem::offset_of!(ContextSnapshot, stale_count) == 52);
const _: () = assert!(core::mem::offset_of!(ContextSnapshot, flags) == 56);
const _: () = assert!(core::mem::offset_of!(ContextSnapshot, summary_len) == 60);
const _: () = assert!(core::mem::offset_of!(ContextSnapshot, summary_bytes) == 64);
const _: () = assert!(CONTEXT_NOW_BYTES + SAMPLE_HEADER <= CONTEXT_NOW_SLOT as usize);

const _: () = assert!(core::mem::size_of::<ContextDelta>() == CONTEXT_DELTA_BYTES);
const _: () = assert!(core::mem::align_of::<ContextDelta>() == 8);
const _: () = assert!(core::mem::offset_of!(ContextDelta, stamp_ns) == 0);
const _: () = assert!(core::mem::offset_of!(ContextDelta, trace_id) == 8);
const _: () = assert!(core::mem::offset_of!(ContextDelta, seq) == 16);
const _: () = assert!(core::mem::offset_of!(ContextDelta, kind) == 24);
const _: () = assert!(core::mem::offset_of!(ContextDelta, flags) == 28);
const _: () = assert!(core::mem::offset_of!(ContextDelta, value_a) == 32);
const _: () = assert!(core::mem::offset_of!(ContextDelta, value_b) == 40);
const _: () = assert!(core::mem::offset_of!(ContextDelta, tag) == 48);
const _: () = assert!(CONTEXT_DELTA_BYTES + SAMPLE_HEADER <= CONTEXT_DELTAS_SLOT as usize);

const _: () = assert!(core::mem::size_of::<LlmRequest>() == LLM_REQUEST_BYTES);
const _: () = assert!(core::mem::align_of::<LlmRequest>() == 8);
const _: () = assert!(core::mem::offset_of!(LlmRequest, req_id) == 0);
const _: () = assert!(core::mem::offset_of!(LlmRequest, trace_id) == 8);
const _: () = assert!(core::mem::offset_of!(LlmRequest, max_tokens) == 16);
const _: () = assert!(core::mem::offset_of!(LlmRequest, flags) == 20);
const _: () = assert!(core::mem::offset_of!(LlmRequest, prompt) == 24);
const _: () = assert!(core::mem::offset_of!(LlmRequest, seq_id) == 216);
const _: () = assert!(core::mem::offset_of!(LlmRequest, stop_token) == 220);
const _: () = assert!(LLM_REQUEST_BYTES + SAMPLE_HEADER <= LLM_REQUEST_SLOT as usize);

const _: () = assert!(core::mem::size_of::<LlmResponse>() == LLM_RESPONSE_BYTES);
const _: () = assert!(core::mem::align_of::<LlmResponse>() == 8);
const _: () = assert!(core::mem::offset_of!(LlmResponse, req_id) == 0);
const _: () = assert!(core::mem::offset_of!(LlmResponse, trace_id) == 8);
const _: () = assert!(core::mem::offset_of!(LlmResponse, seq_id) == 16);
const _: () = assert!(core::mem::offset_of!(LlmResponse, tokens_generated) == 20);
const _: () = assert!(core::mem::offset_of!(LlmResponse, prefill_ns) == 24);
const _: () = assert!(core::mem::offset_of!(LlmResponse, decode_ns) == 32);
const _: () = assert!(core::mem::offset_of!(LlmResponse, tok_per_sec_x100) == 40);
const _: () = assert!(core::mem::offset_of!(LlmResponse, status) == 44);
const _: () = assert!(core::mem::offset_of!(LlmResponse, chunk_index) == 48);
const _: () = assert!(core::mem::offset_of!(LlmResponse, chunk_token_count) == 52);
const _: () = assert!(core::mem::offset_of!(LlmResponse, text) == 56);
const _: () = assert!(core::mem::offset_of!(LlmResponse, chunk_tokens) == 216);
const _: () = assert!(LLM_RESPONSE_BYTES + SAMPLE_HEADER <= LLM_RESPONSE_SLOT as usize);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DecodeError {
    /// The buffer is not the record's fixed size, or a variable field is too
    /// long for its fixed array.
    Truncated,
}

fn put_u64(buf: &mut [u8], off: usize, value: u64) {
    buf[off..off + 8].copy_from_slice(&value.to_le_bytes());
}

fn put_i64(buf: &mut [u8], off: usize, value: i64) {
    buf[off..off + 8].copy_from_slice(&value.to_le_bytes());
}

fn put_u32(buf: &mut [u8], off: usize, value: u32) {
    buf[off..off + 4].copy_from_slice(&value.to_le_bytes());
}

fn get_u64(buf: &[u8], off: usize) -> u64 {
    u64::from_le_bytes(buf[off..off + 8].try_into().unwrap())
}

fn get_i64(buf: &[u8], off: usize) -> i64 {
    i64::from_le_bytes(buf[off..off + 8].try_into().unwrap())
}

fn get_u32(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(buf[off..off + 4].try_into().unwrap())
}

fn need(buf: &[u8], len: usize) -> Result<(), DecodeError> {
    if buf.len() == len {
        Ok(())
    } else {
        Err(DecodeError::Truncated)
    }
}

fn room(buf: &mut [u8], len: usize) -> Result<(), DecodeError> {
    if buf.len() >= len {
        Ok(())
    } else {
        Err(DecodeError::Truncated)
    }
}

/// Copy `src` to the front of `out`; returns the bytes written.
fn write_bytes(out: &mut [u8], src: &[u8]) -> Result<usize, DecodeError> {
    room(out, src.len())?;
    out[..src.len()].copy_from_slice(src);
    Ok(src.len())
}

/// Write an unsigned decimal; returns the bytes written.
fn write_decimal(out: &mut [u8], mut value: u32) -> Result<usize, DecodeError> {
    let mut digits = [0u8; 10];
    let mut n = 0usize;
    loop {
        digits[n] = b'0' + (value % 10) as u8;
        n += 1;
        value /= 10;
        if value == 0 {
            break;
        }
    }
    room(out, n)?;
    for i in 0..n {
        out[i] = digits[n - 1 - i];
    }
    Ok(n)
}

impl ContextSnapshot {
    pub const BYTES: usize = CONTEXT_NOW_BYTES;

    pub fn to_bytes(self, out: &mut [u8]) -> Result<(), DecodeError> {
        room(out, Self::BYTES)?;
        put_u64(out, 0, self.seq);
        put_u64(out, 8, self.stamp_ns);
        put_u64(out, 16, self.plant_tick);
        put_i64(out, 24, self.pos_mm);
        put_i64(out, 32, self.vel_mm_s);
        put_i64(out, 40, self.obs_dist_mm);
        put_u32(out, 48, self.veto_count);
        put_u32(out, 52, self.stale_count);
        put_u32(out, 56, self.flags);
        put_u32(out, 60, self.summary_len);
        out[64..64 + 160].copy_from_slice(&self.summary_bytes);
        Ok(())
    }

    pub fn from_bytes(buf: &[u8]) -> Result<Self, DecodeError> {
        need(buf, Self::BYTES)?;
        let mut summary_bytes = [0u8; 160];
        summary_bytes.copy_from_slice(&buf[64..64 + 160]);
        Ok(ContextSnapshot {
            seq: get_u64(buf, 0),
            stamp_ns: get_u64(buf, 8),
            plant_tick: get_u64(buf, 16),
            pos_mm: get_i64(buf, 24),
            vel_mm_s: get_i64(buf, 32),
            obs_dist_mm: get_i64(buf, 40),
            veto_count: get_u32(buf, 48),
            stale_count: get_u32(buf, 52),
            flags: get_u32(buf, 56),
            summary_len: get_u32(buf, 60),
            summary_bytes,
        })
    }

    /// Used prefix of the packed ASCII summary, or none if the length field
    /// was corrupted beyond the fixed array.
    pub fn summary(&self) -> Option<&[u8]> {
        let len = self.summary_len as usize;
        if len > self.summary_bytes.len() {
            None
        } else {
            Some(&self.summary_bytes[..len])
        }
    }
}

impl ContextDelta {
    pub const BYTES: usize = CONTEXT_DELTA_BYTES;

    pub fn to_bytes(self, out: &mut [u8]) -> Result<(), DecodeError> {
        room(out, Self::BYTES)?;
        put_u64(out, 0, self.stamp_ns);
        put_u64(out, 8, self.trace_id);
        put_u64(out, 16, self.seq);
        put_u32(out, 24, self.kind);
        put_u32(out, 28, self.flags);
        put_i64(out, 32, self.value_a);
        put_i64(out, 40, self.value_b);
        out[48..48 + 48].copy_from_slice(&self.tag);
        Ok(())
    }

    pub fn from_bytes(buf: &[u8]) -> Result<Self, DecodeError> {
        need(buf, Self::BYTES)?;
        let mut tag = [0u8; 48];
        tag.copy_from_slice(&buf[48..48 + 48]);
        Ok(ContextDelta {
            stamp_ns: get_u64(buf, 0),
            trace_id: get_u64(buf, 8),
            seq: get_u64(buf, 16),
            kind: get_u32(buf, 24),
            flags: get_u32(buf, 28),
            value_a: get_i64(buf, 32),
            value_b: get_i64(buf, 40),
            tag,
        })
    }
}

impl LlmRequest {
    pub const BYTES: usize = LLM_REQUEST_BYTES;
    pub const PROMPT_BYTES: usize = 192;

    pub fn to_bytes(self, out: &mut [u8]) -> Result<(), DecodeError> {
        room(out, Self::BYTES)?;
        put_u64(out, 0, self.req_id);
        put_u64(out, 8, self.trace_id);
        put_u32(out, 16, self.max_tokens);
        put_u32(out, 20, self.flags);
        out[24..24 + 192].copy_from_slice(&self.prompt);
        put_u32(out, 216, self.seq_id);
        put_u32(out, 220, self.stop_token);
        Ok(())
    }

    pub fn from_bytes(buf: &[u8]) -> Result<Self, DecodeError> {
        need(buf, Self::BYTES)?;
        let mut prompt = [0u8; 192];
        prompt.copy_from_slice(&buf[24..24 + 192]);
        Ok(LlmRequest {
            req_id: get_u64(buf, 0),
            trace_id: get_u64(buf, 8),
            max_tokens: get_u32(buf, 16),
            flags: get_u32(buf, 20),
            prompt,
            seq_id: get_u32(buf, 216),
            stop_token: get_u32(buf, 220),
        })
    }

    /// Install UTF-8 prompt bytes. Clears the token-mode flag and sets the
    /// used byte count in `flags`.
    pub fn set_prompt_text(&mut self, text: &[u8]) -> Result<(), DecodeError> {
        if text.len() > Self::PROMPT_BYTES {
            return Err(DecodeError::Truncated);
        }
        self.prompt = [0u8; 192];
        self.prompt[..text.len()].copy_from_slice(text);
        self.flags = with_prompt_len(self.flags & !REQ_FLAG_PROMPT_TOKENS, text.len())
            .ok_or(DecodeError::Truncated)?;
        Ok(())
    }

    /// Used UTF-8 prompt bytes (valid only when token mode is off).
    pub fn prompt_text(&self) -> &[u8] {
        let len = prompt_len(self.flags).min(Self::PROMPT_BYTES);
        &self.prompt[..len]
    }

    /// Install pre-tokenized `u32` ids as little-endian bytes. Sets token mode
    /// and the id count in `flags`; at most 48 ids fit in the prompt array.
    pub fn set_prompt_tokens(&mut self, ids: &[u32]) -> Result<(), DecodeError> {
        if ids.len() * 4 > Self::PROMPT_BYTES {
            return Err(DecodeError::Truncated);
        }
        self.prompt = [0u8; 192];
        for (i, id) in ids.iter().enumerate() {
            self.prompt[i * 4..i * 4 + 4].copy_from_slice(&id.to_le_bytes());
        }
        self.flags = with_prompt_len(self.flags | REQ_FLAG_PROMPT_TOKENS, ids.len())
            .ok_or(DecodeError::Truncated)?;
        Ok(())
    }

    /// Token id at `index` in token mode, or `None` for text mode / out of
    /// range. Avoids allocating in the freestanding worker.
    pub fn prompt_token(&self, index: usize) -> Option<u32> {
        if self.flags & REQ_FLAG_PROMPT_TOKENS == 0 || index >= prompt_len(self.flags) {
            return None;
        }
        let off = index * 4;
        if off + 4 > Self::PROMPT_BYTES {
            return None;
        }
        Some(get_u32(&self.prompt, off))
    }
}

impl LlmResponse {
    pub const BYTES: usize = LLM_RESPONSE_BYTES;
    pub const TEXT_BYTES: usize = 160;

    pub fn to_bytes(self, out: &mut [u8]) -> Result<(), DecodeError> {
        room(out, Self::BYTES)?;
        put_u64(out, 0, self.req_id);
        put_u64(out, 8, self.trace_id);
        put_u32(out, 16, self.seq_id);
        put_u32(out, 20, self.tokens_generated);
        put_u64(out, 24, self.prefill_ns);
        put_u64(out, 32, self.decode_ns);
        put_u32(out, 40, self.tok_per_sec_x100);
        put_u32(out, 44, self.status);
        put_u32(out, 48, self.chunk_index);
        put_u32(out, 52, self.chunk_token_count);
        out[56..56 + 160].copy_from_slice(&self.text);
        for i in 0..MAX_CHUNK_TOKENS {
            put_u32(out, 216 + i * 4, self.chunk_tokens[i]);
        }
        Ok(())
    }

    pub fn from_bytes(buf: &[u8]) -> Result<Self, DecodeError> {
        need(buf, Self::BYTES)?;
        let mut text = [0u8; 160];
        text.copy_from_slice(&buf[56..56 + 160]);
        let mut chunk_tokens = [0u32; MAX_CHUNK_TOKENS];
        for i in 0..MAX_CHUNK_TOKENS {
            chunk_tokens[i] = get_u32(buf, 216 + i * 4);
        }
        Ok(LlmResponse {
            req_id: get_u64(buf, 0),
            trace_id: get_u64(buf, 8),
            seq_id: get_u32(buf, 16),
            tokens_generated: get_u32(buf, 20),
            prefill_ns: get_u64(buf, 24),
            decode_ns: get_u64(buf, 32),
            tok_per_sec_x100: get_u32(buf, 40),
            status: get_u32(buf, 44),
            chunk_index: get_u32(buf, 48),
            chunk_token_count: get_u32(buf, 52),
            text,
            chunk_tokens,
        })
    }

    /// A streamed chunk (`tokens` must fit [`MAX_CHUNK_TOKENS`]).
    pub fn chunk(
        req_id: u64,
        trace_id: u64,
        seq_id: u32,
        index: u32,
        tokens: &[u32],
        text: &[u8],
    ) -> Result<Self, DecodeError> {
        if tokens.len() > MAX_CHUNK_TOKENS || text.len() > Self::TEXT_BYTES {
            return Err(DecodeError::Truncated);
        }
        let mut out = Self {
            req_id,
            trace_id,
            seq_id,
            tokens_generated: tokens.len() as u32,
            prefill_ns: 0,
            decode_ns: 0,
            tok_per_sec_x100: 0,
            status: RESP_STATUS_RUNNING,
            chunk_index: index,
            chunk_token_count: tokens.len() as u32,
            text: [0u8; 160],
            chunk_tokens: [0u32; MAX_CHUNK_TOKENS],
        };
        out.text[..text.len()].copy_from_slice(text);
        out.chunk_tokens[..tokens.len()].copy_from_slice(tokens);
        Ok(out)
    }

    /// Final reply: no streamed token ids, `text` is the complete output.
    pub fn final_reply(
        req_id: u64,
        trace_id: u64,
        seq_id: u32,
        tokens_generated: u32,
        prefill_ns: u64,
        decode_ns: u64,
        tok_per_sec_x100: u32,
        text: &[u8],
    ) -> Result<Self, DecodeError> {
        if text.len() > Self::TEXT_BYTES {
            return Err(DecodeError::Truncated);
        }
        let mut out = Self {
            req_id,
            trace_id,
            seq_id,
            tokens_generated,
            prefill_ns,
            decode_ns,
            tok_per_sec_x100,
            status: RESP_STATUS_DONE,
            chunk_index: 0,
            chunk_token_count: 0,
            text: [0u8; 160],
            chunk_tokens: [0u32; MAX_CHUNK_TOKENS],
        };
        out.text[..text.len()].copy_from_slice(text);
        Ok(out)
    }

    /// The prompt is refused because it does not fit the context. `needed` is
    /// the prompt's size in `needed_unit` (`b" tokens"` or `b" bytes"` when a
    /// byte-level tokenizer could not be run); `limit` is prompt tokens that
    /// still fit. The text repeats both for a reader that only logs `text()`.
    pub fn prompt_too_long(
        req_id: u64,
        trace_id: u64,
        seq_id: u32,
        needed: u32,
        limit: u32,
        needed_unit: &[u8],
    ) -> Result<Self, DecodeError> {
        let mut text = [0u8; 96];
        let mut n = 0usize;
        n += write_bytes(&mut text[n..], b"prompt too long: ")?;
        n += write_decimal(&mut text[n..], needed)?;
        n += write_bytes(&mut text[n..], needed_unit)?;
        n += write_bytes(&mut text[n..], b", ")?;
        n += write_decimal(&mut text[n..], limit)?;
        n += write_bytes(&mut text[n..], b" tokens fit")?;
        let mut out = Self {
            req_id,
            trace_id,
            seq_id,
            tokens_generated: 0,
            prefill_ns: 0,
            decode_ns: 0,
            tok_per_sec_x100: 0,
            status: RESP_STATUS_PROMPT_TOO_LONG,
            chunk_index: 0,
            chunk_token_count: 0,
            text: [0u8; 160],
            chunk_tokens: [0u32; MAX_CHUNK_TOKENS],
        };
        out.text[..n].copy_from_slice(&text[..n]);
        Ok(out)
    }

    /// Used text bytes (NUL-terminated when shorter than the fixed array).
    pub fn text(&self) -> &[u8] {
        let end = self
            .text
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(self.text.len());
        &self.text[..end]
    }
}

/// Reuse the M1 clock/staleness boundary: age `== max_age_ns` is fresh.
pub use crate::m1::{freshness, ClockNs, Freshness};

/// Who is asking the registry.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Principal {
    /// `user/world_projector`: projects M1 plant/control state into context.
    WorldProjector,
    /// `user/m2_llm_worker`: consumes context, produces LLM replies only.
    LlmWorker,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Right {
    Read,
    Write,
}

// World projector reads M1 plant/control state and writes both context topics.
const PROJECTOR_READ: &[&str] = &[
    crate::m1::TOPIC_PLANT_STATE,
    crate::m1::TOPIC_CONTROL_CMD,
    crate::m1::TOPIC_TELEMETRY,
];
const PROJECTOR_WRITE: &[&str] = &[TOPIC_CONTEXT_NOW, TOPIC_CONTEXT_DELTAS];
// The worker reads context plus requests. Advisory bridging is NOT granted in
// this milestone: its only write is the response topic.
const WORKER_READ: &[&str] = &[TOPIC_CONTEXT_NOW, TOPIC_CONTEXT_DELTAS, TOPIC_LLM_REQUEST];
const WORKER_WRITE: &[&str] = &[TOPIC_LLM_RESPONSE];

/// Exact grant. A longer name under the same prefix is refused.
pub fn admit(principal: Principal, topic: &str, right: Right) -> bool {
    let allowed = match (principal, right) {
        (Principal::WorldProjector, Right::Read) => PROJECTOR_READ,
        (Principal::WorldProjector, Right::Write) => PROJECTOR_WRITE,
        (Principal::LlmWorker, Right::Read) => WORKER_READ,
        (Principal::LlmWorker, Right::Write) => WORKER_WRITE,
    };
    allowed.iter().any(|name| *name == topic)
}

/// Read capability installed for `principal`. Patterns are exact topic names;
/// [`lookup_topic`] performs the exact check the registry's prefix match
/// cannot. Both policies hold at most three topics, under
/// [`crate::registry::MAX_CAPS`].
pub fn read_policy(principal: Principal) -> ReadPolicy {
    let mut policy = ReadPolicy::deny_all();
    let topics = match principal {
        Principal::WorldProjector => PROJECTOR_READ,
        Principal::LlmWorker => WORKER_READ,
    };
    for topic in topics {
        let added = policy.add(topic);
        debug_assert!(added);
    }
    policy
}

/// Canonical description of one M2 topic.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TopicDef {
    pub name: &'static str,
    pub kind: Kind,
    pub schema_id: u64,
    pub schema_version: u32,
    pub slot_size: u32,
    pub max_age_ns: u64,
}

pub fn topic_def(name: &str) -> Option<TopicDef> {
    Some(match name {
        TOPIC_CONTEXT_NOW => TopicDef {
            name: TOPIC_CONTEXT_NOW,
            kind: Kind::Latest,
            schema_id: CONTEXT_NOW_SCHEMA_ID,
            schema_version: SCHEMA_VERSION,
            slot_size: CONTEXT_NOW_SLOT,
            max_age_ns: CONTEXT_MAX_AGE_NS,
        },
        TOPIC_CONTEXT_DELTAS => TopicDef {
            name: TOPIC_CONTEXT_DELTAS,
            kind: Kind::Ring,
            schema_id: CONTEXT_DELTAS_SCHEMA_ID,
            schema_version: SCHEMA_VERSION,
            slot_size: CONTEXT_DELTAS_SLOT,
            max_age_ns: 0,
        },
        TOPIC_LLM_REQUEST => TopicDef {
            name: TOPIC_LLM_REQUEST,
            kind: Kind::Ring,
            schema_id: LLM_REQUEST_SCHEMA_ID,
            schema_version: SCHEMA_VERSION,
            slot_size: LLM_REQUEST_SLOT,
            max_age_ns: 0,
        },
        TOPIC_LLM_RESPONSE => TopicDef {
            name: TOPIC_LLM_RESPONSE,
            kind: Kind::Ring,
            schema_id: LLM_RESPONSE_SCHEMA_ID,
            schema_version: SCHEMA_VERSION,
            slot_size: LLM_RESPONSE_SLOT,
            max_age_ns: 0,
        },
        _ => return None,
    })
}

pub fn topic_config(name: &str) -> Option<Config> {
    let def = topic_def(name)?;
    let config = match def.kind {
        Kind::Latest => Config::latest(def.schema_id, def.schema_version, def.slot_size),
        Kind::Ring => Config::ring(def.schema_id, def.schema_version, def.slot_size, RING_SLOTS),
        Kind::Pool => return None,
    };
    Some(config.single_writer().with_max_age_ns(def.max_age_ns))
}

/// Register `name` if `principal` is its writer. The schema id and kind come
/// from [`topic_def`], not from the caller.
pub fn register_topic(
    registry: &mut Registry,
    principal: Principal,
    name: &str,
    region_size: u64,
    handle: u64,
) -> Result<Option<u64>, RegisterError> {
    if !admit(principal, name, Right::Write) {
        return Err(RegisterError::Unauthorized);
    }
    let def = topic_def(name).ok_or(RegisterError::InvalidName)?;
    registry.register(
        name,
        def.schema_id,
        def.schema_version,
        def.kind,
        region_size,
        handle,
    )
}

/// Look up `name` if `principal` may read it. A miss of the admission table
/// is [`LookupError::Denied`] even when the registry's own policy is wider.
pub fn lookup_topic(
    registry: &Registry,
    principal: Principal,
    name: &str,
) -> Result<Lookup, LookupError> {
    if !admit(principal, name, Right::Read) {
        return Err(LookupError::Denied);
    }
    let def = topic_def(name).ok_or(LookupError::NotFound)?;
    registry.lookup(
        name,
        SchemaExpectation::new(def.schema_id, def.schema_version),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::header::Region;
    use crate::latest::{Publisher, Sample, Subscriber};
    use crate::test_support::Aligned;

    fn snapshot() -> ContextSnapshot {
        let mut summary_bytes = [0u8; 160];
        summary_bytes[..10].copy_from_slice(b"veto@42mm\n");
        ContextSnapshot {
            seq: 0x0102_0304_0506_0708,
            stamp_ns: 1_000,
            plant_tick: 77,
            pos_mm: -42,
            vel_mm_s: 25,
            obs_dist_mm: 400,
            veto_count: 3,
            stale_count: 1,
            flags: 0xA5,
            summary_len: 10,
            summary_bytes,
        }
    }

    fn delta() -> ContextDelta {
        let mut tag = [0u8; 48];
        tag[..4].copy_from_slice(b"VETO");
        ContextDelta {
            stamp_ns: 2_000,
            trace_id: 0x1122_3344,
            seq: 9,
            kind: DELTA_VETO,
            flags: 0x3,
            value_a: -7,
            value_b: 400,
            tag,
        }
    }

    fn request() -> LlmRequest {
        let mut request = LlmRequest {
            req_id: 55,
            trace_id: 0xAABB,
            max_tokens: 32,
            flags: 0,
            prompt: [0u8; 192],
            seq_id: 7,
            stop_token: NO_STOP_TOKEN,
        };
        request
            .set_prompt_text(b"The capital of France is")
            .unwrap();
        request
    }

    fn response() -> LlmResponse {
        let mut out = LlmResponse::final_reply(
            55,
            0xAABB,
            7,
            32,
            1_900_000,
            13_500_000,
            237,
            b" Paris. It is",
        )
        .unwrap();
        out.tokens_generated = 32;
        out
    }

    #[test]
    fn records_round_trip_little_endian() {
        let mut buf = [0u8; 256];
        snapshot().to_bytes(&mut buf).unwrap();
        assert_eq!(&buf[..8], &0x0102_0304_0506_0708u64.to_le_bytes());
        assert_eq!(&buf[8..16], &1_000u64.to_le_bytes());
        assert_eq!(&buf[24..32], &(-42i64).to_le_bytes());
        assert_eq!(&buf[60..64], &10u32.to_le_bytes());
        assert_eq!(
            ContextSnapshot::from_bytes(&buf[..ContextSnapshot::BYTES]).unwrap(),
            snapshot()
        );
        assert_eq!(snapshot().summary(), Some(&b"veto@42mm\n"[..]));

        delta().to_bytes(&mut buf).unwrap();
        assert_eq!(&buf[16..24], &9u64.to_le_bytes());
        assert_eq!(&buf[24..28], &DELTA_VETO.to_le_bytes());
        assert_eq!(
            ContextDelta::from_bytes(&buf[..ContextDelta::BYTES]).unwrap(),
            delta()
        );

        request().to_bytes(&mut buf).unwrap();
        assert_eq!(&buf[..8], &55u64.to_le_bytes());
        assert_eq!(&buf[16..20], &32u32.to_le_bytes());
        assert_eq!(&buf[216..220], &7u32.to_le_bytes());
        assert_eq!(&buf[220..224], &NO_STOP_TOKEN.to_le_bytes());
        assert_eq!(
            LlmRequest::from_bytes(&buf[..LlmRequest::BYTES]).unwrap(),
            request()
        );

        response().to_bytes(&mut buf).unwrap();
        assert_eq!(&buf[24..32], &1_900_000u64.to_le_bytes());
        assert_eq!(&buf[32..40], &13_500_000u64.to_le_bytes());
        assert_eq!(&buf[40..44], &237u32.to_le_bytes());
        assert_eq!(&buf[52..56], &0u32.to_le_bytes());
        assert_eq!(
            LlmResponse::from_bytes(&buf[..LlmResponse::BYTES]).unwrap(),
            response()
        );
    }

    #[test]
    fn short_and_long_buffers_are_refused() {
        let mut short = [0u8; 223];
        assert_eq!(snapshot().to_bytes(&mut short), Err(DecodeError::Truncated));
        assert_eq!(request().to_bytes(&mut short), Err(DecodeError::Truncated));
        assert_eq!(response().to_bytes(&mut short), Err(DecodeError::Truncated));
        assert_eq!(
            ContextSnapshot::from_bytes(&[0u8; 225]),
            Err(DecodeError::Truncated)
        );
        assert_eq!(
            ContextDelta::from_bytes(&[0u8; 95]),
            Err(DecodeError::Truncated)
        );
        assert_eq!(
            LlmRequest::from_bytes(&[0u8; 223]),
            Err(DecodeError::Truncated)
        );
        let mut wide = [0u8; 256];
        assert!(snapshot().to_bytes(&mut wide).is_ok());
        assert!(delta().to_bytes(&mut wide).is_ok());
        assert!(request().to_bytes(&mut wide).is_ok());
        assert!(response().to_bytes(&mut wide).is_ok());
    }

    #[test]
    fn prompt_text_and_token_modes_are_disjoint() {
        let mut req = request();
        assert_eq!(req.prompt_text(), b"The capital of France is");
        assert_eq!(req.prompt_token(0), None);

        req.set_prompt_tokens(&[785, 6722, 315, 9625, 374]).unwrap();
        assert_ne!(req.flags & REQ_FLAG_PROMPT_TOKENS, 0);
        assert_eq!(prompt_len(req.flags), 5);
        assert_eq!(req.prompt_token(0), Some(785));
        assert_eq!(req.prompt_token(4), Some(374));
        assert_eq!(req.prompt_token(5), None);
        assert_eq!(&req.prompt[..4], &785u32.to_le_bytes());

        let mut buf = [0u8; 224];
        req.to_bytes(&mut buf).unwrap();
        let decoded = LlmRequest::from_bytes(&buf).unwrap();
        assert_eq!(decoded, req);
        assert_eq!(decoded.prompt_token(1), Some(6722));

        req.set_prompt_text(b"back to text").unwrap();
        assert_eq!(req.flags & REQ_FLAG_PROMPT_TOKENS, 0);
        assert_eq!(req.prompt_text(), b"back to text");
        assert_eq!(req.prompt_token(0), None);

        let mut too_long = request();
        assert_eq!(
            too_long.set_prompt_text(&[b'x'; 193]),
            Err(DecodeError::Truncated)
        );
        assert_eq!(
            too_long.set_prompt_tokens(&[1u32; 49]),
            Err(DecodeError::Truncated)
        );
        assert_eq!(with_prompt_len(0, 65_536), None);
    }

    #[test]
    fn streamed_chunks_carry_sequence_and_tokens() {
        let chunk = LlmResponse::chunk(9, 3, 7, 2, &[12095, 13], b" Paris").unwrap();
        let mut buf = [0u8; 224];
        chunk.to_bytes(&mut buf).unwrap();
        let decoded = LlmResponse::from_bytes(&buf).unwrap();
        assert_eq!(decoded, chunk);
        assert_eq!(decoded.status, RESP_STATUS_RUNNING);
        assert_eq!(decoded.chunk_index, 2);
        assert_eq!(decoded.chunk_token_count, 2);
        assert_eq!(decoded.chunk_tokens, [12095, 13]);
        assert_eq!(decoded.text(), b" Paris");
        assert_eq!(decoded.tokens_generated, 2);

        let final_reply = response();
        assert_eq!(final_reply.chunk_token_count, 0);
        assert_eq!(final_reply.status, RESP_STATUS_DONE);
        assert_eq!(final_reply.seq_id, 7);
        assert_eq!(final_reply.text(), b" Paris. It is");
        assert_eq!(
            LlmResponse::chunk(1, 2, 3, 0, &[1, 2, 3], b"x"),
            Err(DecodeError::Truncated)
        );
    }

    #[test]
    fn a_refused_prompt_reports_its_size_and_limit() {
        // The worker's answer to "prompt longer than the context": a normal,
        // decodable reply with its own status, not a silent zero-token decode
        // and not a transport failure. The panel shows `text` as typed.
        let refused = LlmResponse::prompt_too_long(55, 0xAABB, 7, 40, 14, b" tokens").unwrap();
        assert_eq!(refused.status, RESP_STATUS_PROMPT_TOO_LONG);
        assert_ne!(refused.status, RESP_STATUS_ERROR);
        assert_eq!(refused.req_id, 55);
        assert_eq!(refused.seq_id, 7);
        assert_eq!(refused.tokens_generated, 0);
        assert_eq!(
            refused.text(),
            b"prompt too long: 40 tokens, 14 tokens fit"
        );
        let mut buf = [0u8; LlmResponse::BYTES];
        refused.to_bytes(&mut buf).unwrap();
        assert_eq!(LlmResponse::from_bytes(&buf).unwrap(), refused);

        // A prompt too large to tokenize is reported by bytes, because no
        // token count exists for it.
        let bytes = LlmResponse::prompt_too_long(1, 2, 3, 60, 14, b" bytes").unwrap();
        assert_eq!(bytes.text(), b"prompt too long: 60 bytes, 14 tokens fit");
    }

    #[test]
    fn context_snapshot_is_fresh_at_the_limit_and_stale_past_it() {
        let mut buf = Aligned::<8192>::new();
        let config = topic_config(TOPIC_CONTEXT_NOW).unwrap();
        assert_eq!(config.max_age_ns, CONTEXT_MAX_AGE_NS);
        assert_eq!(config.schema_id, CONTEXT_NOW_SCHEMA_ID);
        let region = unsafe { Region::init(buf.0.as_mut_ptr(), 8192, config) }.unwrap();
        let mut publisher = unsafe { Publisher::new(region) }.unwrap();
        let subscriber = unsafe { Subscriber::new(region) }.unwrap();

        let mut payload = [0u8; ContextSnapshot::BYTES];
        snapshot().to_bytes(&mut payload).unwrap();
        let stamp = 5_000u64;
        publisher.publish(&payload, stamp, 99).unwrap();
        let mut out = [0u8; ContextSnapshot::BYTES];
        let at_limit = stamp + CONTEXT_MAX_AGE_NS;
        assert!(matches!(
            subscriber.latest(at_limit, &mut out).unwrap(),
            Sample::Fresh(_)
        ));
        assert_eq!(ContextSnapshot::from_bytes(&out).unwrap(), snapshot());
        let past = at_limit + 1;
        match subscriber.latest(past, &mut out).unwrap() {
            Sample::Stale { info, age_ns } => {
                assert_eq!(info.stamp_ns, stamp);
                assert_eq!(info.trace_id, 99);
                assert_eq!(age_ns, CONTEXT_MAX_AGE_NS + 1);
                assert_eq!(
                    freshness(&|| past, stamp, CONTEXT_MAX_AGE_NS),
                    Freshness::Stale { age_ns }
                );
            }
            other => panic!("expected Stale, got {other:?}"),
        }
    }

    #[test]
    fn registry_grants_are_exact_for_both_principals() {
        let projector = Principal::WorldProjector;
        let worker = Principal::LlmWorker;
        let mut reg = Registry::with_policy(read_policy(worker));

        // Only the projector owns the two context topics.
        for (name, handle) in [
            (crate::m1::TOPIC_PLANT_STATE, 1u64),
            (crate::m1::TOPIC_CONTROL_CMD, 2),
            (crate::m1::TOPIC_TELEMETRY, 3),
        ] {
            crate::m1::register_topic(&mut reg, crate::m1::Principal::RtCtrl, name, 8192, handle)
                .unwrap();
        }
        register_topic(&mut reg, projector, TOPIC_CONTEXT_NOW, 8192, 4).unwrap();
        register_topic(&mut reg, projector, TOPIC_CONTEXT_DELTAS, 8192, 5).unwrap();
        // The request producer is out of M2-5's two-principal scope; the test
        // harness registers it directly, with the canonical schema id.
        reg.register(
            TOPIC_LLM_REQUEST,
            LLM_REQUEST_SCHEMA_ID,
            SCHEMA_VERSION,
            Kind::Ring,
            8192,
            6,
        )
        .unwrap();
        register_topic(&mut reg, worker, TOPIC_LLM_RESPONSE, 8192, 7).unwrap();

        // The worker may never write M1 or context topics.
        for name in [
            crate::m1::TOPIC_PLANT_STATE,
            crate::m1::TOPIC_CONTROL_CMD,
            crate::m1::TOPIC_TELEMETRY,
            TOPIC_CONTEXT_NOW,
            TOPIC_CONTEXT_DELTAS,
            TOPIC_LLM_REQUEST,
        ] {
            assert_eq!(
                register_topic(&mut reg, worker, name, 8192, 99),
                Err(RegisterError::Unauthorized),
                "worker must not write {name}"
            );
        }
        // Nor may the projector write a worker-owned reply topic.
        assert_eq!(
            register_topic(&mut reg, projector, TOPIC_LLM_RESPONSE, 8192, 99),
            Err(RegisterError::Unauthorized)
        );

        let now = lookup_topic(&reg, worker, TOPIC_CONTEXT_NOW).unwrap();
        assert_eq!(now.handle, 4);
        assert_eq!(now.kind, Kind::Latest);
        assert_eq!(now.schema_id, CONTEXT_NOW_SCHEMA_ID);
        assert_eq!(
            lookup_topic(&reg, worker, TOPIC_CONTEXT_DELTAS)
                .unwrap()
                .handle,
            5
        );
        assert_eq!(
            lookup_topic(&reg, worker, TOPIC_LLM_REQUEST)
                .unwrap()
                .handle,
            6
        );
        assert_eq!(
            lookup_topic(&reg, worker, TOPIC_LLM_RESPONSE),
            Err(LookupError::Denied)
        );
        assert_eq!(
            lookup_topic(&reg, worker, crate::m1::TOPIC_PLANT_STATE),
            Err(LookupError::Denied)
        );
        assert_eq!(
            lookup_topic(&reg, projector, TOPIC_CONTEXT_NOW),
            Err(LookupError::Denied)
        );
        // Prefix leakage is not an M2 grant.
        assert!(!admit(worker, "aios/context/now/extra", Right::Read));
        assert_eq!(
            lookup_topic(&reg, worker, "aios/context/now/extra"),
            Err(LookupError::Denied)
        );
        assert!(!admit(projector, TOPIC_LLM_RESPONSE, Right::Write));
        assert!(!admit(worker, "robot/plant/state/extra", Right::Write));

        let mut proj_reg = Registry::with_policy(read_policy(projector));
        register_topic(&mut proj_reg, worker, TOPIC_LLM_RESPONSE, 8192, 7).unwrap();
        assert_eq!(
            lookup_topic(&proj_reg, projector, TOPIC_LLM_RESPONSE),
            Err(LookupError::Denied)
        );
        assert_eq!(
            lookup_topic(&proj_reg, projector, crate::m1::TOPIC_CONTROL_CMD),
            Err(LookupError::NotFound)
        );
    }

    #[test]
    fn topic_configs_fit_todays_shm_limits() {
        use crate::header::MAX_REGION_BYTES;
        for name in [
            TOPIC_CONTEXT_NOW,
            TOPIC_CONTEXT_DELTAS,
            TOPIC_LLM_REQUEST,
            TOPIC_LLM_RESPONSE,
        ] {
            let def = topic_def(name).unwrap();
            let config = topic_config(name).unwrap();
            assert_eq!(config.schema_id, def.schema_id);
            assert_eq!(config.schema_version, SCHEMA_VERSION);
            assert_eq!(config.kind, def.kind);
            assert!(def.slot_size as usize > SAMPLE_HEADER);
            assert!(config.required_bytes().unwrap() <= MAX_REGION_BYTES);
            assert!(config.required_bytes().unwrap() <= 16 * 1024, "{name}");
        }
        assert_eq!(topic_def("agent/llm/request/extra"), None);
    }
}
