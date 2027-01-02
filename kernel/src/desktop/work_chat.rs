//! User-facing local AI assistant overlay for the startup desktop.
//! Shares only the explicitly typed ASCII prompt after visible session opt-in
//! in Settings. Holds no file, draft, storage, network, or action authority.
use alloc::{format, string::String, vec::Vec};
use core::sync::atomic::{AtomicU64, Ordering};
use aios_text_render::Surface;
use desktop_apps::{
    app_surface::{
        band, card, cat_logo, frame, text,
        ACCENT, ACCENT_RING, ACCENT_TEXT, AMBER, BORDER, BORDER_STRONG, DANGER_SOFT,
        DISABLED_BG, DISABLED_INK, ELEVATED, INK, MINT, MUTED, NIGHT, OK_SOFT, PANEL, RAIL, RED,
        RIM, SIDE, SOFT, WARN_SOFT,
    },
    look::draw_text,
    notes_client::SHIFT,
};
use work_shell::{Health, Permit, H, W};

pub(super) const MAX_PROMPT: usize = 192;
pub(super) const MAX_REPLY: usize = 768;
pub(super) const REQUEST_TIMEOUT_MS: u64 = 30_000;
const MAX_DRAIN_PER_TICK: usize = 16;

// Centered panel geometry on the 1280x800 startup display.
const PANEL_W: usize = 784;
const PANEL_H: usize = 612;
const PANEL_X: usize = (W - PANEL_W) / 2; // 248
const PANEL_Y: usize = 94;

// User question display box (wrapped ASCII, INK on SIDE).
const QUESTION_X: usize = PANEL_X + 40; // 288
const QUESTION_Y: usize = PANEL_Y + 128; // 222
const QUESTION_COLS: usize = 84;
const QUESTION_LINE_H: usize = 16;
const QUESTION_MAX_LINES: usize = 4;

// Exact assistant reply text region (8x8 glyphs at scale 1, INK on NIGHT).
const ANSWER_X: usize = PANEL_X + 40; // 288
const ANSWER_Y: usize = PANEL_Y + 242; // 336
const ANSWER_COLS: usize = 84;
const ANSWER_LINE_H: usize = 16;
const ANSWER_MAX_LINES: usize = 14;

// Editable ASCII prompt box (fixed-width 84-column chunks, INK on NIGHT).
const PROMPT_X: usize = PANEL_X + 38; // 286
const PROMPT_Y: usize = PANEL_Y + 514; // 608
const PROMPT_COLS: usize = 84;
const PROMPT_LINE_H: usize = 16;
const PROMPT_MAX_LINES: usize = 3;

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

fn next_id() -> Option<u64> {
    NEXT_ID
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
        .ok()
}

pub trait AssistantLink {
    fn health(&mut self, now_ms: u64) -> Option<[u8; 48]>;
    fn submit(&mut self, id: u64, text: &str) -> bool;
    fn take(&mut self) -> Option<(u64, core::result::Result<alloc::string::String, ()>)>;
    fn cancel(&mut self, id: u64);
}

enum Phase {
    Idle,
    Queued {
        text: String,
        permit: Permit,
        queued_at: u64,
        ready_to_send: bool,
    },
    Waiting {
        id: u64,
        permit: Permit,
        sent_at: u64,
    },
    Answered(String),
    Error(&'static str),
}

enum ReplyFault {
    Excess,
    Invalid,
}

fn valid_prompt(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= MAX_PROMPT
        && s.bytes().all(|b| (0x20..=0x7E).contains(&b))
        && s.bytes().any(|b| b != b' ')
}

fn validate_reply(s: &str) -> core::result::Result<(), ReplyFault> {
    if s.len() > MAX_REPLY {
        return Err(ReplyFault::Excess);
    }
    if !s.bytes().all(|b| b == b'\n' || (0x20..=0x7E).contains(&b)) {
        return Err(ReplyFault::Invalid);
    }
    if !s.bytes().any(|b| (0x21..=0x7E).contains(&b)) {
        return Err(ReplyFault::Invalid);
    }
    Ok(())
}

fn wrap_lines<'a>(src: &'a str, cols: usize, max_lines: usize) -> Vec<&'a str> {
    let mut out = Vec::new();
    if cols == 0 || max_lines == 0 || !src.is_ascii() {
        return out;
    }
    for para in src.split('\n') {
        if out.len() >= max_lines {
            break;
        }
        if para.is_empty() {
            out.push("");
            continue;
        }
        let mut rest = para;
        while !rest.is_empty() && out.len() < max_lines {
            if rest.len() <= cols {
                out.push(rest);
                break;
            }
            let split_at = rest.as_bytes()[..=cols]
                .iter()
                .rposition(|&b| b == b' ');
            match split_at {
                Some(pos) if pos > 0 => {
                    out.push(&rest[..pos]);
                    rest = &rest[pos + 1..];
                }
                _ => {
                    out.push(&rest[..cols]);
                    rest = &rest[cols..];
                }
            }
        }
    }
    out
}

pub(super) struct Chat {
    linked: bool,
    open: bool,
    painted: bool,
    paint_needed: bool,
    visual_rev: u64,
    input: String,
    input_full: bool,
    empty_warn: bool,
    last_question: Option<String>,
    phase: Phase,
    pending_cancel: Option<u64>,
}

impl Chat {
    pub(super) fn new() -> Self {
        Self {
            linked: false,
            open: false,
            painted: false,
            paint_needed: false,
            visual_rev: 0,
            input: String::new(),
            input_full: false,
            empty_warn: false,
            last_question: None,
            phase: Phase::Idle,
            pending_cancel: None,
        }
    }

    fn bump(&mut self) {
        self.visual_rev = self.visual_rev.wrapping_add(1);
    }

    pub(super) fn linked(&self) -> bool {
        self.linked
    }

    pub(super) fn mark_linked(&mut self) {
        self.linked = true;
    }

    pub(super) fn is_open(&self) -> bool {
        self.open
    }

    pub(super) fn was_painted(&self) -> bool {
        self.painted
    }

    pub(super) fn paint_needed(&self) -> bool {
        self.paint_needed
    }

    pub(super) fn request_paint(&mut self) {
        self.paint_needed = true;
    }

    pub(super) fn visual_rev(&self) -> u64 {
        self.visual_rev
    }

    pub(super) fn is_busy(&self) -> bool {
        matches!(self.phase, Phase::Queued { .. } | Phase::Waiting { .. })
    }

    pub(super) fn open(&mut self) {
        self.open = true;
        self.painted = false;
        self.input_full = false;
        self.empty_warn = false;
        self.bump();
    }

    pub(super) fn on_painted(&mut self) {
        self.paint_needed = false;
        if self.open {
            self.painted = true;
            if let Phase::Queued { ready_to_send, .. } = &mut self.phase {
                *ready_to_send = true;
            }
        }
    }

    pub(super) fn take_pending_cancel(&mut self) -> Option<u64> {
        self.pending_cancel.take()
    }

    pub(super) fn close_and_cancel(&mut self) {
        if let Phase::Waiting { id, .. } = self.phase {
            self.pending_cancel = Some(id);
        }
        self.open = false;
        self.painted = false;
        self.input.clear();
        self.input_full = false;
        self.empty_warn = false;
        if matches!(
            self.phase,
            Phase::Queued { .. } | Phase::Waiting { .. } | Phase::Error(_)
        ) {
            self.phase = Phase::Idle;
            self.last_question = None;
        }
        self.bump();
    }

    pub(super) fn reset_on_stop(&mut self) {
        self.close_and_cancel();
        self.phase = Phase::Idle;
        self.last_question = None;
        self.paint_needed = false;
    }

    pub(super) fn on_consent_revoked(
        &mut self,
        link: Option<&mut dyn AssistantLink>,
        reason: &'static str,
    ) {
        self.input_full = false;
        self.empty_warn = false;
        match core::mem::replace(&mut self.phase, Phase::Idle) {
            Phase::Waiting { id, .. } => {
                if let Some(l) = link {
                    l.cancel(id);
                } else {
                    self.pending_cancel = Some(id);
                }
                if self.open {
                    self.phase = Phase::Error(reason);
                } else {
                    self.last_question = None;
                }
                self.bump();
            }
            Phase::Queued { .. } => {
                if self.open {
                    self.phase = Phase::Error(reason);
                } else {
                    self.last_question = None;
                }
                self.bump();
            }
            Phase::Answered(_) => {
                self.last_question = None;
                self.bump();
            }
            Phase::Error(msg) => {
                if self.open {
                    self.phase = Phase::Error(msg);
                } else {
                    self.last_question = None;
                }
            }
            Phase::Idle => {
                if self.last_question.take().is_some() {
                    self.bump();
                }
            }
        }
    }

    pub(super) fn edit_key(&mut self, k: u16, m: u8) -> bool {
        if (k, m) == (8, 0) {
            let cleared = self.input_full || self.empty_warn;
            self.input_full = false;
            self.empty_warn = false;
            if self.input.pop().is_some() || cleared {
                self.bump();
                return true;
            }
            return false;
        }
        if matches!(m, 0 | SHIFT) && (32..=126).contains(&k) {
            self.empty_warn = false;
            if self.input.len() >= MAX_PROMPT {
                if !self.input_full {
                    self.input_full = true;
                    self.bump();
                }
                return true;
            }
            self.input.push(k as u8 as char);
            self.bump();
            return true;
        }
        false
    }

    pub(super) fn can_submit_input(&self) -> bool {
        valid_prompt(&self.input)
    }

    pub(super) fn mark_empty_warn(&mut self) {
        if !self.empty_warn {
            self.empty_warn = true;
            self.bump();
        }
    }

    pub(super) fn queue_submit(&mut self, permit: Permit, now_ms: u64) {
        let text = core::mem::take(&mut self.input);
        self.input_full = false;
        self.empty_warn = false;
        self.last_question = Some(text.clone());
        self.phase = Phase::Queued {
            text,
            permit,
            queued_at: now_ms,
            ready_to_send: false,
        };
        self.bump();
    }

    pub(super) fn active_permit(&self) -> Option<&Permit> {
        match &self.phase {
            Phase::Queued { permit, .. } | Phase::Waiting { permit, .. } => Some(permit),
            _ => None,
        }
    }

    pub(super) fn check_timeout(
        &mut self,
        now_ms: u64,
        link: Option<&mut dyn AssistantLink>,
    ) {
        let timed_out = match &self.phase {
            Phase::Queued { queued_at, .. } => {
                now_ms.saturating_sub(*queued_at) >= REQUEST_TIMEOUT_MS
            }
            Phase::Waiting { sent_at, .. } => {
                now_ms.saturating_sub(*sent_at) >= REQUEST_TIMEOUT_MS
            }
            _ => false,
        };
        if !timed_out {
            return;
        }
        if let Phase::Waiting { id, .. } = core::mem::replace(&mut self.phase, Phase::Idle) {
            if let Some(l) = link {
                l.cancel(id);
            } else {
                self.pending_cancel = Some(id);
            }
        }
        if self.open {
            self.phase = Phase::Error("Local AI request timed out. Ask again or check Monitor.");
        } else {
            self.last_question = None;
        }
        self.bump();
    }

    pub(super) fn drain_replies(
        &mut self,
        link: &mut dyn AssistantLink,
        mut can_show: impl FnMut(&Permit) -> bool,
    ) {
        for _ in 0..MAX_DRAIN_PER_TICK {
            let Some((reply_id, outcome)) = link.take() else {
                break;
            };
            let matches_waiting = matches!(
                self.phase,
                Phase::Waiting { id, .. } if id == reply_id
            );
            if !matches_waiting {
                // Stale, cancelled, or unsolicited reply: discard without redraw.
                continue;
            }
            let Phase::Waiting { permit, .. } = core::mem::replace(&mut self.phase, Phase::Idle)
            else {
                break;
            };
            if !self.open || !can_show(&permit) {
                if self.open {
                    self.phase =
                        Phase::Error("Local AI permission ended before the reply could be shown.");
                } else {
                    self.last_question = None;
                }
                self.bump();
                break;
            }
            match outcome {
                Err(()) => {
                    self.phase =
                        Phase::Error("Local AI could not complete this request. Try again.");
                }
                Ok(reply) => match validate_reply(&reply) {
                    Ok(()) => {
                        self.phase = Phase::Answered(reply);
                    }
                    Err(ReplyFault::Excess) => {
                        self.phase =
                            Phase::Error("Reply rejected: exceeds the 768-byte ASCII limit.");
                    }
                    Err(ReplyFault::Invalid) => {
                        self.phase =
                            Phase::Error("Reply rejected: invalid or non-printable output.");
                    }
                },
            }
            self.bump();
            break;
        }
    }

    pub(super) fn try_deliver(
        &mut self,
        now_ms: u64,
        link: &mut dyn AssistantLink,
        mut can_send: impl FnMut(&Permit) -> bool,
    ) {
        let ready = matches!(
            self.phase,
            Phase::Queued {
                ready_to_send: true,
                ..
            }
        );
        if !ready {
            return;
        }
        let Phase::Queued { text, permit, .. } = core::mem::replace(&mut self.phase, Phase::Idle)
        else {
            return;
        };
        if !self.open || !can_send(&permit) {
            if self.open {
                self.phase = Phase::Error("Local AI permission ended before sending.");
            } else {
                self.last_question = None;
            }
            self.bump();
            return;
        }
        if !valid_prompt(&text) {
            self.phase = Phase::Error("Prompt rejected: must be 1 to 192 printable ASCII bytes.");
            self.bump();
            return;
        }
        let Some(id) = next_id() else {
            self.phase = Phase::Error("Request counter exhausted. Reopen the session.");
            self.bump();
            return;
        };
        if link.submit(id, &text) {
            // Visually identical to the already-painted waiting card; avoid redundant redraw.
            self.phase = Phase::Waiting {
                id,
                permit,
                sent_at: now_ms,
            };
        } else {
            self.phase = Phase::Error("Local AI transport unavailable. Try again.");
            self.bump();
        }
    }

    pub(super) fn paint(&self, s: &mut Surface<'_>, health: Health, ai_on: bool) {
        let active = self.linked && health == Health::Ready && ai_on;
        let top_accent = if active {
            MINT
        } else if self.linked && health == Health::Ready {
            AMBER
        } else {
            RED
        };

        // Soft paper shadow and outer chamfered card.
        band(s, PANEL_X + 6, PANEL_Y + 7, PANEL_W, PANEL_H, BORDER_STRONG);
        band(s, PANEL_X + 3, PANEL_Y + 4, PANEL_W, PANEL_H, PANEL);
        card(s, PANEL_X, PANEL_Y, PANEL_W, PANEL_H, ELEVATED, BORDER_STRONG);
        band(s, PANEL_X + 2, PANEL_Y + 1, PANEL_W - 4, 3, top_accent);

        // Header bar.
        band(s, PANEL_X + 1, PANEL_Y + 4, PANEL_W - 2, 58, RAIL);
        band(s, PANEL_X + 1, PANEL_Y + 62, PANEL_W - 2, 1, BORDER);
        cat_logo(s, PANEL_X + 24, PANEL_Y + 24);
        draw_text(s, PANEL_X + 52, PANEL_Y + 24, "Local AI", INK, 2);
        text(
            s,
            PANEL_X + 192,
            PANEL_Y + 29,
            256,
            "/   QEMU HOST   /   TEXT ONLY",
            SOFT,
        );

        // Status pill in header.
        let pill_x = PANEL_X + PANEL_W - 168;
        let pill_y = PANEL_Y + 20;
        if !self.linked {
            card(s, pill_x, pill_y, 144, 26, SIDE, BORDER_STRONG);
            frame(s, pill_x + 12, pill_y + 10, 6, 6, MUTED);
            text(s, pill_x + 26, pill_y + 9, 108, "OFFLINE", SOFT);
        } else if health != Health::Ready {
            let label = match health {
                Health::Stale => "STALE",
                Health::Down => "WORKER DOWN",
                Health::Invalid => "INVALID",
                Health::Clock => "CLOCK FAULT",
                _ => "UNAVAILABLE",
            };
            card(s, pill_x, pill_y, 144, 26, DANGER_SOFT, RED);
            band(s, pill_x + 12, pill_y + 10, 6, 6, RED);
            text(s, pill_x + 26, pill_y + 9, 112, label, RED);
        } else if !ai_on {
            card(s, pill_x, pill_y, 144, 26, WARN_SOFT, AMBER);
            frame(s, pill_x + 12, pill_y + 10, 6, 6, AMBER);
            text(s, pill_x + 26, pill_y + 9, 108, "OFF (OPT-IN)", AMBER);
        } else {
            card(s, pill_x, pill_y, 144, 26, OK_SOFT, MINT);
            band(s, pill_x + 12, pill_y + 10, 6, 6, MINT);
            text(s, pill_x + 26, pill_y + 9, 108, "SESSION ON", MINT);
        }

        // Privacy boundary strip.
        band(s, PANEL_X + 1, PANEL_Y + 63, PANEL_W - 2, 28, SIDE);
        band(s, PANEL_X + 1, PANEL_Y + 91, PANEL_W - 2, 1, BORDER);
        text(
            s,
            PANEL_X + 24,
            PANEL_Y + 73,
            736,
            "Only your typed question is shared locally. No files, apps, or cloud access.",
            SOFT,
        );

        let body_x = PANEL_X + 24;
        let body_w = PANEL_W - 48;

        if active {
            // User question card.
            card(s, body_x, PANEL_Y + 102, body_w, 96, SIDE, BORDER);
            band(s, body_x + 1, PANEL_Y + 105, 3, 90, ACCENT);
            text(s, QUESTION_X, PANEL_Y + 112, 200, "YOU", ACCENT_TEXT);
            if let Some(q) = &self.last_question {
                for (i, line) in wrap_lines(q, QUESTION_COLS, QUESTION_MAX_LINES)
                    .into_iter()
                    .enumerate()
                {
                    draw_text(
                        s,
                        QUESTION_X,
                        QUESTION_Y + i * QUESTION_LINE_H,
                        line,
                        INK,
                        1,
                    );
                }
            } else {
                text(
                    s,
                    QUESTION_X,
                    QUESTION_Y,
                    QUESTION_COLS * 8,
                    "No question sent yet. Type a prompt below and press Enter.",
                    SOFT,
                );
            }

            // Assistant reply / status card.
            let is_err = matches!(self.phase, Phase::Error(_));
            card(s, body_x, PANEL_Y + 208, body_w, 268, NIGHT, BORDER);
            band(
                s,
                body_x + 1,
                PANEL_Y + 211,
                3,
                262,
                if is_err { RED } else { MINT },
            );
            let (reply_hdr, reply_hdr_color) = match &self.phase {
                Phase::Idle => ("LOCAL AI   /   READY", MINT),
                Phase::Queued { .. } | Phase::Waiting { .. } => {
                    ("LOCAL AI   /   WAITING FOR REPLY", MINT)
                }
                Phase::Answered(_) => ("LOCAL AI   /   REPLY", MINT),
                Phase::Error(_) => ("LOCAL AI   /   ERROR", RED),
            };
            text(s, ANSWER_X, PANEL_Y + 220, 400, reply_hdr, reply_hdr_color);
            match &self.phase {
                Phase::Idle => {
                    text(
                        s,
                        ANSWER_X,
                        ANSWER_Y,
                        ANSWER_COLS * 8,
                        "Ready for a local question.",
                        INK,
                    );
                    text(
                        s,
                        ANSWER_X,
                        ANSWER_Y + 24,
                        ANSWER_COLS * 8,
                        "Up to 192 printable ASCII characters. Replies stay inside this panel.",
                        SOFT,
                    );
                }
                Phase::Queued { .. } | Phase::Waiting { .. } => {
                    text(
                        s,
                        ANSWER_X,
                        ANSWER_Y,
                        ANSWER_COLS * 8,
                        "Waiting for the local model worker...",
                        MINT,
                    );
                    text(
                        s,
                        ANSWER_X,
                        ANSWER_Y + 24,
                        ANSWER_COLS * 8,
                        "Press Esc to cancel this request and close.",
                        SOFT,
                    );
                }
                Phase::Answered(reply) => {
                    for (i, line) in wrap_lines(reply, ANSWER_COLS, ANSWER_MAX_LINES)
                        .into_iter()
                        .enumerate()
                    {
                        draw_text(
                            s,
                            ANSWER_X,
                            ANSWER_Y + i * ANSWER_LINE_H,
                            line,
                            INK,
                            1,
                        );
                    }
                }
                Phase::Error(msg) => {
                    for (i, line) in wrap_lines(msg, ANSWER_COLS, 6).into_iter().enumerate() {
                        draw_text(
                            s,
                            ANSWER_X,
                            ANSWER_Y + i * ANSWER_LINE_H,
                            line,
                            RED,
                            1,
                        );
                    }
                    text(
                        s,
                        ANSWER_X,
                        ANSWER_Y + 48,
                        ANSWER_COLS * 8,
                        "You can type a new question below or press Esc to close.",
                        SOFT,
                    );
                }
            }
        } else {
            // Honest offline / unavailable / disabled state card.
            card(s, body_x, PANEL_Y + 102, body_w, 374, NIGHT, BORDER);
            band(s, body_x + 1, PANEL_Y + 105, 3, 368, top_accent);
            let tx = body_x + 28;
            if !self.linked {
                draw_text(s, tx, PANEL_Y + 130, "Local AI is offline", INK, 2);
                text(
                    s,
                    tx,
                    PANEL_Y + 172,
                    680,
                    "No local AI service is connected to this session.",
                    INK,
                );
                text(
                    s,
                    tx,
                    PANEL_Y + 200,
                    680,
                    "Files, Notes, Canvas, and Monitor continue working without AI.",
                    SOFT,
                );
                text(
                    s,
                    tx,
                    PANEL_Y + 228,
                    680,
                    "No prompts can be submitted while the service is disconnected.",
                    SOFT,
                );
                card(s, tx, PANEL_Y + 270, 680, 56, SIDE, BORDER);
                text(
                    s,
                    tx + 16,
                    PANEL_Y + 294,
                    648,
                    "Press Esc or Alt A to close this overlay and return to your apps.",
                    ACCENT_TEXT,
                );
            } else if health != Health::Ready {
                draw_text(s, tx, PANEL_Y + 130, "Local AI worker unavailable", INK, 2);
                text(
                    s,
                    tx,
                    PANEL_Y + 170,
                    680,
                    &format!("Worker status   /   {health:?}"),
                    RED,
                );
                let detail = match health {
                    Health::Unavailable => "Waiting for a live worker status heartbeat.",
                    Health::Down => "The local model worker reported that it is not ready.",
                    Health::Stale => "Worker heartbeat expired. Local inference has stopped.",
                    Health::Invalid => {
                        "Worker status packet failed validation. Local inference stopped."
                    }
                    Health::Clock => "Clock validation failed. Local inference stopped.",
                    Health::Ready => "",
                };
                text(s, tx, PANEL_Y + 198, 680, detail, SOFT);
                text(
                    s,
                    tx,
                    PANEL_Y + 228,
                    680,
                    "Open Monitor (Alt 4) to inspect worker status, then enable in Settings (Alt 5).",
                    SOFT,
                );
                if let Phase::Error(msg) = self.phase {
                    card(s, tx, PANEL_Y + 268, 680, 54, DANGER_SOFT, RED);
                    text(s, tx + 16, PANEL_Y + 291, 648, msg, RED);
                }
            } else {
                draw_text(
                    s,
                    tx,
                    PANEL_Y + 130,
                    "Local AI is off for this session",
                    INK,
                    2,
                );
                text(
                    s,
                    tx,
                    PANEL_Y + 170,
                    680,
                    "Worker status   /   Ready   (opt-in required)",
                    MINT,
                );
                card(s, tx, PANEL_Y + 204, 680, 146, WARN_SOFT, AMBER);
                band(s, tx + 1, PANEL_Y + 207, 3, 140, AMBER);
                text(
                    s,
                    tx + 18,
                    PANEL_Y + 220,
                    640,
                    "ENABLE IN SETTINGS FOR THIS SESSION",
                    AMBER,
                );
                text(
                    s,
                    tx + 18,
                    PANEL_Y + 248,
                    640,
                    "1. Press Esc to close this overlay.",
                    INK,
                );
                text(
                    s,
                    tx + 18,
                    PANEL_Y + 272,
                    640,
                    "2. Press Alt 5 to open Settings.",
                    INK,
                );
                text(
                    s,
                    tx + 18,
                    PANEL_Y + 296,
                    640,
                    "3. Press Enter, then confirm with Ctrl Enter.",
                    INK,
                );
                text(
                    s,
                    tx + 18,
                    PANEL_Y + 320,
                    640,
                    "4. Press Alt A to return here and ask a question.",
                    INK,
                );
                text(
                    s,
                    tx,
                    PANEL_Y + 374,
                    680,
                    "Local AI stays off until you explicitly allow it in Settings.",
                    SOFT,
                );
                if let Phase::Error(msg) = self.phase {
                    card(s, tx, PANEL_Y + 402, 680, 48, DANGER_SOFT, RED);
                    text(s, tx + 16, PANEL_Y + 422, 648, msg, RED);
                }
            }
        }

        // Prompt input section.
        text(
            s,
            body_x,
            PANEL_Y + 488,
            160,
            "PROMPT",
            if active { ACCENT_TEXT } else { DISABLED_INK },
        );
        if active {
            let count = format!("{} / {} ASCII", self.input.len(), MAX_PROMPT);
            text(
                s,
                PANEL_X + PANEL_W - 152,
                PANEL_Y + 488,
                128,
                &count,
                if self.input_full { AMBER } else { SOFT },
            );
        } else {
            text(
                s,
                PANEL_X + PANEL_W - 184,
                PANEL_Y + 488,
                160,
                "Input locked (off)",
                DISABLED_INK,
            );
        }

        if active && !self.is_busy() {
            card(s, body_x, PANEL_Y + 504, body_w, 64, NIGHT, ACCENT_RING);
            if self.input.is_empty() {
                band(s, PROMPT_X, PROMPT_Y - 2, 2, 12, ACCENT);
                text(
                    s,
                    PROMPT_X + 6,
                    PROMPT_Y,
                    PROMPT_COLS * 8 - 8,
                    "Type a question (printable ASCII) and press Enter...",
                    MUTED,
                );
            } else {
                for (row, chunk) in self
                    .input
                    .as_bytes()
                    .chunks(PROMPT_COLS)
                    .take(PROMPT_MAX_LINES)
                    .enumerate()
                {
                    if let Ok(line) = core::str::from_utf8(chunk) {
                        draw_text(s, PROMPT_X, PROMPT_Y + row * PROMPT_LINE_H, line, INK, 1);
                    }
                }
                let row = (self.input.len() / PROMPT_COLS).min(PROMPT_MAX_LINES - 1);
                let col = self.input.len() % PROMPT_COLS;
                band(
                    s,
                    PROMPT_X + col * 8,
                    PROMPT_Y + row * PROMPT_LINE_H - 2,
                    2,
                    12,
                    ACCENT,
                );
            }
        } else if active {
            card(s, body_x, PANEL_Y + 504, body_w, 64, DISABLED_BG, BORDER);
            text(
                s,
                PROMPT_X,
                PANEL_Y + 532,
                696,
                "Request in flight. Wait for reply or press Esc to cancel.",
                SOFT,
            );
        } else {
            card(s, body_x, PANEL_Y + 504, body_w, 64, DISABLED_BG, BORDER);
            let lock_msg = if self.linked && health == Health::Ready {
                "Enable Local AI in Settings (Alt 5) to ask a question."
            } else {
                "Local AI must be online and enabled in Settings."
            };
            text(s, PROMPT_X, PANEL_Y + 532, 696, lock_msg, DISABLED_INK);
        }

        if self.input_full {
            text(
                s,
                body_x,
                PANEL_Y + 578,
                body_w,
                "Prompt limit is 192 ASCII bytes. Press Backspace to edit or Enter to send.",
                AMBER,
            );
        } else if self.empty_warn {
            text(
                s,
                body_x,
                PANEL_Y + 578,
                body_w,
                "Type at least one non-space ASCII character before pressing Enter.",
                AMBER,
            );
        } else if active && !self.is_busy() {
            text(
                s,
                body_x,
                PANEL_Y + 578,
                body_w,
                "Enter  Send once      Backspace  Edit      Esc  Close      Alt A  Toggle",
                SOFT,
            );
        } else if active {
            text(
                s,
                body_x,
                PANEL_Y + 578,
                body_w,
                "Esc or Alt A   Cancel pending request and close overlay",
                AMBER,
            );
        } else {
            text(
                s,
                body_x,
                PANEL_Y + 578,
                body_w,
                "Esc or Alt A   Close overlay and return to desktop",
                SOFT,
            );
        }

        // Modal footer bar covering desktop controls while overlay is open.
        band(s, 0, H - 46, W, 46, RAIL);
        band(s, 0, H - 46, W, 1, BORDER);
        band(s, 0, H - 45, W, 1, RIM);
        card(s, 20, H - 31, 36, 16, ELEVATED, BORDER_STRONG);
        text(s, 26, H - 27, 24, "Esc", INK);
        text(
            s,
            64,
            H - 27,
            136,
            if self.is_busy() {
                "Cancel & close"
            } else {
                "Close overlay"
            },
            SOFT,
        );
        card(s, 208, H - 31, 52, 16, ELEVATED, BORDER_STRONG);
        text(s, 214, H - 27, 40, "Alt A", INK);
        text(s, 268, H - 27, 136, "Toggle Local AI", SOFT);
        if active && !self.is_busy() {
            card(s, 412, H - 31, 52, 16, OK_SOFT, MINT);
            text(s, 418, H - 27, 40, "Enter", MINT);
            text(s, 472, H - 27, 128, "Send question", MINT);
        }
        text(
            s,
            820,
            H - 27,
            440,
            "Local AI   /   Typed question only   /   No file access",
            SOFT,
        );
    }
}

pub(super) fn paint_footer_hint(s: &mut Surface<'_>, ai_on: bool) {
    if ai_on {
        card(s, 432, H - 31, 52, 16, OK_SOFT, MINT);
        text(s, 438, H - 27, 40, "Alt A", MINT);
        text(s, 492, H - 27, 96, "Local AI", MINT);
    } else {
        card(s, 432, H - 31, 52, 16, ELEVATED, BORDER_STRONG);
        text(s, 438, H - 27, 40, "Alt A", INK);
        text(s, 492, H - 27, 96, "Local AI", SOFT);
    }
}
