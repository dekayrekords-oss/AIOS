//! Pure-Rust `no_std` GGUF v3 inference core for M2.
//!
//! This crate is the arithmetic and parsing heart of `m2_llm_worker`: it reads
//! a standard GGUF v3 image borrowed from read-only storage, dequantizes ggml
//! blocks, runs a scalar Transformer forward pass, and manages an explicit
//! three-zone KV cache. It never allocates, never touches a syscall, and never
//! panics on malformed input — every failure is a typed [`error::Error`].
//!
//! # Layers
//!
//! * [`gguf`] — strict header / metadata / tensor-descriptor reader, no copies.
//! * [`quant`] — `F32`, `F16`, `Q4_0`, `Q5_0`, `Q8_0`, `Q4_K`, `Q5_K`,
//!   `Q6_K` dequantization plus a `CpuCaps`-dispatched matvec/dot seam. The
//!   portable scalar kernel works everywhere; x86_64 adds SSE2 and SSE4.1
//!   block kernels (no AVX, for the Celeron J4125 baseline).
//! * [`kv`] — pinned / delta-ring / ephemeral KV zones over caller scratch.
//! * [`model`] — embedding, RMSNorm, RoPE, GQA, SwiGLU, greedy/top-k sampling.
//! * [`tokenizer`] — borrowed byte-level BPE encode/decode.
//!
//! All buffers are owned by the caller. [`model::ScratchLayout`] reports how
//! many `f32` slots a forward pass needs; [`kv::KvCache`] is built from six
//! caller slices. That makes the whole token path usable from Ring 3 with a
//! fixed SHM arena and no global allocator.

#![cfg_attr(not(test), no_std)]

pub mod error;
pub mod fixture;
pub mod gguf;
pub mod kv;
pub mod model;
pub mod par;
pub mod quant;
pub mod tokenizer;

#[cfg(test)]
mod tests;

pub use error::Error;
pub use fixture::tiny as tiny_gguf;
pub use fixture::tiny_padded as tiny_padded_gguf;
pub use fixture::context as context_gguf;
pub use gguf::{GgmlType, Gguf, ModelConfig};
pub use kv::{KvCache, Zone};
pub use model::{forward, prompt_capacity, Scratch, ScratchLayout};
pub use quant::{
    dequantize_row, dot_f32, matvec, CpuCaps, Kernel, FEATURE_AVX, FEATURE_AVX2, FEATURE_F16C,
    FEATURE_SSE2, FEATURE_SSE41, FEATURE_SSSE3,
};
pub use tokenizer::Tokenizer;

/// GGUF format version this crate accepts.
pub const GGUF_VERSION: u32 = gguf::GGUF_VERSION;
