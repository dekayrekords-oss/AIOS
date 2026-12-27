//! DESKTOP-7 — the assistant window's chat panel.
//!
//! This module is the **panel**, not the transport: a transcript of messages,
//! an input line, and per-request streaming state, rendered into an
//! `aios_text_render::Surface` that the window manager hands out. It is pure —
//! no device, no `crate::` item, no global — so `xtask` host-tests the exact
//! file through `#[path]`, exactly like `desktop/wm.rs`.
//!
//! ## Why events and not rings
//!
//! The LLM request/response rings (`agent/llm/request`, `agent/llm/response`,
//! `aios_bus::m2::{LlmRequest, LlmResponse}`) are **user-space**: `sdk/bus`
//! builds them on the SHM/WAIT/WAKE syscalls and the kernel does not link
//! `aios-bus`. So the panel consumes [`LlmEvent`]s and lets whoever owns the
//! rings — a bridge process, or a future user-space assistant drawing through
//! window-manager syscalls — feed it. The event shape mirrors the ring record
//! field for field (`req_id`, `chunk_index`, `status`, `text`), so adapting
//! `LlmResponse` is a field copy.
//!
//! ## Concurrency, per the LLM parallelism rule
//!
//! "The model never makes work wait on other work": a message is submitted the
//! moment it is typed, gets its own `req_id`, and its tokens are appended as
//! they arrive. Requests are **independent** — chunks for different `req_id`s
//! may interleave arbitrarily, and the panel routes each one by id. Nothing is
//! queued behind anything else, and a reply that never comes simply stays
//! pending.
//!
//! ## Damage
//!
//! [`Assistant::render`] draws only the rows whose cells changed since the last
//! render and returns those row numbers, so the caller marks exactly that much
//! damage. A full redraw is reported as [`RenderDamage::full`].

use alloc::string::String;
use alloc::vec::Vec;

use aios_text_render::{draw_cell, glyph_or_fallback, Cell, Surface, GLYPH_H, GLYPH_W};

#[path = "local_composer.rs"]
mod local_composer;
pub(super) use local_composer::Edit;
#[path = "local_paint.rs"]
mod local_paint;

#[path = "assistant_wrap.rs"]
mod wrapping;
pub use wrapping::visit_wrapped_lines;

#[path = "assistant_admission.rs"]
pub mod admission;
use admission::{HeapReserve, Reserve};

/// Allocation refusals are static so reporting them never needs more memory.
pub const SUBMIT_REFUSED: &str = "err> prompt memory refused";
#[cfg(test)]
pub const RESIZE_REFUSED: &str = "err> resize memory refused";
pub const QUEUE_REFUSED: &str = "err> prompt queue memory refused";
pub const KEYS_DROPPED: &str = "err> assistant keys dropped";

/// Bytes of transcript text kept. The oldest messages are evicted once the
/// text they hold exceeds this, so a long session keeps far more than a
/// message count ever allowed — and the cost is bounded by a number that can
/// be budgeted in the kernel heap, which a count cannot.
///
/// One message is at most [`MAX_MESSAGE_BYTES`] (1024) of text plus its
/// bookkeeping, so 64 KiB holds at least 64 messages however short they are,
/// and a few hundred short exchanges in practice.
pub const MAX_TRANSCRIPT_BYTES: usize = 64 * 1024;

/// Bytes kept per message. A longer reply is cut and flagged truncated rather
/// than growing without bound.
pub const MAX_MESSAGE_BYTES: usize = 1024;

/// Longest prompt the input line accepts.
pub const MAX_INPUT_BYTES: usize = 192;

/// Rows [`Assistant::render`] can report as changed at once. Past this it
/// reports a full redraw instead.
pub const MAX_DAMAGE_ROWS: usize = 16;

/// Who wrote a message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// The person typing.
    User,
    /// The model.
    Assistant,
    /// A refusal or transport failure, shown in place of a reply.
    Error,
}

/// One transcript entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Message {
    /// The request this belongs to. A user message and its reply share one.
    pub req_id: u64,
    /// Who wrote it.
    pub role: Role,
    /// The text, at most `MAX_MESSAGE_BYTES`.
    pub text: String,
    /// Whether a reply is still streaming into this message.
    pub streaming: bool,
    /// Whether `text` was cut at `MAX_MESSAGE_BYTES`.
    pub truncated: bool,
    /// Chunks appended so far, and the next `chunk_index` expected.
    pub next_chunk: u32,
}

/// One thing that came back from the model, mirroring the ring record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LlmEvent<'a> {
    /// A streamed chunk of text for `req_id`.
    Chunk {
        /// Which request.
        req_id: u64,
        /// The chunk's position in that request's stream.
        chunk_index: u32,
        /// The text of this chunk.
        text: &'a str,
    },
    /// The reply is complete.
    Done {
        /// Which request.
        req_id: u64,
        /// Tokens the worker reports having generated.
        tokens: u32,
    },
    /// The request failed.
    Error {
        /// Which request.
        req_id: u64,
        /// Why, in a form that can be shown.
        reason: &'a str,
    },
    /// The request was abandoned.
    Aborted {
        /// Which request.
        req_id: u64,
    },
}

/// Which rows a render changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RenderDamage {
    /// Changed row numbers, ascending.
    pub rows: [u16; MAX_DAMAGE_ROWS],
    /// How many entries of `rows` are meaningful.
    pub count: usize,
    /// Whether everything was redrawn (first render, resize, or too many rows).
    pub full: bool,
}

impl RenderDamage {
    /// Nothing changed.
    pub const NONE: RenderDamage = RenderDamage {
        rows: [0; MAX_DAMAGE_ROWS],
        count: 0,
        full: false,
    };

    /// The changed rows.
    pub fn rows(&self) -> &[u16] {
        &self.rows[..self.count.min(MAX_DAMAGE_ROWS)]
    }

    /// Whether there is nothing to repaint.
    pub const fn is_empty(&self) -> bool {
        !self.full && self.count == 0
    }
}

/// The startup barrier only proves a reply from the text bridge. No model
/// identity, resident weights or OS identity is carried in that exchange.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LocalContact {
    Checking,
    Answered,
    NoReply,
}

impl LocalContact {
    pub(super) fn observe(answered: bool, opened: Option<u64>, now: u64) -> Self {
        if answered {
            Self::Answered
        } else if opened.is_some_and(|start| now.saturating_sub(start) >= 12_000_000_000) {
            Self::NoReply
        } else {
            Self::Checking
        }
    }

    fn welcome(self) -> (&'static str, u8) {
        match self {
            Self::Checking => ("  Checking the local chat connection...", 11),
            Self::Answered => ("  Local service replied. Ask to test the model.", 10),
            Self::NoReply => ("  No local reply. Check the chat service.", 9),
        }
    }
}

/// The chat panel: transcript, input line, and per-request stream state.
pub struct Assistant {
    cols: usize,
    rows: usize,
    /// The grid as last rendered, so a render can report exactly what changed.
    grid: Vec<Cell>,
    /// The grid being built. Swapped with `grid` at the end of a render, so
    /// cell storage is reused. Transcript rows borrow message text without allocating.
    scratch: Vec<Cell>,
    messages: Vec<Message>,
    next_req_id: u64,
    input: String,
    /// Rows scrolled back from the bottom; 0 follows the newest text.
    scroll: usize,
    dropped_events: u32,
    reordered_chunks: u32,
    ever_rendered: bool,
    local_style: bool,
    contact: LocalContact,
    composer: local_composer::Composer,
    refusal: Option<&'static str>,
}

impl Assistant {
    /// A panel `cols` x `rows` cells. Refuses nothing: a degenerate size
    /// simply renders nothing.
    pub fn new(cols: usize, rows: usize) -> Self {
        Self::try_new(cols, rows).expect("assistant panel allocation refused")
    }

    /// Reserve both cell grids and the complete input line before publication.
    /// Overflow or a refused allocation leaves no partially constructed panel.
    pub fn try_new(cols: usize, rows: usize) -> Option<Self> {
        let cells = cols.checked_mul(rows)?;
        let mut panel = Self {
            cols,
            rows,
            grid: Vec::new(),
            scratch: Vec::new(),
            messages: Vec::new(),
            next_req_id: 1,
            input: String::new(),
            scroll: 0,
            dropped_events: 0,
            reordered_chunks: 0,
            ever_rendered: false,
            local_style: false,
            contact: LocalContact::Checking,
            composer: local_composer::Composer::new(),
            refusal: None,
        };
        panel.grid.try_reserve_exact(cells).ok()?;
        panel.scratch.try_reserve_exact(cells).ok()?;
        panel.input.try_reserve_exact(MAX_INPUT_BYTES).ok()?;
        panel.grid.resize(cells, Cell::default());
        panel.scratch.resize(cells, Cell::default());
        Some(panel)
    }

    /// Allocated input, current-grid, scratch-grid and message-slot capacities.
    /// These exclude the separately owned message strings.
    #[cfg(test)]
    pub fn storage_capacities(&self) -> [usize; 4] {
        [
            self.input.capacity(),
            self.grid.capacity(),
            self.scratch.capacity(),
            self.messages.capacity(),
        ]
    }

    /// Grid size.
    pub fn size(&self) -> (usize, usize) {
        (self.cols, self.rows)
    }

    /// Change the grid size. A refused resize retains the old panel and shows
    /// a reason; callers needing the outcome can use try_resize.
    #[cfg(test)]
    pub fn resize(&mut self, cols: usize, rows: usize) {
        let _ = self.try_resize(cols, rows);
    }

    /// Prepare both replacement grids before changing size or dropping either
    /// old grid. The next successful render after a resize is a full redraw.
    #[cfg(test)]
    pub fn try_resize(&mut self, cols: usize, rows: usize) -> Result<(), &'static str> {
        self.try_resize_with(cols, rows, &mut HeapReserve)
    }

    /// The same resize with the reservation operations supplied by the caller.
    #[cfg(test)]
    pub fn try_resize_with<R: Reserve>(
        &mut self, cols: usize, rows: usize, reserve: &mut R,
    ) -> Result<(), &'static str> {
        if (cols, rows) == (self.cols, self.rows) {
            return Ok(());
        }
        let prepared = (|| {
            let cells = cols.checked_mul(rows).ok_or(())?;
            let mut grid = Vec::new();
            let mut scratch = Vec::new();
            reserve.slots(&mut grid, cells)?;
            reserve.slots(&mut scratch, cells)?;
            grid.resize(cells, Cell::default());
            scratch.resize(cells, Cell::default());
            Ok::<_, ()>((grid, scratch))
        })();
        let (grid, scratch) = prepared.map_err(|_| {
            self.refuse(RESIZE_REFUSED);
            RESIZE_REFUSED
        })?;
        self.cols = cols;
        self.rows = rows;
        self.grid = grid;
        self.scratch = scratch;
        self.ever_rendered = false;
        self.refusal = None;
        Ok(())
    }

    /// Submit a request, or return the reserved invalid id 0 on allocation
    /// refusal. A refusal is visible and publishes no message or request id.
    pub fn submit(&mut self, prompt: &str) -> u64 {
        self.try_submit(prompt).unwrap_or(0)
    }

    /// Reserve prompt, reply and both message slots before publishing either
    /// transcript entry. Ids are never consumed by refused requests.
    pub fn try_submit(&mut self, prompt: &str) -> Result<u64, &'static str> {
        self.try_submit_with(prompt, &mut HeapReserve)
    }

    /// The same admission with actual reservation operations supplied by the caller.
    pub fn try_submit_with<R: Reserve>(
        &mut self, prompt: &str, reserve: &mut R,
    ) -> Result<u64, &'static str> {
        let prepared = (|| {
            let text = admission::copy_text(bounded_prefix(prompt, MAX_INPUT_BYTES), reserve)?;
            let mut reply = String::new();
            reserve.text(&mut reply, MAX_MESSAGE_BYTES)?;
            reserve.slots(&mut self.messages, 2)?;
            Ok::<_, ()>((text, reply))
        })();
        let (text, reply) = prepared.map_err(|_| {
            self.refuse(SUBMIT_REFUSED);
            SUBMIT_REFUSED
        })?;
        let req_id = self.next_req_id;
        self.next_req_id = self.next_req_id.saturating_add(1);
        self.push_message(Message {
            req_id,
            role: Role::User,
            text,
            streaming: false,
            truncated: prompt.len() > MAX_INPUT_BYTES,
            next_chunk: 0,
        });
        self.push_message(Message {
            req_id,
            role: Role::Assistant,
            text: reply,
            streaming: true,
            truncated: false,
            next_chunk: 0,
        });
        self.scroll = 0;
        self.refusal = None;
        Ok(req_id)
    }

    /// Show a static refusal on the separator row without allocating a message.
    pub fn refuse(&mut self, reason: &'static str) {
        self.refusal = Some(reason);
    }

    #[cfg(test)]
    pub fn refusal_reason(&self) -> Option<&'static str> {
        self.refusal
    }

    fn push_message(&mut self, message: Message) {
        self.messages.push(message);
        // Evict the oldest until the text fits the budget — but never the last
        // pair, so the message just submitted always has a reply to stream
        // into.
        while self.messages.len() > 2 && self.text_bytes() > MAX_TRANSCRIPT_BYTES {
            self.messages.remove(0);
        }
    }

    /// Bytes of text the transcript currently holds.
    pub fn text_bytes(&self) -> usize {
        self.messages.iter().map(|m| m.text.len()).sum()
    }

    fn reply_index(&self, req_id: u64) -> Option<usize> {
        self.messages
            .iter()
            .rposition(|m| m.req_id == req_id && m.role != Role::User)
    }

    fn drop_one(&mut self) {
        self.dropped_events = self.dropped_events.saturating_add(1);
    }

    /// Feed one event from the model. Returns whether it was applied: an event
    /// for an unknown or already-finished request is counted in
    /// [`dropped_events`](Assistant::dropped_events) and ignored.
    pub fn on_event(&mut self, event: LlmEvent<'_>) -> bool {
        match event {
            LlmEvent::Chunk {
                req_id,
                chunk_index,
                text,
            } => {
                let Some(idx) = self.reply_index(req_id) else {
                    self.drop_one();
                    return false;
                };
                if !self.messages[idx].streaming {
                    self.drop_one();
                    return false;
                }
                // Append only the next chunk: a gap means an earlier chunk has
                // not arrived, and a repeat is already in the transcript. The
                // transport preserves order, so this only guards a broken
                // sender; DONE still settles the reply below even if a chunk
                // was lost.
                if chunk_index != self.messages[idx].next_chunk {
                    if chunk_index < self.messages[idx].next_chunk {
                        self.drop_one();
                    } else {
                        self.reordered_chunks = self.reordered_chunks.saturating_add(1);
                    }
                    return false;
                }
                self.messages[idx].next_chunk = chunk_index.saturating_add(1);
                let mut truncated = self.messages[idx].truncated;
                append_bounded(
                    &mut self.messages[idx].text,
                    text,
                    MAX_MESSAGE_BYTES,
                    &mut truncated,
                );
                self.messages[idx].truncated = truncated;
                true
            }
            LlmEvent::Done { req_id, .. } => {
                let Some(idx) = self.reply_index(req_id) else {
                    self.drop_one();
                    return false;
                };
                if !self.messages[idx].streaming {
                    self.drop_one();
                    return false;
                }
                self.messages[idx].streaming = false;
                true
            }
            LlmEvent::Error { req_id, reason } => {
                let Some(idx) = self.reply_index(req_id) else {
                    self.drop_one();
                    return false;
                };
                if !self.messages[idx].streaming {
                    self.drop_one();
                    return false;
                }
                self.messages[idx].role = Role::Error;
                self.messages[idx].streaming = false;
                self.messages[idx].truncated = reason.len() > MAX_MESSAGE_BYTES;
                replace_failure(&mut self.messages[idx].text, reason);
                true
            }
            LlmEvent::Aborted { req_id } => {
                let Some(idx) = self.reply_index(req_id) else {
                    self.drop_one();
                    return false;
                };
                if !self.messages[idx].streaming {
                    self.drop_one();
                    return false;
                }
                self.messages[idx].role = Role::Error;
                self.messages[idx].streaming = false;
                if self.messages[idx].text.is_empty() {
                    self.messages[idx].text.push_str("(aborted)");
                }
                true
            }
        }
    }

    /// Fail one request's still-streaming reply with `reason`. Returns whether
    /// anything was failed.
    ///
    /// The per-request form for a failure the panel learns about from its own
    /// window rather than from the transport: the window drops the oldest
    /// queued prompt when its backlog is full, and that prompt's transcript
    /// entry has to stop streaming on the same pass. Nothing is counted in
    /// [`dropped_events`](Self::dropped_events), because a deliberate local
    /// drop is not a transport anomaly. `false` — and nothing changed — when
    /// the id is unknown or its reply already finished.
    pub fn fail_request(&mut self, req_id: u64, reason: &str) -> bool {
        let Some(idx) = self.reply_index(req_id) else {
            return false;
        };
        if !self.messages[idx].streaming {
            return false;
        }
        self.messages[idx].role = Role::Error;
        self.messages[idx].streaming = false;
        self.messages[idx].truncated = reason.len() > MAX_MESSAGE_BYTES;
        replace_failure(&mut self.messages[idx].text, reason);
        true
    }

    /// Only the opt-in prompt uses a caret and recall. Text stays in the
    /// input buffer that was reserved when this panel was constructed.
    pub(super) fn edit_prompt(&mut self, edit: Edit) -> bool {
        if !self.local_style { return false; }
        if self.composer.edit(&mut self.input,edit) {
            self.refusal=None;
            return true;
        }
        if matches!(edit,Edit::Insert(_)) && self.input.len()>=MAX_INPUT_BYTES {
            self.refuse("  192 character limit. Edit before sending.");
        }
        false
    }
    /// Prefixes are independent snapshots. Only a full, checked final frame
    /// settles the existing message; partial output never enters model history.
    pub(super) fn local_answer(&mut self, id:u64, text:&str, preview:bool)->bool {
        if !self.local_style || text.is_empty() || text.len()>MAX_MESSAGE_BYTES || !text.bytes().all(|b|(32..127).contains(&b)) {return false;}
        let Some(i)=self.reply_index(id) else{return false;};
        let reply=&mut self.messages[i];
        if !reply.streaming || reply.text.capacity()<text.len() {return false;}
        reply.text.clear();
        reply.text.push_str(text);
        reply.truncated=false;
        if preview {true} else { self.on_event(LlmEvent::Done {req_id:id,tokens:0}) }
    }

    /// Feed one byte from the keyboard. `Some(prompt)` means Enter was pressed
    /// and the line is ready to send; the input line is cleared and the message
    /// is already in the transcript.
    ///
    /// Printable ASCII inserts, `\n`/`\r` submits, `0x08`/`0x7F` deletes, `\t`
    /// inserts a space. Anything else is ignored.
    pub fn input_byte(&mut self, byte: u8) -> Option<String> {
        self.input_byte_with(byte, &mut HeapReserve)
    }

    /// Input admission using the same reservation operations as try_submit.
    pub fn input_byte_with<R: Reserve>(&mut self, byte: u8, reserve: &mut R) -> Option<String> {
        if self.local_style {
            match byte {
                b'\n' | b'\r' if self.input.trim().is_empty() => return None,
                b'\n' | b'\r' => {}
                0x08 | 0x7F => { self.edit_prompt(Edit::Backspace); return None; }
                b'\t' => { self.edit_prompt(Edit::Insert(b' ')); return None; }
                32..=126 => { self.edit_prompt(Edit::Insert(byte)); return None; }
                _ => return None,
            }
        }
        match byte {
            b'\n' | b'\r' => {
                if self.input.is_empty() {
                    return None;
                }
                // Keep a reserved line for the next printable byte. A refused
                // replacement leaves this line and request accounting untouched.
                let mut replacement = String::new();
                if reserve.text(&mut replacement, MAX_INPUT_BYTES).is_err() {
                    self.refuse(SUBMIT_REFUSED);
                    return None;
                }
                let prompt = core::mem::replace(&mut self.input, replacement);
                if self.try_submit_with(&prompt, reserve).is_err() {
                    self.input = prompt;
                    return None;
                }
                if self.local_style { self.composer.submitted(&prompt); }
                Some(prompt)
            }
            0x08 | 0x7F => {
                if self.input.pop().is_some() {
                    self.refusal = None;
                }
                None
            }
            b'\t' => {
                if self.input.len() < MAX_INPUT_BYTES {
                    self.input.push(' ');
                    self.refusal = None;
                }
                None
            }
            0x20..=0x7E => {
                if self.input.len() < MAX_INPUT_BYTES {
                    self.input.push(byte as char);
                    self.refusal = None;
                }
                None
            }
            _ => None,
        }
    }

    /// The text currently being typed.
    pub fn input(&self) -> &str {
        &self.input
    }

    /// The id [`submit`](Self::submit) allocated for the newest request, or
    /// `None` before the first one.
    ///
    /// [`input_byte`](Self::input_byte) submits on Enter and hands back only the
    /// prompt, so this is how the caller that has to forward that prompt to a
    /// transport learns which request the reply will come back under.
    pub fn last_req_id(&self) -> Option<u64> {
        self.messages
            .iter()
            .rev()
            .find(|m| m.role == Role::User)
            .map(|m| m.req_id)
    }

    /// Scroll the transcript by `delta` rows; positive is back in history.
    /// Clamped to the available history.
    pub fn scroll_by(&mut self, delta: i32) {
        let total = self.transcript_line_count();
        let visible = self.rows.saturating_sub(2);
        let max = total.saturating_sub(visible);
        let next = (self.scroll as i32 + delta).clamp(0, max as i32) as usize;
        self.scroll = next;
    }

    /// Rows scrolled back from the bottom.
    pub fn scroll(&self) -> usize {
        self.scroll
    }

    /// How many requests are still waiting for a reply.
    pub fn pending(&self) -> usize {
        self.messages
            .iter()
            .filter(|m| m.role == Role::Assistant && m.streaming)
            .count()
    }

    /// Messages in the transcript, oldest first.
    pub fn messages(&self) -> &[Message] {
        &self.messages
    }

    /// The reply text for `req_id`, if it is still in the transcript.
    pub fn reply_text(&self, req_id: u64) -> Option<&str> {
        self.messages
            .iter()
            .rev()
            .find(|m| m.req_id == req_id && m.role != Role::User)
            .map(|m| m.text.as_str())
    }

    /// Events ignored because their request was unknown or already finished.
    pub fn dropped_events(&self) -> u32 {
        self.dropped_events
    }

    /// Chunks that arrived out of order. The ring is ordered per request, so a
    /// non-zero count means something upstream reordered or duplicated.
    pub fn reordered_chunks(&self) -> u32 {
        self.reordered_chunks
    }

    // Leave existing console and host-preview rendering alone. In the local
    // desktop profile the wider pane has room for separate question groups.
    pub fn use_local_chat(&mut self) {
        self.local_style = true;
    }

    pub(super) fn set_contact(&mut self, state: LocalContact) {
        if self.local_style {
            self.contact = state;
        }
    }

    fn local_chat(&self) -> bool {
        self.local_style && self.cols >= 30 && self.rows >= 10
    }

    /// Visit display rows as two borrowed pieces: a role marker and body text.
    /// No temporary vector or string is needed, including for empty replies.
    fn visit_transcript_lines(&self, mut emit: impl FnMut(&str, &str)) {
        let local = self.local_chat();
        for message in &self.messages {
            if local && matches!(message.role, Role::User) {
                emit("", "");
            }
            let marker = match message.role {
                Role::User => "you> ",
                Role::Assistant => "ai> ",
                Role::Error => "err> ",
            };
            let body = message.text.as_str();
            if body.is_empty() {
                emit(marker, if message.streaming { "..." } else { "" });
                continue;
            }
            let mut first = true;
            visit_wrapped_lines(body, self.cols.saturating_sub(marker.len() + 1).max(1), |chunk| {
                emit(if first { marker } else { "    " }, chunk);
                first = false;
            });
            if message.truncated {
                emit("    ", "(truncated)");
            }
        }
    }

    fn transcript_line_count(&self) -> usize {
        let mut count = 0;
        self.visit_transcript_lines(|_, _| count += 1);
        count
    }

    /// Draw into `surface` and report which rows changed.
    ///
    /// `cell_w`/`cell_h` are the pixel size of one cell; `cols`/`rows` are the
    /// panel's grid, which must fit the surface. Only changed rows are drawn, so
    /// a token arriving costs one row of pixels, not the whole panel.
    pub fn render(
        &mut self,
        surface: &mut Surface<'_>,
        cell_w: usize,
        cell_h: usize,
    ) -> RenderDamage {
        let mut damage = RenderDamage::NONE;
        if self.cols == 0 || self.rows == 0 || cell_w == 0 || cell_h == 0 {
            return damage;
        }
        if self.cols * cell_w > surface.width() || self.rows * cell_h > surface.height() {
            return damage;
        }

        let local = self.local_chat();
        let local_metrics = local && cell_w == 13 && cell_h == 21;
        if local_metrics && (self.cols * cell_w + 32 > surface.width() || self.rows * cell_h + 24 > surface.height()) {
            return damage;
        }
        let total = self.transcript_line_count();
        let visible = self.rows.saturating_sub(2);
        let end = total.saturating_sub(self.scroll);
        let start = end.saturating_sub(visible);

        let cols = self.cols;
        let rows = self.rows;
        let mut next = core::mem::take(&mut self.scratch);
        for cell in next.iter_mut() {
            *cell = Cell::default();
        }
        let mut line_index = 0;
        self.visit_transcript_lines(|marker, body| {
            if line_index >= start && line_index < end.min(total) {
                let row = line_index - start;
                put_chars(&mut next, cols, row, marker.chars().chain(body.chars()),
                          if local { 15 } else { 7 }, 0);
                if local {
                    let accent = match marker {
                        "you> " => 14,
                        "ai> " => 10,
                        "err> " => 9,
                        _ => 7,
                    };
                    put_chars(&mut next, cols, row, marker.chars(), accent, 0);
                }
            }
            line_index += 1;
        });
        // A scroll position you can see: one cell wide down the last column of
        // the transcript area, a thumb sized to the visible fraction and
        // placed by how far back the view is scrolled. `scroll == 0` follows
        // the newest text, so the thumb sits at the bottom of the track; when
        // everything fits the thumb fills the track, which says so.
        if local && self.messages.is_empty() {
            put_chars(&mut next, cols, 1, "  Ask a question".chars(), 14, 0);
            put_chars(&mut next, cols, 3, "  Type below and press Enter.".chars(), 15, 0);
            if cols >= 51 && visible >= 18 {
                let (notice, color) = self.contact.welcome();
                for (row,text,ink) in [
                    (5,notice,color),
                    (6,"  Replies can be wrong. Check important facts.",7),
                    (9,"  Keyboard",14),
                    (11,"  Up / Down      Browse recent questions",15),
                    (12,"  Left / Right   Move the cursor",15),
                    (13,"  Ctrl + U       Clear the draft",15),
                    (14,"  Esc            Stop a reply",15),
                    (15,"  PgUp / PgDn    Scroll the conversation",15),
                    (16,"  Tab then 2     Close or reopen with a fresh chat",15),
                ] {put_chars(&mut next,cols,row,text.chars(),ink,0);}
            }
        }
        if visible > 0 && cols > 1 && (!local || total > visible) {
            let (top, height) = scroll_thumb(visible, total, self.scroll);
            for row in 0..visible {
                let inside = row >= top && row < top + height;
                next[row * cols + cols - 1] = Cell {
                    ch: ' ',
                    fg: if inside { 7 } else { 8 },
                    // A filled track, not a column of glyphs: the thumb is a
                    // bright block in a dim one.
                    bg: if inside { 7 } else { 8 },
                    bold: false,
                };
            }
        }

        // Separator and input line.
        let sep_row = rows.saturating_sub(2);
        for col in 0..cols {
            next[sep_row * cols + col] = Cell {
                ch: '-',
                fg: 8,
                bg: 0,
                bold: false,
            };
        }
        if let Some(reason) = self.refusal {
            put_chars(&mut next, cols, sep_row, reason.chars(), 9, 0);
        } else if local {
            let busy = self.pending() != 0;
            let (status, ink) = if busy {
                ("  Waiting for reply  Esc stops", 11)
            } else {
                match self.contact {
                    LocalContact::Checking => ("  Checking local link...", 11),
                    LocalContact::NoReply if cols >= 46 => ("  No reply. Reopen to start a fresh chat.", 9),
                    LocalContact::NoReply => ("  No reply. Check service.", 9),
                    LocalContact::Answered if cols >= 49 =>
                        ("  Enter sends   Up recalls   PgUp / PgDn scroll  ", 7),
                    LocalContact::Answered => ("  Enter sends  ", 7),
                }
            };
            put_chars(&mut next, cols, sep_row, status.chars(), ink, 0);
        }
        let input_row = rows.saturating_sub(1);
        let input_len = self.input().chars().count();
        let visible_input = cols.saturating_sub(3);
        let (skip, cursor) = if self.local_style {
            self.composer.viewport(self.input(),cols.saturating_sub(2))
        } else {
            let offset=input_len.saturating_sub(visible_input);
            (offset,input_len-offset)
        };
        let prefix = if skip > 0 { "< " } else { "> " };
        let input = prefix.chars().chain(self.input().chars().skip(skip));
        put_chars(&mut next, cols, input_row, input, 15, 0);
        let cursor_col = (2 + cursor).min(cols.saturating_sub(1));
        if local_metrics && self.composer.cursor() < input_len {
            next[input_row*cols+cursor_col].bg=3;
        } else if cursor_col < cols {
            next[input_row * cols + cursor_col] = Cell {
                ch: '_',
                fg: 11,
                bg: 0,
                bold: true,
            };
        }

        let full = !self.ever_rendered;
        let mut changed = [0usize; MAX_DAMAGE_ROWS];
        let mut changed_count = 0usize;
        let mut overflow = false;
        for row in 0..rows {
            let base = row * cols;
            let differs = full || next[base..base + cols] != self.grid[base..base + cols];
            if differs {
                if changed_count == MAX_DAMAGE_ROWS {
                    overflow = true;
                    break;
                }
                changed[changed_count] = row;
                changed_count += 1;
            }
        }
        // A first render, a resize, or more changed rows than the report can
        // carry all mean "repaint everything": the caller does not need rows.
        if full || overflow {
            if local_metrics { local_paint::background(surface); }
            for row in 0..rows {
                if local_metrics {
                    local_paint::row(surface,row,rows,&next[row*cols..(row+1)*cols]);
                } else {
                    for col in 0..cols {
                        let cell = next[row * cols + col];
                        draw_cell(surface, col * cell_w, row * cell_h, cell_w, cell_h, &cell);
                    }
                }
            }
            self.scratch = core::mem::replace(&mut self.grid, next);
            self.ever_rendered = true;
            damage.full = true;
            return damage;
        }
        for &row in &changed[..changed_count] {
            if local_metrics {
                local_paint::row(surface,row,rows,&next[row*cols..(row+1)*cols]);
            } else {
                for col in 0..cols {
                    let cell = next[row * cols + col];
                    draw_cell(surface, col * cell_w, row * cell_h, cell_w, cell_h, &cell);
                }
            }
            damage.rows[damage.count] = row as u16;
            damage.count += 1;
        }
        self.scratch = core::mem::replace(&mut self.grid, next);
        self.ever_rendered = true;
        damage
    }
}

/// Where the scroll thumb sits in a `visible`-row track over `total` lines when
/// the view is scrolled `scroll` rows back from the newest: `(top, height)` in
/// rows.
///
/// `scroll == 0` follows the newest text, so the thumb sits at the BOTTOM of
/// the track; scrolling all the way back puts it at the top. A transcript that
/// fits entirely gives a thumb as tall as the track, which is how the panel says
/// "nothing is hidden". Pure, so the host tests pin it without a surface.
pub fn scroll_thumb(visible: usize, total: usize, scroll: usize) -> (usize, usize) {
    if visible == 0 {
        return (0, 0);
    }
    let height = ((visible * visible) / total.max(1)).clamp(1, visible);
    let max_scroll = total.saturating_sub(visible);
    let back = scroll.min(max_scroll);
    let offset = if max_scroll == 0 {
        0
    } else {
        back * (visible - height) / max_scroll
    };
    (visible - height - offset, height)
}

fn put_chars(
    grid: &mut [Cell], cols: usize, row: usize,
    text: impl Iterator<Item = char>, fg: u8, bg: u8,
) {
    if row * cols >= grid.len() {
        return;
    }
    for (col, ch) in text.enumerate() {
        if col >= cols {
            break;
        }
        let idx = row * cols + col;
        if idx >= grid.len() {
            break;
        }
        grid[idx] = Cell {
            ch,
            fg,
            bg,
            bold: false,
        };
    }
}

fn bounded_prefix(text: &str, max: usize) -> &str {
    let mut end = text.len().min(max);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Every reply reserves MAX_MESSAGE_BYTES before admission in submit.
/// Replacing its contents, even after a partial stream, cannot allocate.
fn replace_failure(into: &mut String, reason: &str) {
    into.clear();
    into.push_str(bounded_prefix(reason, MAX_MESSAGE_BYTES));
}

/// Append `text` to `into`, stopping at `max` bytes and flagging `truncated`.
fn append_bounded(into: &mut String, text: &str, max: usize, truncated: &mut bool) {
    if text.is_empty() {
        return;
    }
    if into.len() >= max {
        *truncated = true;
        return;
    }
    let room = max - into.len();
    if text.len() <= room {
        into.push_str(text);
        return;
    }
    let mut end = room;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    into.push_str(&text[..end]);
    *truncated = true;
}

/// Hard-wrap `text` into lines of at most `width` chars, preferring a break
/// at a space.
///
/// A word longer than `width` is split across lines rather than pushed past the
/// edge, so the panel never overflows its column; a word that would cross the
/// edge is moved down whole, so "request" is never shown as "r / equest".
#[cfg(test)]
pub fn wrap_text(text: &str, width: usize) -> Vec<String> {
    // Preserve the owned convenience API; the panel uses the borrowed visitor.
    let mut out = Vec::new();
    visit_wrapped_lines(text, width, |line| out.push(String::from(line)));
    out
}

#[cfg(test)]
mod construction_tests {
    use super::*;
    use aios_text_render::PixelFormat;

    #[test]
    fn fallible_grids_refuse_overflow_and_capacity_without_a_panel() {
        assert!(Assistant::try_new(usize::MAX, 2).is_none());
        assert!(Assistant::try_new(usize::MAX, 1).is_none());
        assert_eq!(Assistant::try_new(12, 6).expect("retry").size(), (12, 6));
    }

    #[test]
    fn empty_first_paint_reuses_both_grids_and_draws_the_prompt() {
        let mut panel = Assistant::try_new(12, 6).expect("panel");
        let old_grid = panel.grid.as_ptr();
        let old_scratch = panel.scratch.as_ptr();
        let mut pixels = alloc::vec![0u32; 96 * 48];
        let mut surface = Surface::new(&mut pixels, 96, 48, 96, PixelFormat::GOP_BGR)
            .expect("surface");
        assert!(panel.render(&mut surface, 8, 8).full);
        assert_eq!(panel.grid.as_ptr(), old_scratch);
        assert_eq!(panel.scratch.as_ptr(), old_grid);
        assert_eq!(panel.grid[4 * 12].ch, '-');
        assert_eq!(panel.grid[5 * 12].ch, '>');
        assert_eq!(panel.grid[5 * 12 + 1].ch, ' ');
        assert_eq!(panel.grid[5 * 12 + 2].ch, '_');
        assert!(panel.render(&mut surface, 8, 8).is_empty());
        assert_eq!(panel.grid.as_ptr(), old_grid);
        assert_eq!(panel.scratch.as_ptr(), old_scratch);
        assert_eq!(panel.messages.capacity(), 0);
        assert!(panel.input.capacity() >= MAX_INPUT_BYTES);
    }
}
