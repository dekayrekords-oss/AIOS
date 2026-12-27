//! Typed, deterministic parse and inference failures.
//!
//! Every reader returns one of these instead of panicking. A malformed GGUF
//! must be rejected the same way on the host and in Ring 3: no `unwrap`, no
//! index that can go out of bounds, and no silent truncation.

use core::fmt;

/// Everything that can go wrong while reading GGUF bytes or running inference.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    /// The four magic bytes are not `GGUF`.
    BadMagic,
    /// Only GGUF version 3 is accepted.
    UnsupportedVersion(u32),
    /// A declared length ran past the end of the caller's slice.
    Truncated,
    /// A `u64` count or length does not fit in `usize` on this machine.
    CountOverflow,
    /// `general.alignment` is not a power of two in `1..=4096`.
    AlignmentInvalid(u32),
    /// The tensor data section does not start on `general.alignment`.
    Misaligned,
    /// A metadata value has an unknown GGUF type tag.
    UnknownValueType(u32),
    /// GGUF arrays of arrays are refused, rather than guessed at.
    NestedArray,
    /// A metadata key or string is not UTF-8.
    InvalidUtf8,
    /// A metadata key that this parser needs appeared twice.
    DuplicateKey,
    /// A required key is absent.
    MissingKey(&'static str),
    /// A key held a value of the wrong GGUF type.
    WrongType {
        key: &'static str,
        expected: &'static str,
    },
    /// A tensor uses a GGML type this crate does not dequantize.
    UnsupportedGgmlType(u32),
    /// A tensor has zero, or more than four, dimensions.
    InvalidDimensions,
    /// A tensor's byte size overflows `usize` arithmetic.
    TensorOverflow,
    /// A tensor's offset or length leaves the data section.
    TensorOutOfBounds,
    /// A required tensor name is not in the file.
    TensorNotFound,
    /// A tensor shape does not match the model configuration.
    ShapeMismatch,
    /// A caller-provided output or scratch slice is too short.
    BufferTooSmall,
    /// A model configuration field is contradictory or unsupported.
    InvalidConfig(&'static str),
    /// A tokenizer token id is outside the vocabulary.
    InvalidToken,
    /// An unmasked model score was NaN or infinite.
    NonFiniteLogits,
    /// The prompt does not fit the sequence left after the pinned context and
    /// warm deltas. `needed` is the prompt's size in tokens, or in bytes when
    /// the staging buffer could not even tokenize it (`bytes`); `limit` is how
    /// many prompt tokens still fit. A distinct condition, never collapsed into
    /// [`Error::InvalidToken`] or silently tokenized as zero.
    PromptTooLong {
        needed: u32,
        limit: u32,
        bytes: bool,
    },
    /// RoPE tables are missing or built for a different configuration.
    InvalidRope,
    /// Generic checked-arithmetic failure.
    Overflow,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadMagic => write!(f, "not a GGUF file"),
            Self::UnsupportedVersion(v) => write!(f, "unsupported GGUF version {v}"),
            Self::Truncated => write!(f, "GGUF data truncated"),
            Self::CountOverflow => write!(f, "GGUF count does not fit in usize"),
            Self::AlignmentInvalid(a) => write!(f, "invalid GGUF alignment {a}"),
            Self::Misaligned => write!(f, "tensor data section is misaligned"),
            Self::UnknownValueType(t) => write!(f, "unknown GGUF value type {t}"),
            Self::NestedArray => write!(f, "nested GGUF arrays are unsupported"),
            Self::InvalidUtf8 => write!(f, "GGUF string is not UTF-8"),
            Self::DuplicateKey => write!(f, "duplicate required GGUF key"),
            Self::MissingKey(k) => write!(f, "missing GGUF key {k}"),
            Self::WrongType { key, expected } => {
                write!(f, "GGUF key {key} must be {expected}")
            }
            Self::UnsupportedGgmlType(t) => write!(f, "unsupported GGML type {t}"),
            Self::InvalidDimensions => write!(f, "invalid tensor dimensions"),
            Self::TensorOverflow => write!(f, "tensor byte size overflow"),
            Self::TensorOutOfBounds => write!(f, "tensor leaves the GGUF data section"),
            Self::TensorNotFound => write!(f, "required tensor not found"),
            Self::ShapeMismatch => write!(f, "tensor shape does not match model config"),
            Self::BufferTooSmall => write!(f, "caller buffer too small"),
            Self::InvalidConfig(why) => write!(f, "invalid model config: {why}"),
            Self::InvalidToken => write!(f, "invalid tokenizer token id"),
            Self::NonFiniteLogits => write!(f, "non-finite model logits"),
            Self::PromptTooLong {
                needed,
                limit,
                bytes,
            } => write!(
                f,
                "prompt too long: {needed} {}, {limit} tokens fit",
                if *bytes { "bytes" } else { "tokens" }
            ),
            Self::InvalidRope => write!(f, "invalid RoPE table"),
            Self::Overflow => write!(f, "arithmetic overflow"),
        }
    }
}
