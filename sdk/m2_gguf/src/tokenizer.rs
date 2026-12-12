//! Minimal GGUF BPE tokenizer over borrowed metadata arrays.
//!
//! `tokenizer.ggml.tokens`, `.merges` and `.scores` stay in the GGUF image;
//! ids are resolved by re-walking the arrays. That costs a little CPU at load
//! time but keeps the crate free of `alloc` and keeps the fixtures tiny.

use crate::error::Error;
use crate::gguf::{ArrayIter, ArrayView, Gguf, Value, TYPE_F32};

#[derive(Clone, Copy, Debug)]
pub struct Tokenizer<'a> {
    tokens: ArrayView<'a>,
    merges: Option<ArrayView<'a>>,
    scores: Option<ArrayView<'a>>,
    bos: Option<usize>,
    eos: Option<usize>,
}

fn iter<'a>(view: ArrayView<'a>) -> ArrayIter<'a> {
    ArrayIter::from_view(view)
}

/// GPT-2's byte alphabet: printable bytes keep themselves; the remaining 72
/// bytes map to U+0100.. in ascending byte order (space -> U+0120, LF -> U+010A).
/// Qwen2 GGUF exports use this alphabet (`tokenizer.ggml.model=gpt2`).
fn gpt2_printable(b: u8) -> bool {
    matches!(b, b'!'..=b'~' | 0xa1..=0xac | 0xae..=0xff)
}

fn gpt2_char(byte: u8) -> char {
    if gpt2_printable(byte) {
        return byte as char;
    }
    let rank = (0..byte).filter(|&b| !gpt2_printable(b)).count() as u32;
    char::from_u32(256 + rank).unwrap_or('\u{fffd}')
}

/// Inverse of [`gpt2_char`]. `None` for characters outside the byte alphabet;
/// callers then keep the token's original UTF-8 bytes (CJK tokens, etc.).
fn gpt2_byte(ch: char) -> Option<u8> {
    let cp = ch as u32;
    if cp <= 0xff && gpt2_printable(cp as u8) {
        return Some(cp as u8);
    }
    if (256..=327).contains(&cp) {
        let want = cp - 256;
        let mut rank = 0u32;
        for b in 0u8..=0xff {
            if !gpt2_printable(b) {
                if rank == want {
                    return Some(b);
                }
                rank += 1;
            }
        }
    }
    None
}

/// Decode one UTF-8 scalar; used by [`Tokenizer::decode`] to walk token strings.
fn next_char(bytes: &[u8]) -> Result<(char, usize), Error> {
    let b0 = *bytes.first().ok_or(Error::InvalidToken)?;
    let n = if b0 < 0x80 {
        1
    } else if b0 < 0xe0 {
        2
    } else if b0 < 0xf0 {
        3
    } else {
        4
    };
    let part = bytes.get(..n).ok_or(Error::InvalidToken)?;
    let s = core::str::from_utf8(part).map_err(|_| Error::InvalidToken)?;
    Ok((s.chars().next().ok_or(Error::InvalidToken)?, n))
}

impl<'a> Tokenizer<'a> {
    pub fn new(gguf: &Gguf<'a>) -> Result<Self, Error> {
        let tokens = gguf
            .meta
            .tokens
            .ok_or(Error::MissingKey("tokenizer.ggml.tokens"))?;
        Ok(Self {
            tokens,
            merges: gguf.meta.merges,
            scores: gguf.meta.scores,
            bos: gguf.meta.bos_id,
            eos: gguf.meta.eos_id,
        })
    }

    pub fn vocab_size(&self) -> usize {
        self.tokens.count
    }

    pub fn bos(&self) -> Option<usize> {
        self.bos
    }

    pub fn eos(&self) -> Option<usize> {
        self.eos
    }

    pub fn token(&self, id: usize) -> Result<&'a [u8], Error> {
        if id >= self.tokens.count {
            return Err(Error::InvalidToken);
        }
        match iter(self.tokens).nth(id) {
            Some(Ok(Value::String(s))) => Ok(s),
            _ => Err(Error::InvalidToken),
        }
    }

    /// Merge priority, higher is better. GGUF merge arrays are rank ordered
    /// (lower index merges first) when no `.scores` array is present.
    fn score(&self, merge_index: usize) -> f32 {
        let Some(scores) = self.scores else {
            return -(merge_index as f32);
        };
        if scores.elem != TYPE_F32 {
            return merge_index as f32;
        }
        let off = merge_index * 4;
        let Some(bytes) = scores.payload.get(off..off + 4) else {
            return merge_index as f32;
        };
        let bits = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        f32::from_bits(bits)
    }

    fn byte_token(&self, byte: u8) -> Result<Option<usize>, Error> {
        let mut hex = [0u8; 6];
        hex.copy_from_slice(b"<0x00>");
        const DIGITS: &[u8; 16] = b"0123456789ABCDEF";
        hex[3] = DIGITS[(byte >> 4) as usize];
        hex[4] = DIGITS[(byte & 0x0f) as usize];
        if let Some(id) = self.token_id(&hex)? {
            return Ok(Some(id));
        }
        // Qwen2/other gpt2-style exports have no `<0xNN>` tokens: their byte
        // alphabet uses printable stand-ins such as U+0120 for a space.
        let mut buf = [0u8; 4];
        let mapped = gpt2_char(byte).encode_utf8(&mut buf);
        self.token_id(mapped.as_bytes())
    }

    /// Single linear pass: `token(id)` is O(id), so a `for id in 0..count`
    /// loop around it is O(vocab²) and far too slow for a 152k-token vocab.
    fn token_id(&self, want: &[u8]) -> Result<Option<usize>, Error> {
        for (id, value) in iter(self.tokens).enumerate() {
            if let Value::String(s) = value? {
                if s == want {
                    return Ok(Some(id));
                }
            }
        }
        Ok(None)
    }

    /// Find the highest-scoring adjacent merge. Returns `(index, left, right, id, score)`.
    fn best_merge(&self, ids: &[u32]) -> Result<Option<(usize, usize, usize, usize, f32)>, Error> {
        let Some(merges) = self.merges else {
            return Ok(None);
        };
        let mut best: Option<(usize, usize, usize, usize, f32)> = None;
        for pair in 0..ids.len().saturating_sub(1) {
            let left = self.token(ids[pair] as usize)?;
            let right = self.token(ids[pair + 1] as usize)?;
            for (mi, value) in iter(merges).enumerate() {
                let Value::String(rule) = value? else {
                    return Err(Error::InvalidConfig("merge rule is not a string"));
                };
                let Some(space) = rule.iter().position(|&b| b == b' ') else {
                    continue;
                };
                if &rule[..space] != left || &rule[space + 1..] != right {
                    continue;
                }
                // A GGUF merge rule is `"left right"`; the merged token is the
                // concatenation without the separator. Build it on the stack.
                let mut joined = [0u8; 128];
                let len = left.len() + right.len();
                if len > joined.len() {
                    continue;
                }
                joined[..left.len()].copy_from_slice(left);
                joined[left.len()..len].copy_from_slice(right);
                let Some(id) = self.token_id(&joined[..len])? else {
                    continue;
                };
                let score = self.score(mi);
                let better = match best {
                    None => true,
                    Some((_, _, _, _, bs)) => score > bs,
                };
                if better {
                    best = Some((pair, ids[pair] as usize, ids[pair + 1] as usize, id, score));
                }
            }
        }
        Ok(best)
    }

    /// Byte-level BPE encode into `out`; returns the token count written.
    pub fn encode(&self, text: &[u8], out: &mut [u32]) -> Result<usize, Error> {
        if out.len() < text.len() {
            return Err(Error::BufferTooSmall);
        }
        for (i, &b) in text.iter().enumerate() {
            let id = self.byte_token(b)?.ok_or(Error::InvalidToken)?;
            out[i] = id as u32;
        }
        let mut len = text.len();
        while len > 1 {
            let Some((at, _left, _right, merged, _)) = self.best_merge(&out[..len])? else {
                break;
            };
            out[at] = merged as u32;
            out.copy_within(at + 2..len, at + 1);
            len -= 1;
        }
        Ok(len)
    }

    /// Decode ids into `out`, expanding every `<0xXX>` byte group and skipping
    /// special `<|...|>` control tokens. Returns bytes written.
    pub fn decode(&self, ids: &[u32], out: &mut [u8]) -> Result<usize, Error> {
        let mut n = 0usize;
        for &id in ids {
            let tok = self.token(id as usize)?;
            if tok.starts_with(b"<|") {
                continue;
            }
            let mut i = 0usize;
            while i < tok.len() {
                if tok.len() - i >= 6 && &tok[i..i + 3] == b"<0x" && tok[i + 5] == b'>' {
                    let hi = hex_val(tok[i + 3])?;
                    let lo = hex_val(tok[i + 4])?;
                    if n >= out.len() {
                        return Err(Error::BufferTooSmall);
                    }
                    out[n] = (hi << 4) | lo;
                    n += 1;
                    i += 6;
                } else {
                    let (ch, used) = next_char(&tok[i..])?;
                    if let Some(b) = gpt2_byte(ch) {
                        if n >= out.len() {
                            return Err(Error::BufferTooSmall);
                        }
                        out[n] = b;
                        n += 1;
                    } else {
                        // Real UTF-8 token text (CJK, symbols): keep its bytes.
                        if n + used > out.len() {
                            return Err(Error::BufferTooSmall);
                        }
                        out[n..n + used].copy_from_slice(&tok[i..i + used]);
                        n += used;
                    }
                    i += used;
                }
            }
        }
        Ok(n)
    }
}

fn hex_val(b: u8) -> Result<u8, Error> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(Error::InvalidToken),
    }
}
