//! DESKTOP-7 — the assistant window: the chat panel in a real window.
//!
//! [`super::assistant`] is the pure panel; this is the kernel side that owns a
//! window for it: it feeds the panel the keys the window manager routed to that
//! window, renders into the window's surface, and marks exactly the rows that
//! changed so a token costs a row of damage rather than the whole window.
//!
//! The transport is [`super::llm_bridge_glue`]. A prompt the bridge has not
//! accepted yet is kept in `pending` and retried on the next tick, so a message
//! typed while the transport is still coming up is not lost. If the transport
//! spends every start attempt without coming up, the queued prompts are failed
//! with a visible `err>` line: a prompt nothing can answer must not sit under
//! an ellipsis for ever.
//!
//! Attempts are counted per prompt, not per tick: [`service`] calls `submit`
//! once per pending prompt, so several prompts typed while the transport is
//! down can spend several start attempts in one pass. That is the documented
//! policy — three consecutive starts may fail before the window gives up, and a
//! start that succeeds on any of them, including the third, delivers the prompt
//! — but it gives a transient dependency one service pass, not three ticks, to
//! become ready. A time-based retry interval would be a separate product
//! decision; the [`super::llm_start_gate`] host tests pin the counted-attempt
//! semantics the loop relies on.
//!
//! Desktop thread only, like the rest of `wm`.

use alloc::string::String;
use alloc::vec::Vec;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, Ordering};

use super::assistant::{Assistant, LlmEvent, RenderDamage, Role};
use super::wm::{self, Rect, WinId};

/// The cell size the panel falls back to when no session layout fits the
/// screen. The panel normally draws at the session's own cell size, so its
/// text is the same size as the terminal's and the bar's.
pub const CELL: usize = 8;

/// Narrowest client area worth opening, in cells at the session's cell size.
/// A 1280x800 desktop gives the assistant about eighteen columns at 16 px, so
/// the old 8 px minimum of thirty would have made it skip itself.
const MIN_COLS: usize = 12;
/// Shortest client area worth opening, in cells.
const MIN_ROWS: usize = 6;

/// The cell size the session's terminal uses on this screen, so the panel's
/// text matches everything else on the desktop. Falls back to [`CELL`] when
/// no layout fits or the compositor is not up.
fn session_cell() -> usize {
    let Some(screen) = wm::screen() else {
        return CELL;
    };
    super::layout::compute(screen.width, screen.height)
        .map(|layout| layout.cell)
        .unwrap_or(CELL)
}

/// Prompts kept while the transport has not accepted them. The shuttle's own
/// request ring holds eight, so this is one ring's worth of backlog; past it
/// the oldest is dropped, and its transcript entry is failed with
/// [`DROP_REASON`] on the same pass — a prompt nothing will ever deliver must
/// not sit under an ellipsis for ever.
const MAX_PENDING: usize = 8;

/// Why a prompt the window had to drop from its backlog shows `err>` instead
/// of an ellipsis nothing can answer.
const DROP_REASON: &str = "not sent: the assistant's prompt backlog was full";

/// Title of the assistant window.
pub const TITLE: &str = "Assistant";

/// A prompt that is in the transcript and waiting for the transport.
struct Pending {
    text: String,
    req_id: u64,
}

struct State {
    win: WinId,
    panel: Assistant,
    /// The cell size this panel draws at: the session's, so the text is
    /// legible next to the terminal's.
    cell: usize,
    pending: Vec<Pending>,
}

struct StateCell(UnsafeCell<Option<State>>);

// SAFETY: single-owner global on the desktop thread, like `wm`'s own cell.
unsafe impl Sync for StateCell {}

static STATE: StateCell = StateCell(UnsafeCell::new(None));

/// Whether the window the last [`open_deferred`] returned was created by that
/// call (as opposed to adopted from an earlier open). Desktop thread only,
/// exactly like `STATE`: the session reads it immediately after the call it
/// made, in the same thread.
static CREATED_BY_LAST_OPEN: AtomicBool = AtomicBool::new(false);

/// Bytes the panel itself needs for a `cols` x `rows` grid: two cell grids at
/// eight bytes a cell, plus room for the transcript.
fn panel_bytes(cols: usize, rows: usize) -> usize {
    2 * cols * rows * 8 + super::assistant::MAX_TRANSCRIPT_BYTES
}

/// Heap the shell must keep free after the assistant opens.
const SLACK: usize = 256 * 1024;

fn state() -> Option<&'static mut State> {
    // SAFETY: see StateCell; the only writer is the desktop thread.
    unsafe { (*STATE.0.get()).as_mut() }
}

/// Drop the oldest queued prompt and fail its transcript entry on the same
/// pass. The entry is already in the transcript by the time the prompt waits
/// here, so leaving it streaming would put an ellipsis on screen that nothing
/// can ever answer ([`MAX_PENDING`]).
fn drop_oldest(s: &mut State) {
    if s.pending.is_empty() {
        return;
    }
    let dropped = s.pending.remove(0);
    let _ = s.panel.fail_request(dropped.req_id, DROP_REASON);
}

/// Open the assistant window with its outer frame at `rect`, paint it once,
/// and bring the transport up.
///
/// Returns the window id, or `None` when the client area is too small for a
/// usable panel — in which case no window is left behind. Opening twice returns
/// the window that already exists.
///
/// This is the runtime path (the launcher's reopen). The session's boot
/// attempt uses [`open_deferred`], which leaves the transport start until a
/// committed first present so a failed attempt never starts one.
pub fn open(rect: Rect) -> Option<WinId> {
    let win = open_without_transport(rect)?;
    // The launcher can close this window, which takes the transport down with
    // it; opening it again has to bring the transport back, or a prompt typed
    // into the reopened window would stay pending for ever. Idempotent, so an
    // open that finds the window already there costs nothing and leaks nothing.
    super::llm_bridge_glue::start_transport();
    service();
    Some(win)
}

/// The construction half of [`open`]: the window, its state and its first
/// paint, with no transport start.
fn open_without_transport(rect: Rect) -> Option<WinId> {
    if let Some(s) = state() {
        return Some(s.win);
    }
    // Measure before anything is created, so a refusal leaves no window and no
    // allocation behind. `wm::client_rect` is the default-height geometry the
    // window will get; the session does not change the title-bar height.
    let cell = session_cell();
    let client = wm::client_rect(rect);
    let cols = client.w as usize / cell;
    let rows = client.h as usize / cell;
    if cols < MIN_COLS || rows < MIN_ROWS {
        crate::kprintln!(
            "[DESKTOP] assistant skipped: {}x{} client is under {}x{} cells",
            client.w,
            client.h,
            MIN_COLS,
            MIN_ROWS
        );
        return None;
    }
    // The panel's own grids and the room the shell must keep. The window's
    // client surface is **not** counted: since step (b) it comes from the page
    // allocator like every other surface, so it costs the kernel heap nothing.
    let need = panel_bytes(cols, rows) + SLACK;
    let free = crate::mm::heap::size_bytes().saturating_sub(crate::mm::heap::used_bytes());
    if free < need {
        crate::kprintln!(
            "[DESKTOP] assistant skipped: heap free={} need={} ({}x{} client)",
            free,
            need,
            client.w,
            client.h
        );
        return None;
    }
    let win = wm::create_window(TITLE, rect).ok()?;
    let client = match wm::window_client_rect(win) {
        Some(c) => c,
        None => {
            let _ = wm::destroy_window(win);
            return None;
        }
    };
    // Defensive: the geometry was measured above, so this cannot fire unless
    // the title-bar height changed between the measurement and the creation.
    let cols = client.w as usize / cell;
    let rows = client.h as usize / cell;
    if cols < MIN_COLS || rows < MIN_ROWS {
        let _ = wm::destroy_window(win);
        return None;
    }
    // SAFETY: see StateCell.
    unsafe {
        *STATE.0.get() = Some(State {
            win,
            panel: Assistant::new(cols, rows),
            cell,
            pending: Vec::new(),
        });
    }
    // The render, not `service` (see [`render`]): the deferred boot path must
    // be side-effect-free for a transport that already exists.
    if let Some(s) = state() {
        render(s, win);
    }
    Some(win)
}

/// Paint the panel into its window surface and mark the rows that changed.
///
/// The construction path calls this instead of [`service`] because a fresh
/// panel has no keys, no pending prompts and no replies: the render is the
/// whole first paint, and skipping `service` keeps a deferred boot from
/// touching a bridge that already exists — `service` reaps and supervises
/// workers and drains replies (Angela's review, SHOULD).
fn render(s: &mut State, win: WinId) {
    let Some(client) = wm::window_client_rect(win) else {
        return;
    };
    let cell = s.cell;
    let mut damage = RenderDamage::NONE;
    wm::with_window_surface(win, |surface| {
        damage = s.panel.render(surface, cell, cell);
    });
    if damage.full {
        wm::damage_window(win);
        return;
    }
    for &row in damage.rows() {
        wm::damage_window_rect(
            win,
            Rect::new(0, row as i32 * cell as i32, client.w, cell as u32),
        );
    }
}

/// [`open`] without the transport start: the construction half the session's
/// boot attempt uses.
///
/// The window, its state and its first paint are exactly `open`'s — the
/// initial composite is unchanged — but the bridge transport is **not**
/// started. Boot defers the start until the first present has committed
/// (Angela's first-present rollback design, item 3), so a failed attempt
/// never creates — and never has to stop — the helper and projector
/// processes. The runtime path (the launcher reopening the window) keeps
/// using [`open`], which starts the transport as before.
///
/// Returns the window id as `open` does, including the preexisting window.
pub fn open_deferred(rect: Rect) -> Option<WinId> {
    let preexisting = state().is_some();
    let win = match open_without_transport(rect) {
        Some(win) => win,
        None => {
            // Nothing was created, so the answer is "not ours" whatever an
            // earlier call left in the flag.
            CREATED_BY_LAST_OPEN.store(false, Ordering::Relaxed);
            return None;
        }
    };
    // The caller cannot tell a preexisting window from a new one by the id,
    // so record the ownership here: the rollback path asks
    // [`created_by_last_open`].
    CREATED_BY_LAST_OPEN.store(!preexisting, Ordering::Relaxed);
    Some(win)
}

/// Whether the window [`open_deferred`] just returned was created by that
/// call (as opposed to adopted from an earlier open).
pub fn created_by_last_open() -> bool {
    CREATED_BY_LAST_OPEN.load(Ordering::Relaxed)
}

/// Start the transport for the open assistant window, if there is one.
///
/// Idempotent (the glue's `start_transport` is), so the session may call it
/// once after a committed first present and the launcher path is unaffected.
/// No window, no transport: a small screen's desktop stays without a bridge.
pub fn start_transport() {
    if state().is_some() {
        super::llm_bridge_glue::start_transport();
    }
}

/// Remove the assistant window and its state without stopping the transport.
///
/// This is the rollback half of [`open_deferred]: the boot attempt's window
/// never started a transport, so there is nothing to stop, and a transport
/// that already existed (a launcher reopen before a second boot attempt)
/// must survive. Do not use this on the runtime path — [`close`] there stops
/// the transport, which is what a launcher close means.
///
/// `Err` when the window manager refuses the destroy: the window and its
/// surface are still out there, so the state is **kept** — dropping it would
/// hide a live surface and let a later teardown claim it had cleaned up
/// (Angela's review, MUST 2). The caller must surface that refusal.
pub fn dispose_window() -> Result<(), &'static str> {
    let Some(s) = state() else {
        return Ok(());
    };
    let win = s.win;
    if !wm::destroy_window(win) {
        return Err("assistant window survived the rollback");
    }
    // SAFETY: see StateCell.
    unsafe {
        *STATE.0.get() = None;
    }
    Ok(())
}

/// The assistant window, once [`open`] has run.
pub fn win() -> Option<WinId> {
    state().map(|s| s.win)
}

/// One iteration of the window's own loop, called from the session's service:
///
/// 1. drain the keys the window manager routed to this window into the panel's
///    input line (Enter submits, which puts the message in the transcript);
/// 2. hand every prompt the transport has not accepted yet to the bridge, and
///    feed every chunk that came back into the panel;
/// 3. render the panel into the window's surface;
/// 4. mark only the rows that changed.
///
/// Nothing here waits: a prompt the bridge refuses stays queued for the next
/// tick, and a reply that has not arrived is simply not rendered yet.
pub fn service() {
    let Some(s) = state() else {
        return;
    };
    let win = s.win;
    // Keys arrive as events, not bytes: PageUp and PageDown scroll the
    // transcript by half a screen, and everything else is the input line's
    // byte stream. A key that makes no byte (a release, a modifier) is simply
    // dropped here, which is what the byte path did with it.
    let (_, rows) = s.panel.size();
    let half = (rows / 2).max(1) as i32;
    while let Some(event) = wm::poll_key(win) {
        match (event.key, event.action) {
            (aios_ps2kbd::Key::PgUp, aios_ps2kbd::Action::Press | aios_ps2kbd::Action::Repeat) => {
                s.panel.scroll_by(half)
            }
            (aios_ps2kbd::Key::PgDn, aios_ps2kbd::Action::Press | aios_ps2kbd::Action::Repeat) => {
                s.panel.scroll_by(-half)
            }
            _ => {
                let Some(byte) = aios_ps2kbd::shell_byte(event) else {
                    continue;
                };
                if let Some(prompt) = s.panel.input_byte(byte) {
                    let req_id = s.panel.last_req_id().unwrap_or(0);
                    if s.pending.len() >= MAX_PENDING {
                        drop_oldest(s);
                    }
                    s.pending.push(Pending {
                        text: prompt,
                        req_id,
                    });
                }
            }
        }
    }

    // Transport out: what the bridge accepted is gone from the queue.
    let mut i = 0;
    while i < s.pending.len() {
        if super::llm_bridge_glue::submit(&s.pending[i].text, s.pending[i].req_id) {
            s.pending.remove(i);
        } else {
            i += 1;
        }
    }
    // The transport has spent every start attempt, so nothing queued here can
    // ever be answered. Fail those replies now rather than leaving `ai> ...`
    // on screen for ever; the panel shows the reason exactly as it shows a
    // worker failure. A prompt typed after this point is failed on the same
    // tick, because the retry above refuses it and `gave_up` is still true.
    if super::llm_bridge_glue::gave_up() && !s.pending.is_empty() {
        s.panel
            .fail_streaming(super::llm_bridge_glue::START_FAILED_REASON);
        s.pending.clear();
    }
    // Transport in: routed by `req_id`, so any number of replies can interleave.
    let panel = &mut s.panel;
    super::llm_bridge_glue::service(&mut |event: LlmEvent<'_>| {
        let _ = panel.on_event(event);
    });

    render(s, win);
}

/// Submit `prompt` as if it had been typed. Returns its `req_id`.
pub fn say(prompt: &str) -> Option<u64> {
    let s = state()?;
    let req_id = s.panel.submit(prompt);
    if s.pending.len() >= MAX_PENDING {
        drop_oldest(s);
    }
    s.pending.push(Pending {
        text: String::from(prompt),
        req_id,
    });
    Some(req_id)
}

/// Requests still waiting for a reply.
pub fn pending() -> usize {
    state().map(|s| s.panel.pending()).unwrap_or(0)
}

/// How many messages the transcript holds. A guest check uses it to prove
/// that every typed exchange arrived.
pub fn message_count() -> usize {
    state().map(|s| s.panel.messages().len()).unwrap_or(0)
}

/// How many rows the transcript is scrolled back from the newest text. `0`
/// follows the newest; the panel clamps at the oldest.
pub fn scroll() -> usize {
    state().map(|s| s.panel.scroll()).unwrap_or(0)
}

/// Prompts the transport has not accepted yet.
pub fn pending_prompts() -> usize {
    state().map(|s| s.pending.len()).unwrap_or(0)
}

/// Whether `req_id` has a non-empty reply in the transcript. Allocates nothing,
/// so a guest check can ask without borrowing the panel.
pub fn reply_ready(req_id: u64) -> bool {
    state()
        .and_then(|s| s.panel.reply_text(req_id).map(|t| !t.is_empty()))
        .unwrap_or(false)
}

/// Whether `req_id`'s reply was replaced by a transport or model error.
pub fn reply_failed(req_id: u64) -> bool {
    state()
        .map(|s| {
            s.panel
                .messages()
                .iter()
                .rev()
                .any(|m| m.req_id == req_id && m.role == Role::Error)
        })
        .unwrap_or(false)
}

/// Close the assistant window, drop its panel and tear the transport down.
pub fn close() {
    if let Some(s) = state() {
        let _ = wm::destroy_window(s.win);
    }
    super::llm_bridge_glue::stop();
    // SAFETY: see StateCell.
    unsafe {
        *STATE.0.get() = None;
    }
}
