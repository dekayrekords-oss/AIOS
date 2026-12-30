//! Continuous-batching policy for `m2_llm_worker par`.
//!
//! The tensor work lives in [`crate::model`]; this module only decides which
//! sequence moves next and how much of its prompt to forward. Keeping it free
//! of model state lets the host test the fairness rules directly.
//!
//! A pass is: admit every request that fits, then give each busy slot one unit
//! round-robin. A unit is [`PREFILL_CHUNK`] prompt tokens while prefilling and
//! one decoded token afterwards, so a long prompt cannot starve a sequence that
//! is already decoding.

/// Hard ceiling on the slots this policy can track. The live limit is computed
/// from the arena by [`max_active`]; this only sizes the fixed bookkeeping.
pub const MAX_SLOTS: usize = 16;
/// Prompt tokens forwarded by one prefill unit.
pub const PREFILL_CHUNK: usize = 4;

/// Floats one sequence's three-zone KV needs: two pinned tokens, two delta
/// tokens, and the rest of the context as the ephemeral zone. K and V are both
/// stored, hence the leading two.
pub const fn per_seq_kv_floats(layers: usize, kv_dim: usize, seq_len: usize) -> usize {
    2usize
        .saturating_mul(4usize.saturating_add(seq_len))
        .saturating_mul(layers)
        .saturating_mul(kv_dim)
}

/// Bytes one sequence's KV occupies, matching [`per_seq_kv_floats`].
pub const fn per_seq_kv_bytes(layers: usize, kv_dim: usize, seq_len: usize) -> usize {
    per_seq_kv_floats(layers, kv_dim, seq_len).saturating_mul(core::mem::size_of::<f32>())
}

/// How many sequences an arena can hold. This is the single admission limit:
/// one sequence's KV is reserved whole, so a request is only admitted when its
/// full context fits. An empty or absurd arena still admits one sequence, and
/// the fixed bookkeeping caps the answer at [`MAX_SLOTS`].
pub const fn max_active(arena_bytes: usize, per_seq_bytes: usize) -> usize {
    if per_seq_bytes == 0 {
        return 1;
    }
    let slots = arena_bytes / per_seq_bytes;
    if slots == 0 {
        1
    } else if slots > MAX_SLOTS {
        MAX_SLOTS
    } else {
        slots
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Step {
    /// Forward this many prompt tokens from the sequence's current position.
    Prefill { count: usize },
    /// Sample one token from the logits of the previous forward.
    Decode,
}

/// Why a sequence stops after a sampled token.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Stop {
    /// There is room to forward the sampled token and budget remains.
    Continue,
    /// The generation budget is spent.
    Budget,
    /// The KV has no position left for the sampled token. One token is still
    /// sampled from the final forward's logits; the sequence then ends instead
    /// of resampling those logits until the budget runs out.
    ContextFull,
}

/// The one stop rule shared by the batch engine and the sequential paths.
pub const fn stop_after(pos: usize, seq_len: usize, tokens: u32, max_tokens: u32) -> Stop {
    if pos >= seq_len {
        Stop::ContextFull
    } else if tokens >= max_tokens {
        Stop::Budget
    } else {
        Stop::Continue
    }
}

/// Numbers the text chunks a sequence publishes.
///
/// A token that decodes to no bytes (a `<|...|>` control token, which the
/// tokenizer skips) publishes nothing. Numbering by token position would then
/// skip an index, and a receiver that appends only contiguous chunks would
/// reject every later chunk and lose the tail of the reply while still seeing
/// the final DONE. The index therefore counts chunks actually published.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ChunkStream {
    emitted: usize,
    published: u32,
}

impl ChunkStream {
    pub const fn new() -> Self {
        Self {
            emitted: 0,
            published: 0,
        }
    }

    /// Clear the counters for a newly admitted sequence.
    pub fn reset(&mut self) {
        *self = Self::new();
    }

    /// `text` is the whole decoded output so far. When it grew since the last
    /// chunk, returns the chunk's index (0, 1, 2, ... with no gaps) and only
    /// the new bytes.
    pub fn next<'t>(&mut self, text: &'t [u8]) -> Option<(u32, &'t [u8])> {
        if text.len() <= self.emitted {
            return None;
        }
        let index = self.published;
        let start = self.emitted;
        self.emitted = text.len();
        self.published = self.published.saturating_add(1);
        Some((index, &text[start..]))
    }

    /// Chunks published so far; also the next index while no chunk is pending.
    pub fn published(&self) -> u32 {
        self.published
    }

    /// Bytes already published.
    pub fn emitted(&self) -> usize {
        self.emitted
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct Slot {
    busy: bool,
    prompt_len: usize,
    prefilled: usize,
    max_tokens: u32,
    tokens: u32,
}

/// Round-robin admission and stepping. No allocation, fixed slots; the number
/// that may be busy at once comes from the arena.
#[derive(Clone, Debug)]
pub struct Batch {
    slots: [Slot; MAX_SLOTS],
    cursor: usize,
    active: usize,
    max_active: usize,
    max_active_seen: usize,
    admitted: u64,
}

impl Default for Batch {
    fn default() -> Self {
        Self::with_max_active(1)
    }
}

impl Batch {
    /// A batch whose admission limit is [`max_active`] for this arena.
    pub fn for_arena(arena_bytes: usize, per_seq_bytes: usize) -> Self {
        Self::with_max_active(max_active(arena_bytes, per_seq_bytes))
    }

    /// A batch with an explicit admission limit, clamped to at least one and
    /// at most [`MAX_SLOTS`].
    pub fn with_max_active(max_active: usize) -> Self {
        let max_active = max_active.clamp(1, MAX_SLOTS);
        Self {
            slots: [Slot::default(); MAX_SLOTS],
            cursor: 0,
            active: 0,
            max_active,
            max_active_seen: 0,
            admitted: 0,
        }
    }

    /// The computed admission limit.
    pub fn capacity(&self) -> usize {
        self.max_active
    }

    pub fn free_slots(&self) -> usize {
        self.max_active - self.active
    }

    pub fn active(&self) -> usize {
        self.active
    }

    /// Largest number of slots busy at the same time since the batch started.
    pub fn max_active_seen(&self) -> usize {
        self.max_active_seen
    }

    /// Requests admitted so far, including completed ones.
    pub fn admitted(&self) -> u64 {
        self.admitted
    }

    /// Whether `slot` currently holds a sequence.
    pub fn is_active(&self, slot: usize) -> bool {
        self.slots.get(slot).is_some_and(|s| s.busy)
    }

    /// Admit one prompt into the lowest free slot. `prompt_len` must be
    /// nonzero; the caller has already refused an over-long prompt. `None`
    /// means every slot the arena supports is busy, so the request must stay
    /// queued in the ring — it is never refused.
    pub fn admit(&mut self, prompt_len: usize, max_tokens: u32) -> Option<usize> {
        if prompt_len == 0 || max_tokens == 0 || self.active >= self.max_active {
            return None;
        }
        let slot = self
            .slots
            .iter()
            .take(self.max_active)
            .position(|s| !s.busy)?;
        self.slots[slot] = Slot {
            busy: true,
            prompt_len,
            prefilled: 0,
            max_tokens,
            tokens: 0,
        };
        self.active += 1;
        self.max_active_seen = self.max_active_seen.max(self.active);
        self.admitted = self.admitted.saturating_add(1);
        Some(slot)
    }

    /// Next unit of work, round-robin. Returns `None` when every slot is idle.
    pub fn step(&mut self) -> Option<(usize, Step)> {
        for offset in 0..self.max_active {
            let index = (self.cursor + offset) % self.max_active;
            let slot = &mut self.slots[index];
            if !slot.busy {
                continue;
            }
            self.cursor = (index + 1) % self.max_active;
            if slot.prefilled < slot.prompt_len {
                let count = (slot.prompt_len - slot.prefilled).min(PREFILL_CHUNK);
                slot.prefilled += count;
                return Some((index, Step::Prefill { count }));
            }
            return Some((index, Step::Decode));
        }
        None
    }

    /// Record one sampled token for `slot`.
    pub fn note_decoded(&mut self, slot: usize) {
        if let Some(s) = self.slots.get_mut(slot).filter(|s| s.busy) {
            s.tokens = s.tokens.saturating_add(1);
        }
    }

    /// Whether the slot has produced its whole generation budget.
    pub fn exhausted(&self, slot: usize) -> bool {
        self.slots
            .get(slot)
            .is_some_and(|s| s.tokens >= s.max_tokens)
    }

    /// Tokens sampled for `slot`.
    pub fn tokens(&self, slot: usize) -> u32 {
        self.slots.get(slot).map_or(0, |s| s.tokens)
    }

    /// Free the slot for a later request.
    pub fn complete(&mut self, slot: usize) {
        if let Some(s) = self.slots.get_mut(slot) {
            if s.busy {
                *s = Slot::default();
                self.active -= 1;
            }
        }
    }

    /// Cancel every running sequence, as when the panel closes or the glue
    /// stops the worker. The policy forgets them in one place, so no slot can
    /// stay busy after the transport has gone.
    pub fn cancel_all(&mut self) {
        for slot in self.slots.iter_mut() {
            *slot = Slot::default();
        }
        self.active = 0;
        self.cursor = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn four_requests_run_and_the_fifth_waits() {
        let mut batch = Batch::with_max_active(4);
        for _ in 0..4 {
            assert!(batch.admit(2, 4).is_some());
        }
        assert_eq!(batch.active(), 4);
        assert_eq!(batch.max_active_seen(), 4);
        assert_eq!(batch.admit(2, 4), None);

        // Finish one; the waiting request can now join.
        batch.complete(1);
        assert_eq!(batch.free_slots(), 1);
        assert!(batch.admit(2, 4).is_some());
        assert_eq!(batch.admitted(), 5);
        assert_eq!(batch.max_active_seen(), 4);
    }

    #[test]
    fn steps_round_robin_across_active_slots() {
        let mut batch = Batch::with_max_active(4);
        for _ in 0..4 {
            batch.admit(1, 4);
        }
        // The one-token prompt is forwarded first, once per slot in order.
        let mut prefills = [0usize; 4];
        for i in 0..4 {
            let (slot, step) = batch.step().expect("a busy slot");
            assert_eq!(step, Step::Prefill { count: 1 });
            prefills[i] = slot;
        }
        assert_eq!(prefills, [0, 1, 2, 3]);

        let mut seen = [0usize; 4];
        for _ in 0..4 * 3 {
            let (slot, step) = batch.step().expect("a busy slot");
            assert_eq!(step, Step::Decode);
            seen[slot] += 1;
            batch.note_decoded(slot);
        }
        assert_eq!(seen, [3, 3, 3, 3]);

        let mut ordered = [0usize; 4];
        for i in 0..4 {
            ordered[i] = batch.step().expect("a busy slot").0;
        }
        assert_eq!(ordered, [0, 1, 2, 3]);
    }

    #[test]
    fn prefill_is_chunked_then_decodes() {
        let mut batch = Batch::with_max_active(1);
        let slot = batch.admit(10, 2).expect("free slot");
        assert_eq!(
            batch.step(),
            Some((
                slot,
                Step::Prefill {
                    count: PREFILL_CHUNK
                }
            ))
        );
        assert_eq!(
            batch.step(),
            Some((
                slot,
                Step::Prefill {
                    count: PREFILL_CHUNK
                }
            ))
        );
        assert_eq!(batch.step(), Some((slot, Step::Prefill { count: 2 })));
        assert_eq!(batch.step(), Some((slot, Step::Decode)));
    }

    #[test]
    fn a_long_prefill_does_not_starve_a_decoder() {
        let mut batch = Batch::with_max_active(2);
        let long = batch.admit(64, 4).expect("free slot");
        let short = batch.admit(1, 4).expect("free slot");
        // First pass: the long slot takes one prefill chunk and yields; the
        // short prompt finishes its prefill in one unit.
        assert_eq!(
            batch.step(),
            Some((
                long,
                Step::Prefill {
                    count: PREFILL_CHUNK
                }
            ))
        );
        assert_eq!(batch.step(), Some((short, Step::Prefill { count: 1 })));
        // The short slot keeps decoding while the long prefill continues.
        for _ in 0..4 {
            assert_eq!(
                batch.step(),
                Some((
                    long,
                    Step::Prefill {
                        count: PREFILL_CHUNK
                    }
                ))
            );
            assert_eq!(batch.step(), Some((short, Step::Decode)));
            batch.note_decoded(short);
        }
        assert_eq!(batch.tokens(short), 4);
    }

    #[test]
    fn tokens_and_budget_are_per_slot() {
        let mut batch = Batch::with_max_active(2);
        let slot = batch.admit(1, 2).expect("free slot");
        assert!(!batch.exhausted(slot));
        batch.note_decoded(slot);
        assert_eq!(batch.tokens(slot), 1);
        batch.note_decoded(slot);
        assert!(batch.exhausted(slot));
        assert_eq!(batch.tokens(slot), 2);
        assert_eq!(batch.tokens(slot + 1), 0);
    }

    #[test]
    fn zero_length_prompts_are_not_admitted() {
        let mut batch = Batch::with_max_active(4);
        assert_eq!(batch.admit(0, 4), None);
        assert_eq!(batch.admit(1, 0), None);
        assert_eq!(batch.active(), 0);
        assert_eq!(batch.step(), None);
    }

    #[test]
    fn the_arena_sets_the_active_limit() {
        // The fixture: 1024 f32 (4096 B) and 80 f32 (320 B) per sequence.
        assert_eq!(per_seq_kv_floats(1, 2, 16), 80);
        assert_eq!(per_seq_kv_bytes(1, 2, 16), 320);
        assert_eq!(max_active(1024 * 4, per_seq_kv_bytes(1, 2, 16)), 12);
        assert_eq!(Batch::for_arena(1024 * 4, 320).capacity(), 12);

        // A small arena still admits one sequence, never zero.
        assert_eq!(max_active(320, 320), 1);
        assert_eq!(max_active(0, 320), 1);
        assert_eq!(max_active(1_000, 0), 1);
        // Huge arenas stop at the fixed bookkeeping, not at a 4-slot constant.
        assert_eq!(max_active(usize::MAX, 1), MAX_SLOTS);
    }

    #[test]
    fn cancelling_frees_every_slot_and_its_sequence() {
        let mut batch = Batch::for_arena(1024 * 4, 320);
        for _ in 0..5 {
            assert!(batch.admit(2, 4).is_some());
        }
        assert_eq!(batch.active(), 5);
        assert_eq!(batch.max_active_seen(), 5);

        batch.cancel_all();
        assert_eq!(batch.active(), 0);
        assert_eq!(batch.free_slots(), batch.capacity());
        assert_eq!(batch.step(), None);
        for slot in 0..batch.capacity() {
            assert!(!batch.is_active(slot));
            assert_eq!(batch.tokens(slot), 0);
        }

        // The freed slots are reusable; cancellation is not a leak.
        assert_eq!(batch.admit(2, 4), Some(0));
        assert_eq!(batch.active(), 1);
    }

    #[test]
    fn chunks_are_numbered_by_published_text_not_by_token_position() {
        // One token in the middle decodes to no bytes, like a `<|...|>`
        // control token. It must not consume a chunk index: the panel expects
        // 0, 1, 2, ... and would reject a stream that skipped a number.
        let mut stream = ChunkStream::new();
        let mut text = [0u8; 8];
        let mut len = 0usize;

        text[len] = b'a';
        len += 1;
        assert_eq!(stream.next(&text[..len]), Some((0, &b"a"[..])));

        // Empty-decoding token: the prefix did not grow, so nothing publishes.
        assert_eq!(stream.next(&text[..len]), None);
        assert_eq!(stream.published(), 1);

        text[len] = b'b';
        len += 1;
        assert_eq!(stream.next(&text[..len]), Some((1, &b"b"[..])));

        text[len] = b'c';
        len += 1;
        assert_eq!(stream.next(&text[..len]), Some((2, &b"c"[..])));
        // A repeat of the same prefix is not a chunk either.
        assert_eq!(stream.next(&text[..len]), None);
        assert_eq!(stream.published(), 3);
        assert_eq!(stream.emitted(), 3);

        // A fresh sequence starts at zero again.
        stream.reset();
        assert_eq!(stream.next(b"z"), Some((0, &b"z"[..])));
    }

    #[test]
    fn a_full_context_gets_one_last_token_then_stops() {
        // Room left, budget left.
        assert_eq!(stop_after(15, 16, 1, 4), Stop::Continue);
        // The prompt filled every slot: the final forward's logits still yield
        // one token, then the sequence must stop instead of resampling them.
        assert_eq!(stop_after(16, 16, 1, 4), Stop::ContextFull);
        // A spent budget stops even with context left.
        assert_eq!(stop_after(4, 16, 4, 4), Stop::Budget);
        // Context exhaustion wins when both are true.
        assert_eq!(stop_after(16, 16, 4, 4), Stop::ContextFull);
    }
}
