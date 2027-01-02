//! One CPU-only, single-turn Qwen2.5 worker. No tools, persistence, retrieval
//! or prior history. The caller verifies the model digest before launching.
use aios_gguf::gguf::{Arch, ArrayIter, Gguf, Value};
use aios_gguf::kv::KvCache;
use aios_gguf::model::{argmax, build_rope, forward, rope_table_floats, ScratchLayout};
use aios_gguf::quant::CpuCaps;
use aios_gguf::{Error, Tokenizer};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};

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


pub struct Model<'a> {
    file: Gguf<'a>,
    ids: HashMap<&'a [u8], u32>,
    joins: HashMap<(u32, u32), (usize, u32)>,
}
impl<'a> Model<'a> {
    pub fn load(bytes: &'a [u8]) -> Result<Self, Error> {
        let file = Gguf::parse(bytes)?;
        let cfg = file.config()?;
        cfg.validate()?;
        if cfg.arch != Arch::Qwen2 || cfg.dim != 896 || cfg.layers != 24
            || cfg.heads != 14 || cfg.kv_heads != 2 || cfg.hidden_dim != 4864
            || !(151_000..=152_000).contains(&cfg.vocab_size) || cfg.context_len < 320
        {
            return Err(Error::InvalidConfig("expected Qwen2.5 0.5B"));
        }
        let mut ids = HashMap::new();
        let tokens = file.meta.tokens.ok_or(Error::MissingKey("tokens"))?;
        for (i, value) in ArrayIter::from_view(tokens).enumerate() {
            let Value::String(key) = value? else { return Err(Error::InvalidToken) };
            ids.entry(key).or_insert(i as u32);
        }
        // Cache rank lookups on the host. Input is bounded printable ASCII,
        // with explicit ChatML ids so typed text cannot inject control tokens.
        let mut joins = HashMap::new();
        let merges = file.meta.merges.ok_or(Error::MissingKey("merges"))?;
        for (rank, value) in ArrayIter::from_view(merges).enumerate() {
            let Value::String(pair) = value? else { return Err(Error::InvalidToken) };
            let p = pair.iter().position(|&b| b == b' ').ok_or(Error::InvalidToken)?;
            let (l, r) = (&pair[..p], &pair[p+1..]);
            if let (Some(&a), Some(&b), Some(&ab)) =
                (ids.get(l), ids.get(r), ids.get([l,r].concat().as_slice()))
            {
                if ab < 151643 {
                    joins.entry((a,b)).or_insert((rank,ab));
                }
            }
        }
        let model = Self { file, ids, joins };
        if model.joins.len() < 140_000 || model.id(b"<|im_start|>")? != 151644
            || model.id(b"<|im_end|>")? != 151645 { return Err(Error::InvalidToken); }
        Ok(model)
    }
    fn id(&self, key: &[u8]) -> Result<u32, Error> {
        self.ids.get(key).copied().ok_or(Error::InvalidToken)
    }
    fn encode(&self, bytes: &[u8], out: &mut Vec<u32>) -> Result<(), Error> {
        let offset = out.len();
        for &ch in bytes {
            let id = match ch {
                b' ' => self.id("Ġ".as_bytes())?,
                b'\n' => self.id("Ċ".as_bytes())?,
                b'!'..=b'~' => self.id(&[ch])?,
                _ => return Err(Error::InvalidToken),
            };
            out.push(id);
        }
        loop {
            let best = out[offset..].windows(2).enumerate().filter_map(|(at, w)| {
                self.joins.get(&(w[0], w[1])).map(|&(rank, next)| (rank, at, next))
            }).min();
            let Some((_, at, next)) = best else { return Ok(()) };
            out[offset + at] = next;
            out.remove(offset + at + 1);
        }
    }
    fn prompt(&self, question: &str) -> Result<Vec<u32>, Error> {
        if question.trim().is_empty() || question.len() > 192
            || !question.bytes().all(|b| (32..127).contains(&b)) {
            return Err(Error::InvalidToken);
        }
        let start = self.id(b"<|im_start|>")?;
        let end = self.id(b"<|im_end|>")?;
        let mut ids = vec![start];
        self.encode(b"system\nAnswer briefly in English.", &mut ids)?;
        ids.push(end);
        self.encode(b"\n", &mut ids)?;
        ids.push(start);
        self.encode(b"user\n", &mut ids)?;
        self.encode(question.as_bytes(), &mut ids)?;
        ids.push(end);
        self.encode(b"\n", &mut ids)?;
        ids.push(start);
        self.encode(b"assistant\n", &mut ids)?;
        Ok(ids)
    }
    pub fn answer(&self, question: &str, id: u64, active: &AtomicU64)
        -> Result<Option<(String,usize,usize)>, Error> {
        let gguf = &self.file;
        let cfg = gguf.config()?;
        let tok = Tokenizer::new(gguf)?;
        let caps = detected_caps();
        let prompt_ids = self.prompt(question)?;
        let steps = 48;
        let prompt_len = prompt_ids.len();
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
            .ok_or(Error::CountOverflow)?;
        let mut pk = vec![0f32; kv_floats];
        let mut pv = vec![0f32; kv_floats];
        let mut dk = vec![0f32; kv_floats];
        let mut dv = vec![0f32; kv_floats];
        let mut ek = vec![0f32; kv_floats];
        let mut ev = vec![0f32; kv_floats];
        let mut kv = KvCache::new(
            &cfg, &mut pk, &mut pv, &mut dk, &mut dv, &mut ek, &mut ev, seq_len, seq_len, seq_len,
        )?;
        let mut tokens = Vec::with_capacity(steps);
        for pos in 0..seq_len-1 {
            if active.load(Ordering::Acquire) != id { return Ok(None); }
            let token = if pos < prompt_len { prompt_ids[pos] } else { tokens[pos-prompt_len] };
            forward(gguf, &cfg, token as usize, pos, &mut kv, &mut scratch, &rope, caps)?;
            if pos+1 >= prompt_len {
                let next = argmax(scratch.logits)?;
                if next >= 151643 || Some(next) == tok.eos() { break; }
                tokens.push(next as u32);
            }
        }
        let mut bytes = [0u8; 8192];
        let n = tok.decode(&tokens, &mut bytes)?;
        let clean: String = String::from_utf8_lossy(&bytes[..n]).chars().map(|c| {
            if c.is_ascii_graphic() { c } else if c.is_whitespace() { ' ' } else { '?' }
        }).collect();
        let mut line = clean.split_whitespace().collect::<Vec<_>>().join(" ");
        if line.is_empty() { return Err(Error::InvalidToken); }
        if line.len() > 768 { line.truncate(765); line.push_str("..."); }
        Ok(Some((line, prompt_len, tokens.len())))
    }
}
