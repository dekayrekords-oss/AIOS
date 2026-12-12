//! Strict GGUF v3 reader: header, metadata, tensor descriptors and aligned data.
//!
//! Nothing here allocates. Metadata entries are scanned twice: once to learn
//! `general.architecture` and `general.alignment`, once to read the
//! architecture-prefixed fields. Array payloads are kept as borrowed slices and
//! walked on demand, so a 60k-token vocabulary does not need a host `Vec`.

use crate::error::Error;

pub const GGUF_MAGIC: [u8; 4] = *b"GGUF";
pub const GGUF_VERSION: u32 = 3;
pub const DEFAULT_ALIGNMENT: u32 = 32;
/// Context assumed when an image omits `<arch>.context_length` (the parser's
/// historical ceiling). Exports that carry the key, including the fixtures and
/// every llama.cpp/Qwen2 release, are never clamped by it.
pub const DEFAULT_CONTEXT_LEN: usize = 4096;
pub const HEADER_LEN: usize = 24;

// GGUF metadata value tags.
pub const TYPE_U8: u32 = 0;
pub const TYPE_I8: u32 = 1;
pub const TYPE_U16: u32 = 2;
pub const TYPE_I16: u32 = 3;
pub const TYPE_U32: u32 = 4;
pub const TYPE_I32: u32 = 5;
pub const TYPE_F32: u32 = 6;
pub const TYPE_BOOL: u32 = 7;
pub const TYPE_STRING: u32 = 8;
pub const TYPE_ARRAY: u32 = 9;
pub const TYPE_U64: u32 = 10;
pub const TYPE_I64: u32 = 11;
pub const TYPE_F64: u32 = 12;

/// The GGML tensor types this crate dequantizes. Variant names mirror the
/// ggml wire names (`Q4_0`, `Q4_K`) rather than Rust style; discriminants are
/// the canonical `enum ggml_type` values as stored in a GGUF tensor header.
#[allow(non_camel_case_types)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum GgmlType {
    F32 = 0,
    F16 = 1,
    Q4_0 = 2,
    Q5_0 = 6,
    Q8_0 = 8,
    Q4_K = 12,
    Q5_K = 13,
    Q6_K = 14,
}

impl GgmlType {
    pub fn from_tag(tag: u32) -> Option<Self> {
        match tag {
            0 => Some(Self::F32),
            1 => Some(Self::F16),
            2 => Some(Self::Q4_0),
            6 => Some(Self::Q5_0),
            8 => Some(Self::Q8_0),
            12 => Some(Self::Q4_K),
            13 => Some(Self::Q5_K),
            14 => Some(Self::Q6_K),
            _ => None,
        }
    }

    /// Number of elements in one quantization block (1 for plain floats).
    pub fn block_size(self) -> usize {
        match self {
            Self::F32 | Self::F16 => 1,
            Self::Q4_0 | Self::Q5_0 | Self::Q8_0 => 32,
            Self::Q4_K | Self::Q5_K | Self::Q6_K => 256,
        }
    }

    /// Bytes occupied by one quantization block.
    pub fn block_bytes(self) -> usize {
        match self {
            Self::F32 => 4,
            Self::F16 => 2,
            Self::Q4_0 => 18,
            // f16 d + 4 high-bit bytes + 16 nibble bytes (32 weights).
            Self::Q5_0 => 22,
            Self::Q8_0 => 34,
            Self::Q4_K => 144,
            // 2x f16 + 12 packed scales + 128 low nibbles + 32 high bits.
            Self::Q5_K => 176,
            // 128 low nibbles + 64 high bits + 16 i8 scales + f16 d.
            Self::Q6_K => 210,
        }
    }

    /// Byte size of a row of `n` elements. Quantized rows must be block aligned.
    pub fn row_bytes(self, n: usize) -> Option<usize> {
        match self {
            Self::F32 => n.checked_mul(4),
            Self::F16 => n.checked_mul(2),
            Self::Q4_0 | Self::Q5_0 | Self::Q8_0 | Self::Q4_K | Self::Q5_K | Self::Q6_K => {
                let bs = self.block_size();
                if n % bs != 0 {
                    return None;
                }
                (n / bs).checked_mul(self.block_bytes())
            }
        }
    }
}

/// Architecture a GGUF model was exported from.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Arch {
    Llama,
    Qwen2,
}

impl Arch {
    pub fn prefix(self) -> &'static [u8] {
        match self {
            Self::Llama => b"llama",
            Self::Qwen2 => b"qwen2",
        }
    }

    /// Llama uses interleaved rotary pairs, Qwen2 uses the split-half (NeoX) layout.
    pub fn rope_half_split(self) -> bool {
        matches!(self, Self::Qwen2)
    }
}

/// Validated model geometry, read from an architecture-prefixed metadata block.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ModelConfig {
    pub arch: Arch,
    pub dim: usize,
    pub hidden_dim: usize,
    pub layers: usize,
    pub heads: usize,
    pub kv_heads: usize,
    pub vocab_size: usize,
    /// Context the model is sized for, in tokens, read from
    /// `<arch>.context_length` (the GGUF key every llama.cpp/Qwen2 export
    /// carries). Inference code must take its sequence limit from here rather
    /// than from a compiled-in constant.
    pub context_len: usize,
    pub rope_theta: f32,
    pub rope_dim: usize,
    pub rms_eps: f32,
    pub alignment: u32,
}

impl ModelConfig {
    /// Check the geometry before any buffer is sized from it.
    pub fn validate(&self) -> Result<(), Error> {
        if self.dim == 0 || self.hidden_dim == 0 || self.layers == 0 || self.vocab_size == 0 {
            return Err(Error::InvalidConfig("zero dimension"));
        }
        if self.context_len == 0 {
            return Err(Error::InvalidConfig("zero context length"));
        }
        if self.heads == 0 || self.kv_heads == 0 || self.heads % self.kv_heads != 0 {
            return Err(Error::InvalidConfig(
                "head count not divisible by kv_head count",
            ));
        }
        if self.dim % self.heads != 0 {
            return Err(Error::InvalidConfig(
                "dimension not divisible by head count",
            ));
        }
        if self.rope_dim == 0 || self.rope_dim > self.head_dim() || self.rope_dim % 2 != 0 {
            return Err(Error::InvalidConfig("invalid rotary dimension"));
        }
        if !self.rope_theta.is_finite() || self.rope_theta <= 0.0 {
            return Err(Error::InvalidConfig("invalid rope theta"));
        }
        if !self.rms_eps.is_finite() || self.rms_eps < 0.0 {
            return Err(Error::InvalidConfig("invalid rms epsilon"));
        }
        if !self.alignment.is_power_of_two() || self.alignment > 4096 {
            return Err(Error::AlignmentInvalid(self.alignment));
        }
        Ok(())
    }

    pub fn head_dim(&self) -> usize {
        self.dim / self.heads
    }

    pub fn kv_dim(&self) -> usize {
        self.head_dim() * self.kv_heads
    }

    pub fn kv_mul(&self) -> usize {
        self.heads / self.kv_heads
    }

    /// Token slots addressable by one RoPE position table: the model's own
    /// declared context. Buffers that cannot hold it refuse a longer sequence
    /// in [`ScratchLayout::new`](crate::model::ScratchLayout) instead of
    /// silently truncating at a compiled-in constant.
    pub fn max_seq_len(&self) -> usize {
        self.context_len
    }
}

/// A borrowed GGUF array: element tag, count and the exact payload bytes.
#[derive(Clone, Copy, Debug)]
pub struct ArrayView<'a> {
    pub elem: u32,
    pub count: usize,
    pub payload: &'a [u8],
}

/// One metadata value, borrowed straight from the caller's bytes.
#[derive(Clone, Copy, Debug)]
pub enum Value<'a> {
    U8(u8),
    I8(i8),
    U16(u16),
    I16(i16),
    U32(u32),
    I32(i32),
    F32(f32),
    Bool(bool),
    U64(u64),
    I64(i64),
    F64(f64),
    String(&'a [u8]),
    Array(ArrayView<'a>),
}

/// Walk a borrowed array without allocating.
#[derive(Clone, Debug)]
pub struct ArrayIter<'a> {
    elem: u32,
    left: usize,
    cur: Cursor<'a>,
}

impl<'a> ArrayIter<'a> {
    /// Iterate the elements of a previously scanned array view.
    pub fn from_view(view: ArrayView<'a>) -> Self {
        Self {
            elem: view.elem,
            left: view.count,
            cur: Cursor::new(view.payload),
        }
    }
}

impl<'a> Iterator for ArrayIter<'a> {
    type Item = Result<Value<'a>, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.left == 0 {
            return None;
        }
        self.left -= 1;
        Some(read_scalar(&mut self.cur, self.elem))
    }
}

/// A bounded reader over `&[u8]`. Every method checks before it advances.
#[derive(Clone, Debug)]
pub struct Cursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    pub fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    pub fn at(bytes: &'a [u8], pos: usize) -> Result<Self, Error> {
        if pos > bytes.len() {
            return Err(Error::Truncated);
        }
        Ok(Self { bytes, pos })
    }

    pub fn pos(&self) -> usize {
        self.pos
    }

    pub fn remaining(&self) -> usize {
        self.bytes.len() - self.pos
    }

    pub fn take(&mut self, n: usize) -> Result<&'a [u8], Error> {
        let end = self.pos.checked_add(n).ok_or(Error::CountOverflow)?;
        if end > self.bytes.len() {
            return Err(Error::Truncated);
        }
        let out = &self.bytes[self.pos..end];
        self.pos = end;
        Ok(out)
    }

    pub fn u8(&mut self) -> Result<u8, Error> {
        Ok(self.take(1)?[0])
    }

    pub fn i8(&mut self) -> Result<i8, Error> {
        Ok(self.u8()? as i8)
    }

    fn le<const N: usize>(&mut self) -> Result<[u8; N], Error> {
        let mut out = [0u8; N];
        out.copy_from_slice(self.take(N)?);
        Ok(out)
    }

    pub fn u16(&mut self) -> Result<u16, Error> {
        Ok(u16::from_le_bytes(self.le::<2>()?))
    }

    pub fn i16(&mut self) -> Result<i16, Error> {
        Ok(i16::from_le_bytes(self.le::<2>()?))
    }

    pub fn u32(&mut self) -> Result<u32, Error> {
        Ok(u32::from_le_bytes(self.le::<4>()?))
    }

    pub fn i32(&mut self) -> Result<i32, Error> {
        Ok(i32::from_le_bytes(self.le::<4>()?))
    }

    pub fn u64(&mut self) -> Result<u64, Error> {
        Ok(u64::from_le_bytes(self.le::<8>()?))
    }

    pub fn i64(&mut self) -> Result<i64, Error> {
        Ok(i64::from_le_bytes(self.le::<8>()?))
    }

    pub fn f32(&mut self) -> Result<f32, Error> {
        Ok(f32::from_le_bytes(self.le::<4>()?))
    }

    pub fn f64(&mut self) -> Result<f64, Error> {
        Ok(f64::from_le_bytes(self.le::<8>()?))
    }

    /// GGUF string: `u64` byte length followed by UTF-8 bytes (no NUL).
    pub fn string(&mut self) -> Result<&'a [u8], Error> {
        let len = to_usize(self.u64()?)?;
        let raw = self.take(len)?;
        if core::str::from_utf8(raw).is_err() {
            return Err(Error::InvalidUtf8);
        }
        Ok(raw)
    }

    pub fn array_view(&mut self, elem: u32, count: u64) -> Result<ArrayView<'a>, Error> {
        let payload = take_array_payload(self, elem, count)?;
        Ok(ArrayView {
            elem,
            count: to_usize(count)?,
            payload,
        })
    }
}

fn to_usize(n: u64) -> Result<usize, Error> {
    usize::try_from(n).map_err(|_| Error::CountOverflow)
}

fn elem_size(tag: u32) -> Option<usize> {
    match tag {
        TYPE_U8 | TYPE_I8 | TYPE_BOOL => Some(1),
        TYPE_U16 | TYPE_I16 => Some(2),
        TYPE_U32 | TYPE_I32 | TYPE_F32 => Some(4),
        TYPE_U64 | TYPE_I64 | TYPE_F64 => Some(8),
        _ => None,
    }
}

/// Consume an array payload and return exactly its bytes.
fn take_array_payload<'a>(cur: &mut Cursor<'a>, elem: u32, count: u64) -> Result<&'a [u8], Error> {
    if elem == TYPE_ARRAY {
        return Err(Error::NestedArray);
    }
    let start = cur.pos();
    if elem == TYPE_STRING {
        for _ in 0..count {
            let len = to_usize(cur.u64()?)?;
            cur.take(len)?;
        }
    } else {
        let size = elem_size(elem).ok_or(Error::UnknownValueType(elem))?;
        let bytes = to_usize(count)?
            .checked_mul(size)
            .ok_or(Error::CountOverflow)?;
        cur.take(bytes)?;
    }
    Ok(&cur.bytes[start..cur.pos()])
}

fn read_scalar<'a>(cur: &mut Cursor<'a>, tag: u32) -> Result<Value<'a>, Error> {
    Ok(match tag {
        TYPE_U8 => Value::U8(cur.u8()?),
        TYPE_I8 => Value::I8(cur.i8()?),
        TYPE_U16 => Value::U16(cur.u16()?),
        TYPE_I16 => Value::I16(cur.i16()?),
        TYPE_U32 => Value::U32(cur.u32()?),
        TYPE_I32 => Value::I32(cur.i32()?),
        TYPE_F32 => Value::F32(cur.f32()?),
        TYPE_BOOL => Value::Bool(cur.u8()? != 0),
        TYPE_U64 => Value::U64(cur.u64()?),
        TYPE_I64 => Value::I64(cur.i64()?),
        TYPE_F64 => Value::F64(cur.f64()?),
        TYPE_STRING => Value::String(cur.string()?),
        TYPE_ARRAY => return Err(Error::NestedArray),
        _ => return Err(Error::UnknownValueType(tag)),
    })
}

/// Read a value whose type tag has already been consumed by the caller.
fn read_value_body<'a>(cur: &mut Cursor<'a>, tag: u32) -> Result<Value<'a>, Error> {
    if tag == TYPE_ARRAY {
        let elem = cur.u32()?;
        let count = cur.u64()?;
        Ok(Value::Array(cur.array_view(elem, count)?))
    } else {
        read_scalar(cur, tag)
    }
}

fn skip_value(cur: &mut Cursor<'_>, tag: u32) -> Result<(), Error> {
    if tag == TYPE_ARRAY {
        let elem = cur.u32()?;
        let count = cur.u64()?;
        take_array_payload(cur, elem, count)?;
        return Ok(());
    }
    let size = if tag == TYPE_STRING {
        None
    } else {
        Some(elem_size(tag).ok_or(Error::UnknownValueType(tag))?)
    };
    match size {
        Some(n) => {
            cur.take(n)?;
        }
        None => {
            let len = to_usize(cur.u64()?)?;
            cur.take(len)?;
        }
    }
    Ok(())
}

fn align_up(value: usize, alignment: usize) -> Result<usize, Error> {
    let rem = value % alignment;
    if rem == 0 {
        return Ok(value);
    }
    value.checked_add(alignment - rem).ok_or(Error::Overflow)
}

fn arch_key(key: &[u8], arch: &[u8], suffix: &[u8]) -> bool {
    key.len() == arch.len() + 1 + suffix.len()
        && &key[..arch.len()] == arch
        && key[arch.len()] == b'.'
        && &key[arch.len() + 1..] == suffix
}

/// Metadata kept after the second scan. Arrays stay borrowed.
#[derive(Clone, Copy, Debug, Default)]
pub struct Meta<'a> {
    pub arch: Option<Arch>,
    pub name: Option<&'a [u8]>,
    pub alignment: u32,
    pub dim: Option<usize>,
    pub hidden_dim: Option<usize>,
    pub layers: Option<usize>,
    pub heads: Option<usize>,
    pub kv_heads: Option<usize>,
    pub vocab_size: Option<usize>,
    /// `<arch>.context_length`: the context the model was trained for, in
    /// tokens. Optional because a few exports omit it; [`ModelConfig`] then
    /// falls back to [`DEFAULT_CONTEXT_LEN`].
    pub context_len: Option<usize>,
    pub rope_theta: Option<f32>,
    pub rope_dim: Option<usize>,
    pub rms_eps: Option<f32>,
    pub tokens: Option<ArrayView<'a>>,
    pub merges: Option<ArrayView<'a>>,
    pub scores: Option<ArrayView<'a>>,
    pub tokenizer_model: Option<&'a [u8]>,
    pub bos_id: Option<usize>,
    pub eos_id: Option<usize>,
    pub add_bos: bool,
    pub add_eos: bool,
}

#[derive(Clone, Copy)]
struct Scan<'a> {
    arch: Arch,
    alignment: u32,
    meta_end: usize,
    arch_bytes: &'a [u8],
}

fn scan_meta(bytes: &[u8], meta_start: usize, count: usize) -> Result<Scan<'_>, Error> {
    let mut cur = Cursor::at(bytes, meta_start)?;
    let mut arch_bytes: Option<&[u8]> = None;
    let mut alignment = DEFAULT_ALIGNMENT;
    let mut seen_arch = false;
    let mut seen_align = false;
    for _ in 0..count {
        let key = cur.string()?;
        let tag = cur.u32()?;
        if key == b"general.architecture" {
            if seen_arch {
                return Err(Error::DuplicateKey);
            }
            seen_arch = true;
            if tag != TYPE_STRING {
                return Err(Error::WrongType {
                    key: "general.architecture",
                    expected: "string",
                });
            }
            arch_bytes = Some(cur.string()?);
        } else if key == b"general.alignment" {
            if seen_align {
                return Err(Error::DuplicateKey);
            }
            seen_align = true;
            if tag != TYPE_U32 {
                return Err(Error::WrongType {
                    key: "general.alignment",
                    expected: "uint32",
                });
            }
            alignment = cur.u32()?;
        } else {
            skip_value(&mut cur, tag)?;
        }
    }
    let arch_bytes = arch_bytes.ok_or(Error::MissingKey("general.architecture"))?;
    let arch = match arch_bytes {
        b"llama" => Arch::Llama,
        b"qwen2" => Arch::Qwen2,
        _ => return Err(Error::InvalidConfig("unsupported architecture")),
    };
    if !alignment.is_power_of_two() || alignment == 0 || alignment > 4096 {
        return Err(Error::AlignmentInvalid(alignment));
    }
    Ok(Scan {
        arch,
        alignment,
        meta_end: cur.pos(),
        arch_bytes,
    })
}

fn mark(seen: &mut u32, bit: u32) -> Result<(), Error> {
    if *seen & bit != 0 {
        return Err(Error::DuplicateKey);
    }
    *seen |= bit;
    Ok(())
}

fn dim_u32(cur: &mut Cursor<'_>, tag: u32, key: &'static str) -> Result<usize, Error> {
    if tag != TYPE_U32 {
        return Err(Error::WrongType {
            key,
            expected: "uint32",
        });
    }
    Ok(cur.u32()? as usize)
}

fn dim_f32(cur: &mut Cursor<'_>, tag: u32, key: &'static str) -> Result<f32, Error> {
    if tag != TYPE_F32 {
        return Err(Error::WrongType {
            key,
            expected: "float32",
        });
    }
    cur.f32()
}

fn id_u32(cur: &mut Cursor<'_>, tag: u32, key: &'static str) -> Result<usize, Error> {
    match tag {
        TYPE_U32 => Ok(cur.u32()? as usize),
        TYPE_I32 => {
            let v = cur.i32()?;
            Ok(usize::try_from(v).map_err(|_| Error::InvalidToken)?)
        }
        _ => Err(Error::WrongType {
            key,
            expected: "uint32",
        }),
    }
}

fn string_array<'a>(
    cur: &mut Cursor<'a>,
    tag: u32,
    key: &'static str,
) -> Result<ArrayView<'a>, Error> {
    if tag != TYPE_ARRAY {
        return Err(Error::WrongType {
            key,
            expected: "array",
        });
    }
    let elem = cur.u32()?;
    if elem != TYPE_STRING {
        return Err(Error::WrongType {
            key,
            expected: "string array",
        });
    }
    let count = cur.u64()?;
    cur.array_view(elem, count)
}

fn f32_array<'a>(
    cur: &mut Cursor<'a>,
    tag: u32,
    key: &'static str,
) -> Result<ArrayView<'a>, Error> {
    if tag != TYPE_ARRAY {
        return Err(Error::WrongType {
            key,
            expected: "array",
        });
    }
    let elem = cur.u32()?;
    if elem != TYPE_F32 {
        return Err(Error::WrongType {
            key,
            expected: "float32 array",
        });
    }
    let count = cur.u64()?;
    cur.array_view(elem, count)
}

#[allow(clippy::too_many_lines)]
fn parse_meta<'a>(
    bytes: &'a [u8],
    meta_start: usize,
    count: usize,
    scan: Scan<'a>,
) -> Result<Meta<'a>, Error> {
    let mut cur = Cursor::at(bytes, meta_start)?;
    let mut meta = Meta {
        arch: Some(scan.arch),
        alignment: scan.alignment,
        ..Meta::default()
    };
    let mut seen = 0u32;
    const F_DIM: u32 = 1 << 0;
    const F_HIDDEN: u32 = 1 << 1;
    const F_LAYERS: u32 = 1 << 2;
    const F_HEADS: u32 = 1 << 3;
    const F_KV_HEADS: u32 = 1 << 4;
    const F_VOCAB: u32 = 1 << 5;
    const F_ROPE: u32 = 1 << 6;
    const F_ROPE_DIM: u32 = 1 << 7;
    const F_EPS: u32 = 1 << 8;
    const F_TOKENS: u32 = 1 << 9;
    const F_MERGES: u32 = 1 << 10;
    const F_SCORES: u32 = 1 << 11;
    const F_BOS: u32 = 1 << 12;
    const F_EOS: u32 = 1 << 13;
    const F_CTX: u32 = 1 << 14;

    for _ in 0..count {
        let key = cur.string()?;
        let tag = cur.u32()?;
        if key == b"general.name" {
            if tag != TYPE_STRING {
                return Err(Error::WrongType {
                    key: "general.name",
                    expected: "string",
                });
            }
            meta.name = Some(cur.string()?);
        } else if arch_key(key, scan.arch_bytes, b"dimension")
            || arch_key(key, scan.arch_bytes, b"embedding_length")
        {
            // llama uses `<arch>.dimension`; qwen2 uses `<arch>.embedding_length`.
            mark(&mut seen, F_DIM)?;
            meta.dim = Some(dim_u32(&mut cur, tag, "dimension")?);
        } else if arch_key(key, scan.arch_bytes, b"feed_forward_length") {
            mark(&mut seen, F_HIDDEN)?;
            meta.hidden_dim = Some(dim_u32(&mut cur, tag, "feed_forward_length")?);
        } else if arch_key(key, scan.arch_bytes, b"block_count") {
            mark(&mut seen, F_LAYERS)?;
            meta.layers = Some(dim_u32(&mut cur, tag, "block_count")?);
        } else if arch_key(key, scan.arch_bytes, b"attention.head_count") {
            mark(&mut seen, F_HEADS)?;
            meta.heads = Some(dim_u32(&mut cur, tag, "attention.head_count")?);
        } else if arch_key(key, scan.arch_bytes, b"attention.head_count_kv") {
            mark(&mut seen, F_KV_HEADS)?;
            meta.kv_heads = Some(dim_u32(&mut cur, tag, "attention.head_count_kv")?);
        } else if arch_key(key, scan.arch_bytes, b"attention.layer_norm_rms_epsilon") {
            mark(&mut seen, F_EPS)?;
            meta.rms_eps = Some(dim_f32(&mut cur, tag, "attention.layer_norm_rms_epsilon")?);
        } else if arch_key(key, scan.arch_bytes, b"rope.freq_base") {
            mark(&mut seen, F_ROPE)?;
            meta.rope_theta = Some(dim_f32(&mut cur, tag, "rope.freq_base")?);
        } else if arch_key(key, scan.arch_bytes, b"rope.dimension_count") {
            mark(&mut seen, F_ROPE_DIM)?;
            meta.rope_dim = Some(dim_u32(&mut cur, tag, "rope.dimension_count")?);
        } else if arch_key(key, scan.arch_bytes, b"vocab_size") {
            mark(&mut seen, F_VOCAB)?;
            meta.vocab_size = Some(id_u32(&mut cur, tag, "vocab_size")?);
        } else if arch_key(key, scan.arch_bytes, b"context_length") {
            mark(&mut seen, F_CTX)?;
            meta.context_len = Some(dim_u32(&mut cur, tag, "context_length")?);
        } else if key == b"tokenizer.ggml.tokens" {
            mark(&mut seen, F_TOKENS)?;
            meta.tokens = Some(string_array(&mut cur, tag, "tokenizer.ggml.tokens")?);
        } else if key == b"tokenizer.ggml.merges" {
            mark(&mut seen, F_MERGES)?;
            meta.merges = Some(string_array(&mut cur, tag, "tokenizer.ggml.merges")?);
        } else if key == b"tokenizer.ggml.scores" {
            mark(&mut seen, F_SCORES)?;
            meta.scores = Some(f32_array(&mut cur, tag, "tokenizer.ggml.scores")?);
        } else if key == b"tokenizer.ggml.model" {
            if tag != TYPE_STRING {
                return Err(Error::WrongType {
                    key: "tokenizer.ggml.model",
                    expected: "string",
                });
            }
            meta.tokenizer_model = Some(cur.string()?);
        } else if key == b"tokenizer.ggml.bos_token_id" {
            mark(&mut seen, F_BOS)?;
            meta.bos_id = Some(id_u32(&mut cur, tag, "tokenizer.ggml.bos_token_id")?);
        } else if key == b"tokenizer.ggml.eos_token_id" {
            mark(&mut seen, F_EOS)?;
            meta.eos_id = Some(id_u32(&mut cur, tag, "tokenizer.ggml.eos_token_id")?);
        } else if key == b"tokenizer.ggml.add_bos_token" {
            if tag != TYPE_BOOL {
                return Err(Error::WrongType {
                    key: "tokenizer.ggml.add_bos_token",
                    expected: "bool",
                });
            }
            meta.add_bos = cur.u8()? != 0;
        } else if key == b"tokenizer.ggml.add_eos_token" {
            if tag != TYPE_BOOL {
                return Err(Error::WrongType {
                    key: "tokenizer.ggml.add_eos_token",
                    expected: "bool",
                });
            }
            meta.add_eos = cur.u8()? != 0;
        } else {
            read_value_body(&mut cur, tag)?;
        }
    }
    if cur.pos() != scan.meta_end {
        return Err(Error::Truncated);
    }
    Ok(meta)
}

/// Parsed description of one tensor. Dimensions follow GGUF order: `[ne0, ne1, ne2, ne3]`.
#[derive(Clone, Copy, Debug)]
pub struct TensorInfo<'a> {
    pub name: &'a [u8],
    pub dims: [u64; 4],
    pub ndim: usize,
    pub dtype: GgmlType,
    pub offset: u64,
    pub len: usize,
}

impl<'a> TensorInfo<'a> {
    pub fn ne(&self, i: usize) -> usize {
        to_usize(self.dims[i]).unwrap_or(0)
    }

    /// Bytes used by one row of `n` elements of this tensor's type.
    pub fn row_bytes(&self, n: usize) -> Option<usize> {
        self.dtype.row_bytes(n)
    }
}

/// A validated, borrowed GGUF v3 file.
#[derive(Clone, Debug)]
pub struct Gguf<'a> {
    bytes: &'a [u8],
    pub version: u32,
    pub tensor_count: usize,
    pub meta: Meta<'a>,
    tensors_start: usize,
    data_offset: usize,
    data_len: usize,
}

impl<'a> Gguf<'a> {
    /// Parse a whole GGUF image. No copies and no allocation are made.
    pub fn parse(bytes: &'a [u8]) -> Result<Self, Error> {
        let mut cur = Cursor::new(bytes);
        if cur.take(4)? != GGUF_MAGIC {
            return Err(Error::BadMagic);
        }
        let version = cur.u32()?;
        if version != GGUF_VERSION {
            return Err(Error::UnsupportedVersion(version));
        }
        let tensor_count = to_usize(cur.u64()?)?;
        let kv_count = to_usize(cur.u64()?)?;
        if cur.pos() != HEADER_LEN {
            return Err(Error::Truncated);
        }
        let scan = scan_meta(bytes, HEADER_LEN, kv_count)?;
        let meta = parse_meta(bytes, HEADER_LEN, kv_count, scan)?;
        let tensors_start = scan.meta_end;

        // Walk the descriptors once to learn their sizes and the data start.
        let mut desc = Cursor::at(bytes, tensors_start)?;
        let mut max_end = 0u64;
        for _ in 0..tensor_count {
            let info = read_tensor_info(&mut desc)?;
            let end = (info.offset as u128) + (info.len as u128);
            if end > u64::MAX as u128 {
                return Err(Error::TensorOverflow);
            }
            max_end = max_end.max(end as u64);
        }
        let data_offset = align_up(desc.pos(), scan.alignment as usize)?;
        if data_offset > bytes.len() {
            return Err(Error::Truncated);
        }
        let end = to_usize(max_end)?;
        let data_len = bytes.len() - data_offset;
        if end > data_len {
            return Err(Error::TensorOutOfBounds);
        }
        Ok(Self {
            bytes,
            version,
            tensor_count,
            meta,
            tensors_start,
            data_offset,
            data_len,
        })
    }

    pub fn config(&self) -> Result<ModelConfig, Error> {
        let m = &self.meta;
        let cfg = ModelConfig {
            arch: m.arch.ok_or(Error::MissingKey("general.architecture"))?,
            dim: m.dim.ok_or(Error::MissingKey("dimension"))?,
            hidden_dim: m
                .hidden_dim
                .ok_or(Error::MissingKey("feed_forward_length"))?,
            layers: m.layers.ok_or(Error::MissingKey("block_count"))?,
            heads: m.heads.ok_or(Error::MissingKey("attention.head_count"))?,
            kv_heads: m
                .kv_heads
                .unwrap_or(m.heads.ok_or(Error::MissingKey("attention.head_count"))?),
            // Many exports (e.g. qwen2) omit vocab_size; the token array is
            // the authoritative vocabulary in that case.
            vocab_size: m
                .vocab_size
                .or_else(|| m.tokens.map(|t| t.count))
                .ok_or(Error::MissingKey("vocab_size"))?,
            context_len: m.context_len.unwrap_or(DEFAULT_CONTEXT_LEN),
            rope_theta: m.rope_theta.unwrap_or(10_000.0),
            rope_dim: m.rope_dim.unwrap_or_else(|| {
                m.dim
                    .unwrap_or(0)
                    .checked_div(m.heads.unwrap_or(1))
                    .unwrap_or(0)
            }),
            rms_eps: m.rms_eps.unwrap_or(1e-5),
            alignment: m.alignment,
        };
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn tensors(&self) -> TensorIter<'_> {
        TensorIter {
            cur: Cursor::at(self.bytes, self.tensors_start).unwrap_or_else(|_| {
                // parse() already validated this position; keep the iterator infallible.
                Cursor::new(&[])
            }),
            left: self.tensor_count,
        }
    }

    pub fn tensor(&self, name: &[u8]) -> Result<TensorInfo<'_>, Error> {
        self.tensors()
            .find(|t| t.as_ref().map_or(false, |v| v.name == name))
            .ok_or(Error::TensorNotFound)?
    }

    /// Borrow the exact bytes of a tensor, checked against the data section.
    pub fn tensor_bytes(&self, info: &TensorInfo<'_>) -> Result<&'a [u8], Error> {
        let start = to_usize(info.offset)?;
        let end = start.checked_add(info.len).ok_or(Error::TensorOverflow)?;
        if end > self.data_len {
            return Err(Error::TensorOutOfBounds);
        }
        let bytes = self.bytes;
        Ok(&bytes[self.data_offset + start..self.data_offset + end])
    }

    pub fn data_len(&self) -> usize {
        self.data_len
    }

    pub fn data_offset(&self) -> usize {
        self.data_offset
    }
}

/// Iterates tensor descriptors on demand; no descriptor table is retained.
pub struct TensorIter<'a> {
    cur: Cursor<'a>,
    left: usize,
}

impl<'a> Iterator for TensorIter<'a> {
    type Item = Result<TensorInfo<'a>, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.left == 0 {
            return None;
        }
        self.left -= 1;
        Some(read_tensor_info(&mut self.cur))
    }
}

fn read_tensor_info<'a>(cur: &mut Cursor<'a>) -> Result<TensorInfo<'a>, Error> {
    let name = cur.string()?;
    let ndim = cur.u32()? as usize;
    if ndim == 0 || ndim > 4 {
        return Err(Error::InvalidDimensions);
    }
    let mut dims = [0u64; 4];
    for d in &mut dims[..ndim] {
        *d = cur.u64()?;
        if *d == 0 {
            return Err(Error::InvalidDimensions);
        }
    }
    let tag = cur.u32()?;
    let dtype = GgmlType::from_tag(tag).ok_or(Error::UnsupportedGgmlType(tag))?;
    let offset = cur.u64()?;
    let mut count = 1usize;
    for &d in &dims[..ndim] {
        count = count
            .checked_mul(to_usize(d)?)
            .ok_or(Error::TensorOverflow)?;
    }
    // GGUF stores dimensions innermost-first: dims[0] is the row length that
    // ggml quantizes into blocks. The outer dimensions need no block alignment.
    let first = to_usize(dims[0])?;
    if first == 0 {
        return Err(Error::InvalidDimensions);
    }
    let rows = count / first;
    let len = dtype
        .row_bytes(first)
        .and_then(|rb| rb.checked_mul(rows))
        .ok_or(Error::TensorOverflow)?;
    Ok(TensorInfo {
        name,
        dims,
        ndim,
        dtype,
        offset,
        len,
    })
}

/// Build a `ModelConfig` directly (used by the in-memory fixture and tests).
pub fn config_from_parts(
    arch: Arch,
    dim: usize,
    hidden_dim: usize,
    layers: usize,
    heads: usize,
    kv_heads: usize,
    vocab_size: usize,
) -> Result<ModelConfig, Error> {
    let cfg = ModelConfig {
        arch,
        dim,
        hidden_dim,
        layers,
        heads,
        kv_heads,
        vocab_size,
        context_len: DEFAULT_CONTEXT_LEN,
        rope_theta: 10_000.0,
        rope_dim: dim / heads,
        rms_eps: 1e-5,
        alignment: DEFAULT_ALIGNMENT,
    };
    cfg.validate()?;
    Ok(cfg)
}
