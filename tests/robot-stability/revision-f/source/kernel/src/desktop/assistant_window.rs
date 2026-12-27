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

use super::assistant::{Assistant, LlmEvent, Role};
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
    // Stable metrics from the first paint, also used to translate damage.
    metrics: (usize, usize, usize),
    pending: Vec<Pending>,
    #[cfg(target_os = "uefi")]
    local: Option<super::local_assistant::Link>,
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

/// Per-window damage retry and key-drop tracking kept outside `State` so the
/// rollback fixture's extracted `open_without_transport` keeps its exact layout.
struct WindowSync {
    win: WinId,
    damage_dirty: bool,
    #[cfg(target_os = "uefi")]
    motion_dirty: bool,
    dropped_keys: u32,
}

impl WindowSync {
    const EMPTY: Self = Self {
        win: WinId::INVALID,
        damage_dirty: false,
        #[cfg(target_os = "uefi")]
        motion_dirty: true,
        dropped_keys: 0,
    };
}

struct SyncCell(UnsafeCell<WindowSync>);

// SAFETY: single-owner global on the desktop thread, like `STATE`.
unsafe impl Sync for SyncCell {}

static SYNC: SyncCell = SyncCell(UnsafeCell::new(WindowSync::EMPTY));

fn sync_for(win: WinId) -> &'static mut WindowSync {
    // SAFETY: see SyncCell; single desktop thread, never held across callbacks.
    let track = unsafe { &mut *SYNC.0.get() };
    if track.win != win {
        *track = WindowSync {
            win,
            damage_dirty: false,
            #[cfg(target_os = "uefi")]
            motion_dirty: true,
            dropped_keys: 0,
        };
    }
    track
}

fn reset_sync() {
    // SAFETY: see SyncCell; single desktop thread, called only when `STATE` is cleared.
    unsafe {
        *SYNC.0.get() = WindowSync::EMPTY;
    }
}

fn note_dropped_keys(s: &mut State, win: WinId) {
    let dropped = wm::dropped_keys(win);
    let advanced = {
        let track = sync_for(win);
        if dropped > track.dropped_keys {
            track.dropped_keys = dropped;
            true
        } else {
            false
        }
    };
    if advanced {
        crate::kprintln!("[DESKTOP] assistant key queue overflow dropped={dropped}");
        s.panel.refuse(super::assistant::KEYS_DROPPED);
    }
}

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

// Columns, rows, glyph pitch and top inset. Reserve exactly the padding the
// local renderer paints. Fall back to square terminal cells in small windows.
fn grid(w: usize, h: usize, cell: usize) -> (usize, usize, usize, usize, usize) {
    #[cfg(target_os = "uefi")]
    if super::local_assistant::enabled() && w >= 32 + 30 * 13 && h >= 24 + 10 * 21 {
        return ((w - 32) / 13, (h - 24) / 21, 13, 21, 12);
    }
    (w / cell, h / cell, cell, cell, 0)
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
    start_transport();
    service();
    Some(win)
}

/// The construction half of [`open`]: the window, its state and its first
/// paint, with no transport start.
fn open_without_transport(rect: Rect) -> Option<WinId> {
    if let Some(s) = state() {
        return Some(s.win);
    }
    // Estimate before taking ownership. The initializer below checks the
    // actual themed client dimensions while the window is still unpublished.
    let cell = session_cell();
    let client = wm::client_rect(rect);
    let (cols, rows, ..) = grid(client.w as usize, client.h as usize, cell);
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
    let title = TITLE;
    #[cfg(target_os = "uefi")]
    let title = if super::local_assistant::enabled() {
        "Assistant  /  Local chat"
    } else {
        title
    };
    let (win, (panel, metrics)) = match wm::create_window_initialized(title, rect, |surface| {
        let (cols, rows, cw, ch, inset) = grid(surface.width(), surface.height(), cell);
        if cols < MIN_COLS || rows < MIN_ROWS {
            return Err(wm::WmError::InvalidRect);
        }
        let need = panel_bytes(cols, rows) + SLACK;
        let free = crate::mm::heap::size_bytes().saturating_sub(crate::mm::heap::used_bytes());
        if free < need {
            return Err(wm::WmError::OutOfMemory);
        }
        let mut panel = Assistant::try_new(cols, rows).ok_or(wm::WmError::OutOfMemory)?;
        #[cfg(target_os = "uefi")]
        if super::local_assistant::enabled() {
            panel.use_local_chat();
        }
        // A new panel has no transcript or input. Its first render uses only
        // the reserved grids, static labels and the unpublished surface.
        if !panel.render(surface, cw, ch).full {
            return Err(wm::WmError::InvalidRect);
        }
        Ok((panel, (cw, ch, inset)))
    }) {
        Ok(prepared) => prepared,
        Err(_) => {
            crate::kprintln!("[DESKTOP] assistant skipped: window or panel preparation refused");
            return None;
        }
    };
    // Publication and focus happened only after the complete first paint.
    // Moving these owned values into the static performs no allocation.
    // SAFETY: see StateCell.
    unsafe {
        *STATE.0.get() = Some(State {
            win,
            panel,
            metrics,
            pending: Vec::new(),
            #[cfg(target_os = "uefi")]
            local: super::local_assistant::Link::for_window(),
        });
    }
    Some(win)
}

/// Paint the panel into its window surface and mark the rows that changed.
///
/// Construction paints the initial surface before publication. This helper
/// repaints the published window during [`service`] when its panel changes.
fn render(s: &mut State, win: WinId) {
    let Some(client) = wm::window_client_rect(win) else {
        return;
    };
    let (cw, ch, inset) = s.metrics;
    let Some(damage) = wm::with_window_surface(win, |surface| {
        s.panel.render(surface, cw, ch)
    }) else {
        return;
    };
    let dirty = sync_for(win).damage_dirty;
    if dirty || damage.full {
        #[cfg(target_os = "uefi")]
        if damage.full {
            sync_for(win).motion_dirty = true;
        }
        let damaged = wm::damage_window(win);
        sync_for(win).damage_dirty = !damaged;
        return;
    }
    for &row in damage.rows() {
        if !wm::damage_window_rect(
            win,
            Rect::new(0, (inset + row as usize * ch) as i32, client.w, ch as u32),
        ) {
            sync_for(win).damage_dirty = true;
            return;
        }
    }
}

/// [`open`] without the transport start: the construction half the session's
/// boot attempt uses.
///
/// The window, its state and its first paint are exactly `open`'s — the
/// initial composite is unchanged — but the bridge transport is **not**
/// started. Boot defers the start until the first present has committed
/// (first-present rollback design, item 3), so a failed attempt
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
    // Local mode owns COM2. Starting the demo helper here would spawn three
    // unrelated processes and echo their loader output into the user's shell.
    #[cfg(target_os = "uefi")]
    if super::local_assistant::enabled() { return; }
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
/// (review MUST 2). The caller must surface that refusal.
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

/// Called only from the onboard simulation on the desktop thread, after
/// the panel update and before the same present. A failed secondary paint
/// is retried without withholding controller progress or a primary frame.
#[cfg(target_os = "uefi")]
pub(super) fn show_motion(frame: Option<super::robot_packet::Frame>, changed: bool) {
    let Some(s) = state() else { return };
    if s.local.is_none() || s.metrics != (13, 21, 12) {
        return;
    }
    let win = s.win;
    if !changed && !sync_for(win).motion_dirty {
        return;
    }
    let (_, rows) = s.panel.size();
    let area = wm::with_window_surface(win, |surface| {
        super::robot_paint::motion_line(surface, rows, frame)
    });
    let retry = match area {
        Some(Some(rect)) => !wm::damage_window_rect(win, rect),
        Some(None) => false,
        None => true,
    };
    sync_for(win).motion_dirty = retry;
}

/// Local mode never sends user text to the demonstration model. A single
/// request can be on COM2 at a time. The existing bounded queue preserves
/// order while inference runs, and dropping the window drops its channel.
#[cfg(target_os = "uefi")]
fn service_local(s: &mut State) {
    let Some(link) = s.local.as_mut() else { return };
    if link.idle() && !s.pending.is_empty() {
        let request = s.pending.remove(0);
        if let Err(reason) = link.send(request.req_id, &request.text) {
            let _ = s.panel.fail_request(request.req_id, reason);
        }
    }
    if let Some(delivery) = link.poll() {
        let req_id = delivery.req;
        match delivery.result {
            Ok(text) => {
                if !s.panel.local_answer(req_id, text, delivery.preview) {
                    let _ = s.panel.fail_request(req_id, "Unable to display local reply");
                }
            }
            Err(reason) => { let _ = s.panel.fail_request(req_id, reason); }
        }
    }
    s.panel.set_contact(link.contact());
}

// Give the opt-in Assistant editing keys that do not produce shell bytes.
// Handle Escape here, before handing another queued question to the link.
#[cfg(target_os = "uefi")]
fn local_key(s: &mut State, event: aios_ps2kbd::KeyEvent) -> bool {
    use super::assistant::Edit;
    use aios_ps2kbd::{Action,Key};
    let Some(link)=s.local.as_mut() else {return false;};
    if event.action==Action::Release || event.mods.alt {return false;}
    if event.key==Key::Esc && !event.mods.ctrl && !event.mods.shift {
        if event.action==Action::Press {
            if let Some(id)=link.stop(){
                s.panel.fail_request(id,"Reply stopped.");
            }
            for queued in s.pending.drain(..) {
                s.panel.fail_request(queued.req_id,"Stopped before sending.");
            }
        }
        return true;
    }
    let edit=match (event.mods.ctrl,event.mods.shift,event.key) {
        (true,false,Key::U)=>Edit::Clear,
        (false,false,Key::Up)=>Edit::Older, (false,false,Key::Down)=>Edit::Newer,
        (false,false,Key::Left)=>Edit::Left, (false,false,Key::Right)=>Edit::Right,
        (false,false,Key::Home)=>Edit::Home, (false,false,Key::End)=>Edit::End,
        (false,false,Key::Delete)=>Edit::Delete,
        _=>return false,
    };
    s.panel.edit_prompt(edit);
    true
}

// Shared with the host fixture so it exercises this exact service order.
include!("assistant_window_service.rs");

/// Submit `prompt` as if it had been typed. Returns its `req_id`.
pub fn say(prompt: &str) -> Option<u64> {
    let s = state()?;
    let prepared = super::assistant::admission::queued_text(
        &mut s.pending, MAX_PENDING, prompt, &mut super::assistant::admission::HeapReserve,
    );
    let Ok(text) = prepared else {
        s.panel.refuse(super::assistant::QUEUE_REFUSED);
        return None;
    };
    let req_id = s.panel.try_submit(prompt).ok()?;
    if s.pending.len() >= MAX_PENDING {
        drop_oldest(s);
    }
    s.pending.push(Pending {
        text,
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
///
/// Returns false when `destroy_window` refuses. The window is still in the
/// compositor, so the id and the transport stay. A later close retries, and
/// [`open`] will not create a second window over this one. Returns true when
/// there was no window, or the destroy removed it: that path stops the
/// transport and clears the state.
pub fn close() -> bool {
    if let Some(s) = state() {
        if !wm::destroy_window(s.win) {
            return false;
        }
    }
    super::llm_bridge_glue::stop();
    // SAFETY: see StateCell.
    unsafe {
        *STATE.0.get() = None;
    }
    reset_sync();
    true
}

#[cfg(test)]
mod tests {
    use super::super::llm_bridge_glue;
    use super::super::wm::{self, Rect};

    struct Cleanup;

    impl Drop for Cleanup {
        fn drop(&mut self) {
            release_desktop();
        }
    }

    fn release_desktop() {
        // SAFETY: this test holds the desktop lock and is the only user of the cell.
        unsafe {
            *super::STATE.0.get() = None;
        }
        super::reset_sync();
        let _ = wm::dispose_owned();
        llm_bridge_glue::reset();
    }

    fn screen() -> wm::ScreenInfo {
        wm::ScreenInfo::new(1280, 800, aios_text_render::PixelFormat::GOP_BGR)
    }

    struct LimitedPixels {
        live: core::sync::atomic::AtomicUsize,
        limit: core::sync::atomic::AtomicUsize,
        frees: core::sync::atomic::AtomicUsize,
    }

    impl LimitedPixels {
        const fn new(limit: usize) -> Self {
            Self {
                live: core::sync::atomic::AtomicUsize::new(0),
                limit: core::sync::atomic::AtomicUsize::new(limit),
                frees: core::sync::atomic::AtomicUsize::new(0),
            }
        }
    }

    impl wm::PixelAllocator for LimitedPixels {
        fn alloc(&self, words: usize) -> Option<wm::PixelBuf> {
            let live = self.live.load(core::sync::atomic::Ordering::Relaxed);
            if live + words > self.limit.load(core::sync::atomic::Ordering::Relaxed) {
                return None;
            }
            let buf = wm::PixelAllocator::alloc(&wm::HEAP_PIXELS, words)?;
            self.live.fetch_add(words, core::sync::atomic::Ordering::Relaxed);
            Some(buf)
        }

        unsafe fn free(&self, buf: wm::PixelBuf) {
            self.live.fetch_sub(buf.words(), core::sync::atomic::Ordering::Relaxed);
            self.frees.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            wm::PixelAllocator::free(&wm::HEAP_PIXELS, buf);
        }
    }

    #[test]
    fn assistant_surface_refusal_preserves_focus_state_and_retry() {
        use core::sync::atomic::Ordering::Relaxed;
        static PIXELS: LimitedPixels = LimitedPixels::new(usize::MAX);
        let lock = super::super::host_lock();
        let cleanup = Cleanup;
        release_desktop();
        wm::init_with_ownership(screen(), &PIXELS).expect("compositor");
        let terminal = wm::create_window("terminal", Rect::new(0, 0, 100, 80))
            .expect("terminal");
        let live = PIXELS.live.load(Relaxed);
        PIXELS.limit.store(live, Relaxed);
        assert!(super::open_deferred(Rect::new(80, 40, 640, 480)).is_none());
        assert!(super::win().is_none());
        assert!(!super::created_by_last_open());
        assert_eq!(wm::window_count(), 1);
        assert_eq!(wm::focused(), Some(terminal));
        assert_eq!(PIXELS.live.load(Relaxed), live);
        assert_eq!(llm_bridge_glue::starts(), 0);
        PIXELS.limit.store(usize::MAX, Relaxed);
        let assistant = super::open_deferred(Rect::new(80, 40, 640, 480)).expect("retry");
        assert_eq!(assistant.0, terminal.0 + 1, "refusal did not consume an id");
        assert!(super::created_by_last_open());
        assert_eq!(wm::window_count(), 2);
        assert_eq!(wm::focused(), Some(assistant));
        drop(cleanup);
        assert_eq!(PIXELS.live.load(Relaxed), 0);
        drop(lock);
    }

    #[test]
    fn panel_capacity_refusal_returns_unpublished_surface_and_keeps_id() {
        use core::sync::atomic::Ordering::Relaxed;
        static PIXELS: LimitedPixels = LimitedPixels::new(usize::MAX);
        let mut c = wm::Compositor::new_with(screen(), &PIXELS).expect("compositor");
        let terminal = c.create_window("terminal", Rect::new(0, 0, 100, 80)).expect("terminal");
        let live = PIXELS.live.load(Relaxed);
        let frees = PIXELS.frees.load(Relaxed);
        let failed = c.create_window_initialized(
            "assistant", Rect::new(80, 40, 640, 480), wm::WindowKind::Frame,
            |_| super::Assistant::try_new(usize::MAX, 1).ok_or(wm::WmError::OutOfMemory),
        );
        assert!(matches!(failed, Err(wm::WmError::OutOfMemory)));
        assert_eq!(c.window_count(), 1);
        assert_eq!(c.focused(), Some(terminal));
        assert_eq!(PIXELS.live.load(Relaxed), live);
        assert_eq!(PIXELS.frees.load(Relaxed), frees + 1);
        let next = c.create_window("retry", Rect::new(80, 40, 640, 480)).expect("retry");
        assert_eq!(next.0, terminal.0 + 1);
        c.dispose();
        assert_eq!(PIXELS.live.load(Relaxed), 0);
    }

    #[test]
    fn actual_client_refusal_needs_no_destroy_and_first_paint_is_complete() {
        let mut c = wm::Compositor::new(screen()).expect("compositor");
        assert!(c.set_title_bar_height(wm::MAX_TITLE_BAR_H));
        // Default-height prediction fits; the real themed client has five rows.
        let height = wm::MAX_TITLE_BAR_H + 2 * wm::BORDER + 5 * super::CELL as i32;
        let rect = Rect::new(0, 0, 240, height as u32);
        assert!(wm::client_rect(rect).h as usize / super::CELL >= super::MIN_ROWS);
        let refused = c.create_window_initialized("assistant", rect, wm::WindowKind::Frame, |surface| {
            let rows = surface.height() / super::CELL;
            assert_eq!(rows, 5);
            if rows < super::MIN_ROWS {
                return Err(wm::WmError::InvalidRect);
            }
            Ok(())
        });
        assert!(matches!(refused, Err(wm::WmError::InvalidRect)));
        assert_eq!(c.window_count(), 0);
        assert_eq!(c.focused(), None);
        let (id, mut panel) = c.create_window_initialized(
            "assistant", Rect::new(0, 0, 240, 240), wm::WindowKind::Frame,
            |surface| {
                let mut panel = super::Assistant::try_new(surface.width() / 8, surface.height() / 8)
                    .ok_or(wm::WmError::OutOfMemory)?;
                assert!(panel.render(surface, 8, 8).full);
                Ok(panel)
            },
        ).expect("painted window");
        assert_eq!(id.0, 1, "geometry refusal did not publish or spend an id");
        assert_eq!(c.focused(), Some(id));
        let damage = c.with_window_surface(id, |surface| panel.render(surface, 8, 8))
            .expect("published surface");
        assert!(damage.is_empty(), "the first paint was already complete");
        c.dispose();
    }

    #[test]
    fn assistant_close_keeps_transport_and_id_until_destroy_succeeds() {
        // Lock first, cleanup second, so a panic still disposes while the lock is held.
        let lock = super::super::host_lock();
        let cleanup = Cleanup;
        release_desktop();
        wm::init(screen()).expect("compositor");
        let rect = Rect::new(80, 40, 640, 480);
        let id = super::open(rect).expect("assistant window");
        assert_eq!(wm::window_count(), 1);
        assert_eq!(super::win(), Some(id));
        assert_eq!(llm_bridge_glue::starts(), 1, "open brings the transport up");
        assert_eq!(llm_bridge_glue::stops(), 0);

        let mut ran = false;
        let mut kept = false;
        wm::compose_and_present(|_, _, _| {
            ran = true;
            kept = !super::close() && super::win() == Some(id);
            0
        });
        assert!(ran, "the blit ran while the compositor borrow was held");
        assert!(kept, "a refused close keeps the id and returns false");
        assert_eq!(llm_bridge_glue::stops(), 0, "a refused close does not stop the transport");
        assert_eq!(llm_bridge_glue::starts(), 1);
        assert_eq!(wm::window_count(), 1);
        assert!(wm::window_rect(id).is_some());

        let again = super::open(rect).expect("the same window");
        assert_eq!(again, id, "open does not create a second assistant");
        assert_eq!(wm::window_count(), 1);
        assert_eq!(llm_bridge_glue::stops(), 0, "the transport is still up");
        assert_eq!(llm_bridge_glue::starts(), 2, "opening the live window calls start again");

        assert!(super::close(), "outside the borrow the same id is removed");
        assert!(super::win().is_none(), "a successful close clears the id");
        assert_eq!(wm::window_count(), 0);
        assert!(wm::window_rect(id).is_none());
        assert_eq!(llm_bridge_glue::stops(), 1, "a successful close stops the transport");

        let fresh = super::open(rect).expect("a new assistant");
        assert_ne!(fresh, id);
        assert_eq!(super::win(), Some(fresh));
        assert_eq!(wm::window_count(), 1);
        assert!(wm::window_rect(fresh).is_some());
        assert_eq!(llm_bridge_glue::stops(), 1);
        drop(cleanup);
        drop(lock);
    }
}
