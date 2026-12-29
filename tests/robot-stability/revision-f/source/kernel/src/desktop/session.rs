//! DESKTOP-3 — the desktop session: wallpaper, top bar, a terminal window
//! that hosts the shell, and a system-info window.
//!
//! The session is built entirely on the window-manager API
//! ([`super::wm`]) plus the data provider ([`super::info`]), so nothing here
//! touches the framebuffer directly; the glue ([`super::compositor`]) does
//! the blit. Where the windows go is [`super::layout`]'s decision, what they
//! look like is [`super::look`]'s, and what they show is
//! [`super::topbar`]/[`super::termwin`]/[`super::sysinfo`]'s — this module is
//! the wiring.
//!
//! ## Boot
//!
//! Whoever owns the boot hook calls [`boot`] once the framebuffer is mapped.
//! It brings the compositor up from the GOP descriptor, applies the look,
//! creates the three windows, paints their first content, focuses the
//! terminal, retries a failed first present a few times, and prints
//! [`READY_MARKER`] only after a complete transfer, so a smoke test can wait
//! for it. Every step can refuse: with no framebuffer, an
//! unsupported format, or a screen too small for the layout, [`boot`] returns
//! `false` having changed nothing that matters, and the boot falls back to
//! the serial console exactly as before. A failure *after* the compositor is
//! up is transactional instead: [`rollback`] returns the windows, the
//! assistant and the compositor this attempt took — and only those — so the
//! next attempt starts from a clean slate and a preexisting compositor,
//! assistant or transport is preserved exactly.
//!
//! ## Hosting the shell
//!
//! The shell already has a line editor and a mirrored output stream; the
//! session gives both a window instead of the whole screen. `input` dispatches
//! its `fb_*` calls here when [`is_running`], so `prompt`, `insert`,
//! `backspace`, `newline` and [`service`] are the window's counterparts of the
//! framebuffer console's, and the shell code is unchanged.
//!
//! Keys come from the focused window's queue ([`poll_key`]). Until the unified
//! input queue lands, `input::poll_shell_byte` asks here first and falls back
//! to the i8042 poll, so the desktop is typable on a machine whose keyboard
//! driver exists and a mouse whose driver does not.
//!
//! ## Threads
//!
//! One owner: the shell thread on the BSP, the same thread that owns
//! `input::fb`'s console. Nothing here is IRQ-safe, nothing takes a lock, and
//! nothing logs while the framebuffer lock is held ([`boot`] prints its marker
//! after [`super::compositor::present`] has returned).

use core::cell::UnsafeCell;

use aios_ps2kbd::Damage;

use super::compositor;
use super::info;
use super::launcher::{self, Action, Entry};
use super::layout::{self, TermGrid};
use super::look::Look;
use super::sysinfo;
use super::topbar::{self, BarData};
use super::wm::{self, Rect, WinId, WindowKind};

/// Serial line printed once the first desktop frame has been presented.
pub const READY_MARKER: &str = "[DESKTOP:READY]";

/// How many times [`boot`] calls [`super::compositor::present`] for the first
/// frame.
///
/// `present` returns 0 for a zero, partial, or refused blit, and that path
/// keeps the full damage, so the next call can finish the same frame. There
/// is no sleep between tries: this runs on the BSP before the shell, and a
/// wait would stall boot. Three tries is the whole recovery. What remains
/// after that is the serial console.
pub const FIRST_PRESENT_ATTEMPTS: u32 = 3;

/// Height of the top bar, in pixels.
pub use super::look::BAR_H;
/// Gap between the bar and the windows below it, and between two windows.
pub use super::look::GAP;

#[derive(Clone, Copy)]
enum BarNotice {
    Terminal(wm::WmError),
    AssistantUnavailable,
    AssistantNoRoom,
    AssistantRefused,
    Menu(wm::WmError),
}

struct Session {
    running: bool,
    bar: WinId,
    term: WinId,
    info: WinId,
    #[cfg(target_os = "uefi")]
    robot: super::robot_view::Panel,
    /// The launcher's menu window while the menu is up.
    menu: WinId,
    win: TermGrid,
    look: Look,
    /// The launcher's model: whether the menu is up, and what a key means.
    launcher: launcher::Launcher,
    last_refresh: u64,
    last_data: BarData,
    /// A launcher/terminal/assistant refusal owns the bar until a successful retry.
    bar_notice: Option<BarNotice>,
    /// Retry a refused bar borrow from service without spinning or allocating.
    bar_notice_dirty: bool,
    /// Retry a refused top-bar refresh paint or damage call from service.
    bar_refresh_dirty: bool,
    /// Retry a refused sysinfo refresh paint or damage call from service.
    info_refresh_dirty: bool,
    /// Retry a refused terminal surface borrow or damage call from service.
    term_dirty: bool,
    /// Where the terminal's cursor was before the last edit, so its old cell
    /// is repainted along with the new one.
    last_cursor: (usize, usize),
    /// Last reported overflow count for the active terminal window's key queue,
    /// so desktop key drops are reported once per advance instead of silently lost.
    term_dropped_keys: u32,
    /// Set when a rollback could not return everything its attempt took.
    /// Terminal: a later attempt would adopt a compositor whose owner is
    /// unknown, so the desktop stays down and the serial console carries on.
    rollback_incomplete: bool,
    /// Whether the framebuffer may be taken over once this session is not
    /// running: the shell's fallback console starts only when no compositor
    /// owns the screen. Recorded explicitly by the boot and rollback paths,
    /// never inferred from [`is_running`] or `wm::is_ready` (which also
    /// answers false while another entry holds the compositor borrow).
    fb_takeover: bool,
}

struct SessionCell(UnsafeCell<Session>);

// Shell thread only, exactly like `input::fb`'s console: the mirror it drains
// is synchronized separately, and nothing here is reachable from an IRQ.
unsafe impl Sync for SessionCell {}

static SESSION: SessionCell = SessionCell(UnsafeCell::new(Session {
    running: false,
    bar: WinId::INVALID,
    term: WinId::INVALID,
    info: WinId::INVALID,
    #[cfg(target_os = "uefi")]
    robot: super::robot_view::Panel::new(),
    menu: WinId::INVALID,
    win: TermGrid::new(),
    look: Look::DEFAULT,
    launcher: launcher::Launcher::new(),
    last_refresh: 0,
    last_data: BarData::UNAVAILABLE,
    bar_notice: None,
    bar_notice_dirty: false,
    bar_refresh_dirty: false,
    info_refresh_dirty: false,
    term_dirty: false,
    last_cursor: (0, 0),
    term_dropped_keys: 0,
    rollback_incomplete: false,
    fb_takeover: true,
}));

fn session() -> &'static mut Session {
    // SAFETY: see SessionCell; the only writer is the shell thread.
    unsafe { &mut *SESSION.0.get() }
}

fn now_tsc() -> u64 {
    crate::arch::x86_64::apic::rdtsc()
}

/// TSC ticks in one refresh interval. An uncalibrated TSC reports 0, and the
/// session then never refreshes on a timer rather than refreshing on every
/// pass of a loop that spins.
fn refresh_ticks() -> u64 {
    let hz = crate::arch::x86_64::apic::tsc_hz();
    #[cfg(target_os = "uefi")]
    if hz != 0 && super::local_assistant::enabled() {
        return (hz / 5).max(1);
    }
    if hz == 0 {
        u64::MAX
    } else {
        hz
    }
}

/// The provider's snapshot as the bar and the info window take it.
fn bar_data(snapshot: &info::SystemInfo) -> BarData {
    BarData {
        clock: snapshot.clock.map(|c| (c.hour, c.minute, c.second)),
        uptime_secs: snapshot.uptime_secs,
        cpu_online: snapshot.cpu_online,
        cpu_total: snapshot.cpu_total,
        mem_used_kb: snapshot.mem_used_kb,
        mem_total_kb: snapshot.mem_total_kb,
    }
}

fn rect(r: (i32, i32, u32, u32)) -> Rect {
    Rect::new(r.0, r.1, r.2, r.3)
}

/// Heap bytes the desktop needs before it can open its windows.
///
/// Since step (b) the back buffer and every client surface come from the page
/// allocator, so **nothing here scales with the screen** any more: this used to
/// be the back buffer plus three client surfaces at four bytes a pixel, which
/// is what forced the heap to 16 MiB. What is left is the compositor's own
/// bookkeeping — the window table (at most `MAX_WINDOWS` entries), one
/// truncated title each, the fixed key rings — and the launcher's model, so a
/// fixed allowance is the honest shape rather than a formula over pixels.
///
/// The assistant's transcript budget is heap, so it is reserved here; its
/// panel grids are not, because that window measures the heap itself when it
/// opens and skips itself rather than take the last page.
const HEAP_NEED_FIXED: usize = 64 * 1024 + super::assistant::MAX_TRANSCRIPT_BYTES;

/// Heap bytes the desktop needs. See [`HEAP_NEED_FIXED`].
fn heap_need() -> usize {
    HEAP_NEED_FIXED
}

/// Heap bytes left for the shell once the desktop has its surfaces. The shell
/// itself needs little — a line buffer and the odd `String` — but a desktop
/// that took the last page would break the commands it hosts.
const HEAP_SLACK: usize = 256 * 1024;

fn bar_notice_text(notice: BarNotice) -> &'static str {
    match notice {
        BarNotice::Terminal(wm::WmError::NotInitialised) => {
            "Terminal refused: window manager unavailable; Tab, 1 retries"
        }
        BarNotice::Terminal(wm::WmError::AlreadyInitialised) => {
            "Terminal refused: another compositor; Tab, 1 retries"
        }
        BarNotice::Terminal(wm::WmError::TooManyWindows) => {
            "Terminal refused: window limit; Tab, 1 retries"
        }
        BarNotice::Terminal(wm::WmError::InvalidRect) => {
            "Terminal refused: window geometry; Tab, 1 retries"
        }
        BarNotice::Terminal(wm::WmError::ScreenTooLarge) => {
            "Terminal refused: screen geometry; Tab, 1 retries"
        }
        BarNotice::Terminal(wm::WmError::OutOfMemory) => {
            "Terminal refused: out of memory; Tab, 1 retries"
        }
        BarNotice::Terminal(wm::WmError::Busy) => {
            "Terminal refused: window manager busy; Tab, 1 retries"
        }
        BarNotice::AssistantUnavailable => {
            "Assistant refused: window manager unavailable; Tab, 2 retries"
        }
        BarNotice::AssistantNoRoom => "Assistant refused: no room on this screen",
        BarNotice::AssistantRefused => "Assistant refused: could not open; Tab, 2 retries",
        BarNotice::Menu(wm::WmError::NotInitialised) => {
            "Launcher refused: window manager unavailable; Tab retries"
        }
        BarNotice::Menu(wm::WmError::AlreadyInitialised) => {
            "Launcher refused: another compositor; Tab retries"
        }
        BarNotice::Menu(wm::WmError::TooManyWindows) => {
            "Launcher refused: window limit; Tab retries"
        }
        BarNotice::Menu(wm::WmError::InvalidRect) => {
            "Launcher refused: window geometry; Tab retries"
        }
        BarNotice::Menu(wm::WmError::ScreenTooLarge) => {
            "Launcher refused: screen geometry; Tab retries"
        }
        BarNotice::Menu(wm::WmError::OutOfMemory) => {
            "Launcher refused: out of memory; Tab retries"
        }
        BarNotice::Menu(wm::WmError::Busy) => "Launcher refused: window manager busy; Tab retries",
    }
}

fn paint_bar(s: &Session, data: &BarData) -> bool {
    if !s.running && !wm::begin_initial_paint(report_initial_refusal) {
        check_initial_paint(s, false, layout::BAR_TITLE);
        return false;
    }
    let look = s.look;
    let painted = wm::with_window_surface(s.bar, |surface| {
        let Some(notice) = s.bar_notice else {
            topbar::paint(surface, data, &look);
            return;
        };
        let text = bar_notice_text(notice);
        let (w, h) = (surface.width(), surface.height());
        let scale = if super::look::text_width(text, 2) + 2 * topbar::PAD_X <= w
            && 2 * super::look::GLYPH_PX <= h
        {
            2
        } else {
            1
        };
        let background = look.bar_bg.to_pixel(surface.format());
        surface.fill_rect(0, 0, w, h, background);
        super::look::draw_text(
            surface, topbar::PAD_X, h.saturating_sub(super::look::GLYPH_PX * scale) / 2,
            text, look.bar_fg, scale,
        );
    }).is_some();
    check_initial_paint(s, painted, layout::BAR_TITLE);
    painted
}

fn check_initial_paint(s: &Session, painted: bool, title: &str) {
    if !s.running && !painted {
        wm::refuse_initial_paint();
        crate::kprintln!("[DESKTOP] the {} window paint was refused; rolling back", title);
    }
}

/// Registered with the window manager outside the fixture-extracted boot body.
/// The window manager calls this once per refused initial step, with its borrow
/// released, when a refused initial focus, cursor-visibility, or damage call
/// blocks presentation. No session borrow is needed here.
fn report_initial_refusal(kind: wm::InitialRefusal) {
    match kind {
        wm::InitialRefusal::Focus => {
            crate::kprintln!(
                "[DESKTOP] the {} window focus was refused; rolling back",
                layout::TERM_TITLE
            );
        }
        wm::InitialRefusal::Cursor => {
            crate::kprintln!(
                "[DESKTOP] first-frame cursor visibility was refused; rolling back"
            );
        }
        wm::InitialRefusal::Damage => {
            crate::kprintln!(
                "[DESKTOP] first-frame damage for {} / {} / {} was refused; rolling back",
                layout::BAR_TITLE, layout::TERM_TITLE, layout::INFO_TITLE
            );
        }
    }
}

fn repaint_bar_notice(s: &mut Session) {
    if !s.bar.is_valid() {
        s.bar_notice_dirty = false;
        return;
    }
    s.bar_notice_dirty = !paint_bar(s, &s.last_data)
        || (s.bar_notice.is_some() && !wm::raise(s.bar));
    if !s.bar_notice_dirty && s.bar_notice.is_some()
        && s.menu.is_valid() && s.launcher.is_open()
    {
        // A retry menu opened before this deferred paint must remain the top
        // popup, otherwise reconciliation would dismiss it on the next key.
        s.bar_notice_dirty = !wm::raise(s.menu);
    }
    if !s.bar_notice_dirty {
        s.bar_notice_dirty = !wm::damage_window(s.bar);
    }
    if !s.bar_notice_dirty {
        s.bar_refresh_dirty = false;
    }
}

fn paint_term(s: &mut Session) {
    if !s.term.is_valid() {
        s.term_dirty = false;
        return;
    }
    let look = s.look;
    let painted = wm::with_window_surface(s.term, |surface| {
        s.win.render(surface, &look);
    }).is_some();
    check_initial_paint(s, painted, layout::TERM_TITLE);
    if painted {
        s.last_cursor = s.win.cursor();
        s.term_dirty = false;
    } else if s.running {
        s.term_dirty = true;
    }
}

fn paint_info(s: &Session, data: &BarData) -> bool {
    let look = s.look;
    let painted = wm::with_window_surface(s.info, |surface| {
        sysinfo::paint(surface, data, &look);
        #[cfg(target_os = "uefi")]
        s.robot.draw(surface);
    }).is_some();
    check_initial_paint(s, painted, layout::INFO_TITLE);
    painted
}

// Only the values above the retained camera have changed. A full repaint
// remains mandatory for startup, theme changes and every uncertain baseline.
#[cfg(target_os = "uefi")]
fn refresh_retained_info(s: &mut Session) -> Option<bool> {
    if super::robot_view::BASE != sysinfo::WIDE_H {
        return None;
    }
    let live = s.robot.lab.header_feed()?;
    let client = wm::window_client_rect(s.info)?;
    let result = s.robot.stage_header(
        client,
        Some(live),
        |rect| wm::damage_window_rect(s.info, rect),
        || wm::with_window_surface(s.info, |surface| {
            surface.width() == client.w as usize && surface.height() == client.h as usize
                && sysinfo::paint_header(surface, &s.last_data, &s.look)
        }) == Some(true),
    );
    if result == Some(true) {
        s.robot.lab.header_staged();
    }
    result
}

fn repaint_refresh(s: &mut Session) {
    if s.bar_refresh_dirty && !s.bar_notice_dirty {
        if !s.bar.is_valid() {
            s.bar_refresh_dirty = false;
        } else {
            s.bar_refresh_dirty = !(paint_bar(s, &s.last_data) && wm::damage_window(s.bar));
        }
    }
    if s.info_refresh_dirty {
        if !s.info.is_valid() {
            s.info_refresh_dirty = false;
        } else {
            #[cfg(target_os = "uefi")]
            if let Some(staged) = refresh_retained_info(s) {
                s.info_refresh_dirty = !staged;
                return;
            }
            s.info_refresh_dirty = !(paint_info(s, &s.last_data) && wm::damage_window(s.info));
        }
    }
}

fn repaint_term(s: &mut Session) {
    if !s.term.is_valid() {
        s.term_dirty = false;
        return;
    }
    paint_term(s);
    if !s.term_dirty && !wm::damage_window(s.term) {
        s.term_dirty = true;
    }
}

fn cursor_cell_damage(pos: (usize, usize)) -> Damage {
    if pos.0 < layout::TERM_COLS && pos.1 < layout::TERM_ROWS {
        Damage::cell(pos.0, pos.1)
    } else {
        Damage::none()
    }
}

/// Repaint what an edit changed into the terminal window's client surface and
/// mark exactly that rectangle damaged.
///
/// The rasterizing is not optional: the compositor repaints a window from its
/// client buffer, so damage without new pixels in that buffer would show the
/// frame from before the edit. A damage the grid cannot express as a rectangle
/// (a client too small for a grid) damages the whole window rather than
/// nothing. Cursor-only moves (such as a non-scrolling newline or tab) still
/// move the visible underline, and any refused surface borrow or damage call
/// latches `term_dirty` so the next service or edit repaints the whole grid.
fn damage_term(s: &mut Session, dmg: Damage) {
    if !s.term.is_valid() {
        s.term_dirty = false;
        return;
    }
    if s.term_dirty {
        repaint_term(s);
        return;
    }
    let cursor = s.win.cursor();
    let last_cursor = s.last_cursor;
    let dmg = if dmg.is_empty() {
        if cursor == last_cursor {
            return;
        }
        let moved = cursor_cell_damage(last_cursor).union(cursor_cell_damage(cursor));
        if moved.is_empty() {
            s.last_cursor = cursor;
            return;
        }
        moved
    } else {
        dmg
    };
    let look = s.look;
    let mut rect = None;
    let painted = wm::with_window_surface(s.term, |surface| {
        rect = s.win.repaint_damage(surface, &look, dmg, last_cursor);
    }).is_some();
    if !painted {
        s.term_dirty = true;
        return;
    }
    s.last_cursor = cursor;
    let damaged = match rect {
        Some((x, y, w, h)) => {
            wm::damage_window_rect(s.term, Rect::new(x as i32, y as i32, w as u32, h as u32))
        }
        None => wm::damage_window(s.term),
    };
    if !damaged {
        s.term_dirty = true;
    }
}

/// Build the session and paint the first frame.
///
/// What one [`boot`] attempt owns, so a failure after ownership begins returns
/// exactly what this attempt took and preserves everything that existed before
/// it.
struct Attempt {
    /// Whether this attempt installed the compositor.
    compositor: wm::Startup,
    /// The windows this attempt created, in creation order; `WinId::INVALID`
    /// where the attempt failed before creating that one.
    windows: [WinId; 3],
    /// Whether this attempt created the assistant window (as opposed to
    /// adopting the one an earlier open left behind).
    assistant: bool,
}

/// Return everything `guard` says this attempt took, through the one rollback
/// path every post-ownership failure shares.
///
/// The release order is ownership, deepest first: the assistant window, then
/// this attempt's windows, then the compositor itself — and only when this
/// attempt installed it. A compositor that existed before the attempt belongs
/// to whoever installed it, and [`boot`] refuses to adopt one at all.
///
/// A refused assistant dispose stops the release outright: its window is
/// still out there, so nothing below may free the compositor that hosts it —
/// that refusal used to be recorded and then the compositor was freed anyway.
/// A refused ordinary window does not stop the window loop: the rest of this
/// attempt's windows are still reclaimed, and only the compositor is then
/// kept, because a surviving window's surface is still inside it.
///
/// Either way the session fields end up naming exactly the windows that
/// exist: an actually reclaimed one is invalidated, a surviving one keeps its
/// id when the attempt already assigned it, and when the attempt failed
/// before the fields were assigned the compositor is the only thing still
/// holding a survivor.
///
/// Any refusal also sets `rollback_incomplete`, which makes the session
/// non-retryable: the alternative is a retry adopting a compositor whose
/// owner is unknown. `running` itself stays false.
///
/// A partial hardware blit cannot be undone: rollback returns the software
/// surfaces, and the framebuffer keeps whatever pixels the failed attempts
/// already transferred.
fn rollback(s: &mut Session, guard: &Attempt) {
    // The assistant first, while the compositor that hosts its window is
    // certainly still installed — and without stopping a transport: the boot
    // attempt never starts one (see [`boot`]), so there is nothing of its own
    // to stop and one that already existed must survive. `dispose_window`
    // keeps the window and its state on a refused destroy.
    if guard.assistant && super::assistant_window::dispose_window().is_err() {
        // The assistant keeps its id because its window survived, so the
        // compositor must stay too: freeing it would hand the session a
        // surface that no longer exists. Nothing below runs — every other
        // release would strand a live window the same way.
        incomplete(s, "the assistant window survived its rollback");
        return;
    }
    let mut stranded = false;
    // Reverse creation order, as before: the last window this attempt made is
    // the first one back.
    for idx in (0..guard.windows.len()).rev() {
        let win = guard.windows[idx];
        if win == WinId::INVALID {
            continue;
        }
        if !wm::destroy_window(win) {
            stranded = true;
            continue;
        }
        // Reclaimed, so the field no longer names a live window.
        match idx {
            0 => s.bar = WinId::INVALID,
            1 => s.term = WinId::INVALID,
            _ => s.info = WinId::INVALID,
        }
    }
    if stranded {
        // A surviving window still owns its surface inside the compositor:
        // same rule as the assistant above — the compositor stays.
        incomplete(s, "a window survived its rollback");
        return;
    }
    if guard.compositor == wm::Startup::New {
        if let Err(_) = wm::dispose_owned() {
            incomplete(s, "the compositor refused its disposal");
            return;
        }
    } else {
        // `boot` refuses to adopt one at all, so this arm is unreachable
        // from boot; a disposer that adopted nothing leaves the preexisting
        // compositor to its owner.
    }
    s.win.reset();
    // Every release succeeded and the attempt's compositor is gone, so nobody
    // owns the screen: the fallback console may take it.
    s.fb_takeover = true;
}

/// Record that this attempt could not return everything it took: one honest
/// line, and the session goes terminal — a retry would adopt the still-live
/// compositor whose owner is unknown.
fn incomplete(s: &mut Session, reason: &str) {
    crate::kprintln!(
        "[DESKTOP] rollback incomplete: {reason}; a surface may still be held; not retrying cleanly"
    );
    s.rollback_incomplete = true;
    // Something this attempt took is still out there, and it owns pixels on
    // the screen: the fallback console must not paint over it.
    s.fb_takeover = false;
}

/// Creates the wallpaper, the top bar and both windows, focuses the terminal
/// window, and prints [`READY_MARKER`] only after a complete first transfer.
/// A zero transfer is retried [`FIRST_PRESENT_ATTEMPTS`] times, with no sleep.
/// Returns `false` — leaving the framebuffer console untouched — when there
/// is no framebuffer, the compositor refuses the screen, or the screen is too
/// small for the layout. An exhausted first present returns `false` too, but
/// by then a partial blit may already have written pixels: the rollback
/// returns the software surfaces, not the framebuffer.
///
/// The attempt is transactional: from the compositor install onward, a
/// failure rolls back through one path ([`rollback`]) that returns the
/// windows, the assistant and the compositor this attempt took — and only
/// those — so a preexisting compositor, assistant or transport survives a
/// failed boot exactly as it was. The bridge transport starts only after a
/// committed first present, so a failed attempt never creates the helper and
/// projector processes it would otherwise have to stop.
pub fn boot() -> bool {
    let s = session();
    if s.running {
        return true;
    }
    // Who owned the framebuffer before this attempt, learned first so that
    // even a refusal below never leaves a stale answer behind: a compositor
    // an earlier boot stage installed (the self-test battery, whose release
    // can refuse) still owns the screen, and the fallback console must stay
    // on serial rather than paint over it. The exact predicate matters —
    // `wm::is_ready` is also false while another entry holds the borrow, so
    // it cannot answer this. This is the fast path only: the install's own
    // answer below is what settles ownership when the snapshot is stale (an
    // install that began after this probe finishes before it can be adopted).
    s.fb_takeover = !wm::compositor_installed();
    // Everything below is decided from the framebuffer descriptor *before* the
    // compositor allocates anything: a refusal has to leave the heap as it
    // found it, and the back buffer is the largest thing the desktop takes.
    let Some(desc) = crate::graphics::descriptor() else {
        return false;
    };
    #[cfg(target_os = "uefi")]
    let local = super::local_assistant::enabled();
    #[cfg(target_os = "uefi")]
    let chosen = if local {
        layout::chat_workspace(desc.width, desc.height)
    } else {
        layout::compute(desc.width, desc.height)
    };
    #[cfg(not(target_os = "uefi"))]
    let chosen = layout::compute(desc.width, desc.height);
    let Some(layout) = chosen else {
        crate::kprintln!(
            "[DESKTOP] no layout for a {}x{} screen; serial console only",
            desc.width,
            desc.height
        );
        return false;
    };
    // Refuse when the heap cannot hold the desktop and still leave the shell
    // room to work. The compositor would refuse a failed allocation anyway;
    // checking first means the framebuffer console is still the one console,
    // rather than a desktop that took the last megabyte.
    let free = crate::mm::heap::size_bytes().saturating_sub(crate::mm::heap::used_bytes());
    let need = heap_need().saturating_add(HEAP_SLACK);
    crate::kprintln!(
        "[DESKTOP] boot screen={}x{} cell={} heap free={} need={} peak_used={}",
        desc.width,
        desc.height,
        layout.cell,
        free,
        need,
        crate::mm::heap::peak_used_bytes()
    );
    if free < need {
        crate::kprintln!("[DESKTOP] heap cannot hold the desktop; serial console only");
        return false;
    }

    // A previous attempt that could not return everything it took leaves a
    // compositor whose owner is unknown; starting another one would adopt it
    // (which the check below refuses), so the desktop stays down.
    if s.rollback_incomplete {
        crate::kprintln!(
            "[DESKTOP] a previous rollback was incomplete; the desktop stays on the serial console"
        );
        return false;
    }

    // Ownership starts here, and a first session needs the exclusive one. A
    // compositor that already exists belongs to whoever installed it —
    // mutating another owner's theme, wallpaper, windows, focus or pointer,
    // and rolling that back, is exactly what this transaction must not do —
    // so an adopted compositor is refused before anything is touched.
    let compositor = match compositor::init_from_graphics() {
        Ok(ownership @ wm::Startup::New) => ownership,
        Ok(wm::Startup::Existing) => {
            crate::kprintln!("[DESKTOP] a compositor already exists; leaving it to its owner");
            // The answer is ownership, whatever the snapshot above saw: a
            // compositor exists and this attempt did not install it, so the
            // fallback console must not paint over it.
            s.fb_takeover = false;
            return false;
        }
        Err(reason) => {
            // The compositor's own reason, not a guess: a frame allocator that
            // cannot serve the back buffer is a memory failure, and the boot
            // log has to say so instead of blaming the screen.
            crate::kprintln!("[DESKTOP] {reason}; serial console only");
            // A refused install leaves the ownership question unanswerable —
            // the refusal covers both "no GOP framebuffer" (nothing to own)
            // and "a compositor for another screen is installed" (someone
            // owns it) — so the fallback stays serial, which is what this
            // path's own diagnostic already says. Boot is the only installer
            // that can run before the shell's fallback choice (the current
            // init callers are boot and the self-test battery, and the
            // battery has finished by the time the shell starts).
            s.fb_takeover = false;
            return false;
        }
    };
    // The guard exists from the moment this attempt owns the compositor, so
    // every later failure — including a refused screen query — rolls back.
    let mut guard = Attempt {
        compositor,
        windows: [WinId::INVALID; 3],
        assistant: false,
    };
    let Some(screen) = wm::screen() else {
        // The screen query returns None for either a missing compositor or
        // a live borrow. Log the failed operation before giving up ownership.
        crate::kprintln!(
            "[DESKTOP] the screen query was refused after the compositor started; rolling back"
        );
        rollback(s, &guard);
        return false;
    };
    wm::set_theme(s.look.wm_theme());
    wm::set_wallpaper(s.look.wm_wallpaper());

    let bar = match wm::create_window_with(layout::BAR_TITLE, rect(layout.bar), WindowKind::Panel) {
        Ok(id) => id,
        Err(e) => {
            // Preserve the specific window manager error before rollback.
            crate::kprintln!("[DESKTOP] the top bar window was refused: {e:?}; rolling back");
            rollback(s, &guard);
            return false;
        }
    };
    guard.windows[0] = bar;
    let term = match wm::create_window(layout::TERM_TITLE, rect(layout.terminal)) {
        Ok(id) => id,
        Err(e) => {
            crate::kprintln!("[DESKTOP] the terminal window was refused: {e:?}; rolling back");
            rollback(s, &guard);
            return false;
        }
    };
    guard.windows[1] = term;
    let info_frame = layout.info;
    #[cfg(target_os = "uefi")]
    let info_frame = s.robot.attach(info_frame, desc.width, desc.height);
    let info_win = match wm::create_window(layout::INFO_TITLE, rect(info_frame)) {
        Ok(id) => id,
        Err(e) => {
            crate::kprintln!("[DESKTOP] the system-info window was refused: {e:?}; rolling back");
            rollback(s, &guard);
            return false;
        }
    };
    guard.windows[2] = info_win;
    s.bar = bar;
    s.term = term;
    s.info = info_win;
    s.win.reset();

    // DESKTOP-7: the assistant is the session's fourth window, to the right of
    // the terminal and below the bar. It refuses to open when the screen has no
    // room for a usable panel, so a small screen keeps the three windows. The
    // launcher toggles the same rectangle, so both go through one function.
    if let Some(rect) = assistant_rect(&layout) {
        // The deferred open records whether the window is this attempt's to
        // roll back; the transport start waits for a committed present.
        if super::assistant_window::open_deferred(rect).is_some() {
            guard.assistant = super::assistant_window::created_by_last_open();
        }
    }

    let data = bar_data(&info::read());
    s.last_data = data;
    paint_bar(s, &data);
    paint_term(s);
    paint_info(s, &data);
    wm::focus(term);
    #[cfg(target_os = "uefi")]
    if local {
        if let Some(chat) = super::assistant_window::win() {
            wm::focus(chat);
        }
    }
    // The window manager starts with the pointer hidden, and nobody drives it
    // until the unified input queue lands: show it, parked in the middle of the
    // screen rather than on the bar's corner, where the sprite would be half
    // hidden and look like a stray pixel.
    wm::set_cursor_visible(true);
    wm::set_pointer(screen.width as i32 / 2, screen.height as i32 / 2);
    wm::damage_all();
    let mut presented = 0usize;
    let mut attempt = 0u32;
    while attempt < FIRST_PRESENT_ATTEMPTS {
        presented = compositor::present();
        if presented != 0 {
            break;
        }
        attempt += 1;
    }
    if presented == 0 {
        crate::kprintln!("[DESKTOP] first frame was not presented");
        rollback(s, &guard);
        return false;
    }

    s.last_refresh = now_tsc();
    s.running = true;
    #[cfg(target_os = "uefi")]
    s.robot.prepare();
    crate::kprintln!("{}", READY_MARKER);
    // Ownership is committed, so the transport starts now — after the first
    // full transfer, never before it.
    super::assistant_window::start_transport();
    true
}

/// Whether [`boot`] succeeded.
pub fn is_running() -> bool {
    session().running
}

/// Whether the framebuffer console may take the screen after a boot attempt
/// that did not start the desktop.
///
/// `false` while a compositor this session did not install — or could not
/// release — still owns the screen: the full-screen console would paint over
/// a live owner's pixels, so the fallback stays on the serial console. This
/// is the explicit record the boot and rollback paths maintain, never an
/// inference from [`is_running`] or `wm::is_ready` (which also answers false
/// while another entry holds the compositor borrow).
pub fn fb_takeover_allowed() -> bool {
    session().fb_takeover
}

/// Whether the framebuffer may be drawn on **right now**.
///
/// [`fb_takeover_allowed`] is the boot-time record, and ownership can move
/// after the boot: a successful desktop start leaves the record true while its
/// own compositor and windows own the screen, and a compositor an outside
/// stage installed (the shell's `selftest` run of the self-test battery) can
/// still be out there after a refused release. So the live question refuses
/// while the session is running or **any** compositor is installed —
/// `wm::compositor_installed` answers exactly, including while another entry
/// holds the compositor borrow — and only then consults the boot record.
pub fn display_available() -> bool {
    !session().running && !wm::compositor_installed() && session().fb_takeover
}

/// Scheduler steps one desktop tick may take. Each step runs one thread to its
/// next voluntary stop, so a burst of runnable processes cannot hold the
/// session loop.
pub const STEPS_PER_TICK: u32 = 4;

/// Let the scheduler run, so user-space processes make progress while the
/// desktop paints.
///
/// Before DESKTOP-12 the desktop's idle loop (`shell::read_line` ->
/// `input::fb_service` -> [`service`]) spun for input and never stepped the
/// scheduler, so a spawned child got no CPU at all until something stepped it —
/// which is why the battery drives its own children with `proc::sched_step`.
/// Every user-space app on the desktop needs this: the assistant's bridge
/// helper and LLM worker, the launcher, a user-space assistant over window
/// manager syscalls.
///
/// `sched_step` restores the caller's interrupt state, so the session's timer
/// keeps ticking. An empty runqueue costs one bounded idle spin, which paces
/// the idle desktop on the timer instead of burning a core.
pub fn step_scheduler() {
    let mut steps = 0;
    while steps < STEPS_PER_TICK && crate::proc::sched_step() {
        steps += 1;
    }
}

/// One iteration of the session loop, called from the shell thread in place of
/// the framebuffer console's service:
///
/// 0. give user-space processes their turn ([`step_scheduler`]);
/// 1. drain mirrored shell output into the terminal window;
/// 2. refresh the clock and system-info text about once a second;
/// 3. compose and blit whatever is damaged.
///
/// Cheap when nothing changed: an empty damage list means no blit and no
/// framebuffer lock.
pub fn service() {
    let s = session();
    if !s.running {
        return;
    }
    reconcile_menu(s);

    // DESKTOP-12: user-space processes run first, so anything the windows below
    // wait on has already had its chance — the assistant's transport settles a
    // failure only after the helper has had a turn.
    step_scheduler();

    #[cfg(target_os = "uefi")]
    super::local_assistant::flush_control();
    // The assistant window's own loop: its keys, its render, its damage.
    super::assistant_window::service();

    let mut dmg = Damage::none();
    let mut drained = false;
    while let Some(byte) = crate::input::mirror::pop() {
        drained = true;
        dmg = dmg.union(s.win.write_output(byte));
    }
    if crate::input::mirror::take_truncated() {
        drained = true;
        dmg = dmg.union(s.win.write_output_run(&[], true));
    }
    if drained || s.term_dirty {
        damage_term(s, dmg);
    }

    // The clock and the numbers are refreshed about once a second, and only a
    // snapshot that differs from the last one repaints: a provider that cannot
    // measure anything (the stub today) must not cost a blit every second.
    let now = now_tsc();
    if now.wrapping_sub(s.last_refresh) >= refresh_ticks() {
        s.last_refresh = now;
        let data = bar_data(&info::read());
        if data != s.last_data {
            s.last_data = data;
            s.bar_refresh_dirty = true;
            s.info_refresh_dirty = true;
        }
    }

    if s.bar_notice_dirty {
        repaint_bar_notice(s);
    }
    if s.bar_refresh_dirty || s.info_refresh_dirty {
        repaint_refresh(s);
    }
    #[cfg(target_os = "uefi")]
    let painted = s.robot.service(s.info, now);
    let _transferred = compositor::present();
    #[cfg(target_os = "uefi")]
    if painted {
        s.robot.presented(&mut super::robot_port::Com3, true, _transferred, now_tsc(), s.info);
    }
}

/// Start a fresh input line with the prompt, as the framebuffer console does.
pub fn prompt() {
    let s = session();
    if !s.running {
        return;
    }
    let dmg = s.win.prompt();
    damage_term(s, dmg);
    compositor::present();
}

/// Feed one typed byte to the terminal window's line editor.
pub fn insert(byte: u8) {
    let s = session();
    if !s.running {
        return;
    }
    let dmg = s.win.insert(byte);
    damage_term(s, dmg);
    compositor::present();
}

/// Erase the last typed character in the terminal window.
pub fn backspace() {
    let s = session();
    if !s.running {
        return;
    }
    let dmg = s.win.backspace();
    damage_term(s, dmg);
    compositor::present();
}

/// End the input line in the terminal window.
pub fn newline() {
    let s = session();
    if !s.running {
        return;
    }
    let dmg = s.win.newline();
    damage_term(s, dmg);
    compositor::present();
}

/// The next byte the focused window has queued for the shell, or `None`.
///
/// This is the window manager's key queue, translated to the console byte the
/// shell's line editor consumes. `None` when the session is not running or the
/// queue is empty.
pub fn poll_key() -> Option<u8> {
    let s = session();
    if !s.running || !s.term.is_valid() {
        return None;
    }
    let dropped = wm::dropped_keys(s.term);
    if dropped > s.term_dropped_keys {
        s.term_dropped_keys = dropped;
        crate::kprintln!("[DESKTOP] terminal key queue overflow dropped={dropped}");
    }
    wm::poll_key_byte(s.term)
}

// ------------------------------------------------------------------ launcher

/// The layout this session was built with, recomputed from the framebuffer.
///
/// The launcher needs it to put a window back where the session had it; the
/// layout is a pure function of the screen, so recomputing costs nothing and
/// cannot drift from the one [`boot`] used.
fn current_layout() -> Option<layout::Layout> {
    let desc = crate::graphics::descriptor()?;
    #[cfg(target_os = "uefi")]
    if super::local_assistant::enabled() {
        return layout::chat_workspace(desc.width, desc.height);
    }
    layout::compute(desc.width, desc.height)
}

fn assistant_rect_on(screen: wm::ScreenInfo, layout: &layout::Layout) -> Option<Rect> {
    let x = layout.terminal.0 + layout.terminal.2 as i32 + GAP as i32;
    let y = BAR_H as i32 + GAP as i32;
    let w = screen.width as i32 - x - GAP as i32;
    let h = screen.height as i32 - y - GAP as i32;
    if w > 0 && h > 0 {
        Some(Rect::new(x, y, w as u32, h as u32))
    } else {
        None
    }
}

/// The assistant window's outer frame: to the right of the terminal, below the
/// bar. `None` when the screen leaves no room for it at all.
fn assistant_rect(layout: &layout::Layout) -> Option<Rect> {
    let screen = wm::screen()?;
    assistant_rect_on(screen, layout)
}

/// The menu's frame: under the bar at the left edge, at twice the text scale
/// when the screen has room for it.
fn menu_rect() -> Option<Rect> {
    let screen = wm::screen()?;
    let scale = if screen.width as usize >= launcher::MENU_W * 2 + GAP * 2 {
        2
    } else {
        1
    };
    Some(Rect::new(
        GAP as i32,
        (BAR_H + GAP) as i32,
        (launcher::MENU_W * scale) as u32,
        (launcher::MENU_H * scale) as u32,
    ))
}

/// Which of the menu's entries have a window up right now.
fn menu_states(s: &Session) -> [bool; 4] {
    [
        s.term.is_valid(),
        super::assistant_window::win().is_some(),
        false,
        false,
    ]
}

fn open_menu(s: &mut Session) {
    if s.menu.is_valid() {
        return;
    }
    let Some(rect) = menu_rect() else {
        crate::kprintln!("[DESKTOP] launcher: window manager unavailable; menu refused");
        s.bar_notice = Some(BarNotice::Menu(wm::WmError::NotInitialised));
        repaint_bar_notice(s);
        return;
    };
    let look = s.look;
    let open = menu_states(s);
    match wm::create_window_with_initialized(
        launcher::TITLE,
        rect,
        WindowKind::Panel,
        |surface| {
            launcher::paint(surface, &open, &look);
            Ok(())
        },
    ) {
        Ok((id, ())) => {
            s.menu = id;
            if matches!(s.bar_notice, Some(BarNotice::Menu(_))) {
                s.bar_notice = None;
                repaint_bar_notice(s);
            }
        }
        Err(reason) => {
            crate::kprintln!("[DESKTOP] launcher: the window manager refused the menu");
            s.bar_notice = Some(BarNotice::Menu(reason));
            repaint_bar_notice(s);
        }
    }
}

fn close_menu(s: &mut Session) {
    if !s.menu.is_valid() {
        return;
    }
    if wm::destroy_window(s.menu) {
        s.menu = WinId::INVALID;
        return;
    }
    crate::kprintln!("[DESKTOP] launcher: menu close refused; the window stays");
}

/// Drop the launcher menu once focus/z-order or an outside left press has
/// dismissed it, keeping the launcher model aligned with the live window.
fn reconcile_menu(s: &mut Session) {
    if !s.menu.is_valid() {
        if s.launcher.is_open() {
            s.launcher = launcher::Launcher::new();
        }
        return;
    }
    if !s.launcher.is_open() {
        close_menu(s);
        return;
    }
    if wm::popup_active(s.menu) == Some(false) {
        // Dismissal is already observed; close the launcher model even if
        // destroying the window is transiently refused, so keys reach the
        // focused window while the next service or route_key retries close_menu.
        s.launcher = launcher::Launcher::new();
        close_menu(s);
    }
}

/// Close the terminal window, or put it back where the layout had it.
///
/// The grid the shell writes into lives in the session, not in the window, so
/// a closed terminal loses nothing: the shell keeps running and its scrollback
/// is repainted when the window comes back.
fn toggle_terminal(s: &mut Session) {
    if s.term.is_valid() {
        if !wm::destroy_window(s.term) {
            crate::kprintln!("[DESKTOP] launcher: terminal close refused; the window stays");
            return;
        }
        s.term = WinId::INVALID;
        s.term_dirty = false;
        s.term_dropped_keys = 0;
        crate::kprintln!("[DESKTOP] launcher: terminal closed");
        return;
    }
    let Some(layout) = current_layout() else {
        crate::kprintln!("[DESKTOP] launcher: no layout for the terminal");
        s.bar_notice = Some(BarNotice::Terminal(wm::WmError::ScreenTooLarge));
        repaint_bar_notice(s);
        return;
    };
    match wm::create_window(layout::TERM_TITLE, rect(layout.terminal)) {
        Ok(id) => {
            s.term = id;
            s.term_dropped_keys = 0;
            repaint_term(s);
            wm::focus(id);
            crate::kprintln!("[DESKTOP] launcher: terminal opened");
            if matches!(s.bar_notice, Some(BarNotice::Terminal(_))) {
                s.bar_notice = None;
                repaint_bar_notice(s);
            }
        }
        Err(reason) => {
            crate::kprintln!("[DESKTOP] launcher: the window manager refused the terminal");
            s.bar_notice = Some(BarNotice::Terminal(reason));
            repaint_bar_notice(s);
        }
    }
}

fn assistant_notice(action: &str) {
    #[cfg(target_os = "uefi")]
    if super::local_assistant::enabled() {
        log::info!("[DESKTOP] launcher: assistant {}", action);
        return;
    }
    crate::kprintln!("[DESKTOP] launcher: assistant {}", action);
}

/// Open or close the assistant window.
///
/// Closing it tears its transport down with it (`assistant_window::close`
/// stops the bridge glue); reopening calls `assistant_window::open`, which
/// restarts the transport via `llm_bridge_glue::start_transport`.
fn toggle_assistant(s: &mut Session) {
    if super::assistant_window::win().is_some() {
        if super::assistant_window::close() {
            assistant_notice("closed");
        } else {
            crate::kprintln!("[DESKTOP] launcher: assistant close refused; the window stays");
        }
        return;
    }
    let Some(screen) = wm::screen() else {
        crate::kprintln!("[DESKTOP] launcher: window manager unavailable; assistant refused");
        s.bar_notice = Some(BarNotice::AssistantUnavailable);
        repaint_bar_notice(s);
        return;
    };
    let Some(rect) = current_layout().and_then(|layout| assistant_rect_on(screen, &layout)) else {
        crate::kprintln!("[DESKTOP] launcher: no room for the assistant");
        s.bar_notice = Some(BarNotice::AssistantNoRoom);
        repaint_bar_notice(s);
        return;
    };
    if super::assistant_window::open(rect).is_some() {
        assistant_notice("opened");
        if matches!(
            s.bar_notice,
            Some(
                BarNotice::AssistantUnavailable
                    | BarNotice::AssistantNoRoom
                    | BarNotice::AssistantRefused
            )
        ) {
            s.bar_notice = None;
            repaint_bar_notice(s);
        }
    } else {
        s.bar_notice = Some(BarNotice::AssistantRefused);
        repaint_bar_notice(s);
    }
}

/// One byte from the keyboard, before the shell's line editor sees it.
///
/// The launcher gets first refusal: [`launcher::KEY`] opens the menu, and while
/// the menu is up every byte belongs to it. A byte it does not want comes back
/// unchanged, so the shell types exactly as it did before.
pub fn route_key(byte: u8) -> Option<u8> {
    let s = session();
    if !s.running {
        return Some(byte);
    }
    let closed_stale_menu = s.menu.is_valid() && {
        reconcile_menu(s);
        !s.menu.is_valid()
    };
    let was_open = s.launcher.is_open();
    let action = s.launcher.key(byte);
    if action == Action::Pass {
        if closed_stale_menu {
            compositor::present();
        }
        return Some(byte);
    }

    // The window follows the model, so the menu is gone before a toggle
    // repaints the window behind it.
    let want = s.launcher.is_open();
    if want && !s.menu.is_valid() {
        open_menu(s);
        if !s.menu.is_valid() {
            // Without a visible menu, ordinary keys must reach the shell.
            s.launcher = launcher::Launcher::new();
        }
    } else if !was_open && want && s.menu.is_valid() {
        // A previously closed menu window refused destruction; do not treat
        // that stale/occluded window as a freshly opened active menu.
        s.launcher = launcher::Launcher::new();
    } else if !want && s.menu.is_valid() {
        close_menu(s);
    }

    match action {
        Action::Consumed => {}
        Action::Toggle(Entry::Terminal) => toggle_terminal(s),
        Action::Toggle(Entry::Assistant) => toggle_assistant(s),
        Action::Toggle(_) => {}
        Action::Missing(entry) => {
            crate::kprintln!("[DESKTOP] launcher: {} is not installed yet", entry.label())
        }
        Action::Pass => {}
    }
    compositor::present();
    None
}

#[cfg(test)]
pub(super) fn reset_for_test() {
    let _ = super::assistant_window::close();
    let _ = wm::dispose_owned();
    let s = session();
    s.running = false;
    s.bar = WinId::INVALID;
    s.term = WinId::INVALID;
    s.info = WinId::INVALID;
    s.menu = WinId::INVALID;
    s.win.reset();
    s.launcher = launcher::Launcher::new();
    s.last_refresh = 0;
    s.last_data = BarData::UNAVAILABLE;
    s.bar_notice = None;
    s.bar_notice_dirty = false;
    s.bar_refresh_dirty = false;
    s.info_refresh_dirty = false;
    s.term_dirty = false;
    s.last_cursor = (0, 0);
    s.term_dropped_keys = 0;
    s.rollback_incomplete = false;
    s.fb_takeover = true;
}

#[cfg(test)]
pub(super) fn menu_window() -> WinId {
    session().menu
}

#[cfg(test)]
pub(super) fn terminal_window() -> WinId {
    session().term
}

#[cfg(test)]
pub(super) fn bar_window() -> WinId {
    session().bar
}

#[cfg(test)]
pub(super) fn info_window() -> WinId {
    session().info
}

#[cfg(test)]
mod tests {
    use alloc::vec::Vec;
    use super::super::wm::{self, WinId};

    struct Cleanup;

    impl Drop for Cleanup {
        fn drop(&mut self) {
            release_session();
        }
    }

    fn release_session() {
        let _ = wm::dispose_owned();
        let s = super::session();
        s.running = false;
        s.bar = WinId::INVALID;
        s.term = WinId::INVALID;
        s.info = WinId::INVALID;
        s.menu = WinId::INVALID;
        s.launcher = super::launcher::Launcher::new();
        s.bar_notice = None;
        s.bar_notice_dirty = false;
        s.bar_refresh_dirty = false;
        s.info_refresh_dirty = false;
        s.term_dirty = false;
        s.term_dropped_keys = 0;
    }

    fn screen() -> wm::ScreenInfo {
        wm::ScreenInfo::new(1280, 800, aios_text_render::PixelFormat::GOP_BGR)
    }

    fn install() {
        release_session();
        wm::init(screen()).expect("compositor");
    }

    #[test]
    fn refused_menu_open_does_not_consume_shell_input_and_can_retry() {
        let lock = super::super::host_lock();
        let cleanup = Cleanup;
        install();
        let mut windows = Vec::new();
        for _ in 0..wm::MAX_WINDOWS {
            windows.push(wm::create_window("capacity", wm::Rect::new(0, 0, 100, 80))
                .expect("fill the window table"));
        }
        super::session().running = true;

        assert_eq!(super::route_key(b'\t'), None);
        assert!(!super::session().menu.is_valid());
        assert_eq!(super::route_key(b'x'), Some(b'x'), "no invisible menu may swallow input");

        assert!(wm::destroy_window(windows[0]));
        assert_eq!(super::route_key(b'\t'), None);
        assert!(super::session().menu.is_valid(), "opening can be retried");
        assert_eq!(super::route_key(b'x'), None, "the visible menu owns input");
        drop(cleanup);
        drop(lock);
    }

    #[test]
    fn menu_reconciliation_defers_while_compositor_is_borrowed_and_recovers() {
        let lock = super::super::host_lock();
        let cleanup = Cleanup;
        install();
        let frame = wm::create_window("frame", wm::Rect::new(12, 40, 500, 300))
            .expect("frame");
        super::session().running = true;
        assert_eq!(super::route_key(b'\t'), None);
        let menu = super::session().menu;
        assert!(menu.is_valid());
        assert_eq!(wm::popup_active(menu), Some(true));

        // The window surface callback holds the real global compositor borrow.
        // An unavailable query must not be mistaken for a dismissed menu.
        assert!(wm::with_window_surface(menu, |_| {
            assert_eq!(wm::popup_active(menu), None);
            let refusals_before = wm::reentrancy_refusals();
            super::reconcile_menu(super::session());
            assert_eq!(
                wm::reentrancy_refusals(),
                refusals_before.wrapping_add(1),
                "reconciliation must only query, not attempt a teardown"
            );
            assert_eq!(super::session().menu, menu);
            assert!(super::session().launcher.is_open());
        }).is_some());
        assert_eq!(wm::popup_active(menu), Some(true));
        assert_eq!(super::route_key(b'x'), None, "the active menu still owns keys");

        // Raising a frame makes the menu stale. A second busy reconciliation
        // preserves its state, and the next routed key retries after release.
        assert!(wm::focus(frame));
        assert_eq!(wm::popup_active(menu), Some(false));
        assert!(wm::with_window_surface(menu, |_| {
            assert_eq!(wm::popup_active(menu), None);
            let refusals_before = wm::reentrancy_refusals();
            super::reconcile_menu(super::session());
            assert_eq!(
                wm::reentrancy_refusals(),
                refusals_before.wrapping_add(1),
                "reconciliation must only query, not attempt a teardown"
            );
            assert_eq!(super::session().menu, menu);
            assert!(super::session().launcher.is_open());
        }).is_some());
        assert!(wm::window_rect(menu).is_some());
        assert_eq!(super::route_key(b'x'), Some(b'x'));
        assert!(!super::session().menu.is_valid());
        assert!(!super::session().launcher.is_open());
        assert!(wm::window_rect(menu).is_none());
        assert_eq!(wm::focused(), Some(frame));
        drop(cleanup);
        drop(lock);
    }

    #[test]
    fn menu_close_keeps_the_id_until_destroy_succeeds() {
        // Lock first, cleanup second, so a panic still disposes while the lock is held.
        let lock = super::super::host_lock();
        let cleanup = Cleanup;
        install();
        super::open_menu(super::session());
        let menu = super::session().menu;
        assert!(menu.is_valid(), "open_menu creates the menu");
        assert_eq!(wm::window_count(), 1);
        assert!(wm::window_rect(menu).is_some());

        let mut ran = false;
        wm::compose_and_present(|_, _, _| {
            ran = true;
            super::close_menu(super::session());
            0
        });
        assert!(ran, "the blit ran while the compositor borrow was held");
        assert_eq!(super::session().menu, menu, "a refused destroy keeps the id");
        assert_eq!(wm::window_count(), 1, "the refused window is still the only one");
        assert!(wm::window_rect(menu).is_some());

        super::open_menu(super::session());
        assert_eq!(super::session().menu, menu, "open_menu does not add a second menu");
        assert_eq!(wm::window_count(), 1);

        super::close_menu(super::session());
        assert!(!super::session().menu.is_valid(), "a successful destroy clears the id");
        assert_eq!(wm::window_count(), 0);
        assert!(wm::window_rect(menu).is_none());

        super::open_menu(super::session());
        let again = super::session().menu;
        assert!(again.is_valid());
        assert_ne!(again, menu, "reopen creates a new window");
        assert_eq!(wm::window_count(), 1);
        assert!(wm::window_rect(again).is_some());
        drop(cleanup);
        drop(lock);
    }

    #[test]
    fn terminal_toggle_keeps_the_id_until_destroy_succeeds() {
        let lock = super::super::host_lock();
        let cleanup = Cleanup;
        install();
        super::toggle_terminal(super::session());
        let term = super::session().term;
        assert!(term.is_valid(), "the first toggle opens the terminal");
        assert_eq!(wm::window_count(), 1);
        assert!(wm::window_rect(term).is_some());

        let mut ran = false;
        let mut after_first = WinId::INVALID;
        wm::compose_and_present(|_, _, _| {
            ran = true;
            super::toggle_terminal(super::session());
            after_first = super::session().term;
            super::toggle_terminal(super::session());
            0
        });
        assert!(ran, "the blit ran while the compositor borrow was held");
        assert_eq!(after_first, term, "the first refused toggle keeps the id");
        assert_eq!(
            super::session().term, term,
            "the second toggle is still the close arm and keeps the id"
        );
        assert_eq!(wm::window_count(), 1, "neither refusal opens a second terminal");
        assert!(wm::window_rect(term).is_some());

        super::toggle_terminal(super::session());
        assert!(
            !super::session().term.is_valid(),
            "a successful destroy clears the id and does not reopen"
        );
        assert_eq!(wm::window_count(), 0);
        assert!(wm::window_rect(term).is_none());

        super::toggle_terminal(super::session());
        let again = super::session().term;
        assert!(again.is_valid());
        assert_ne!(again, term, "the next toggle creates one new terminal");
        assert_eq!(wm::window_count(), 1);
        assert!(wm::window_rect(again).is_some());
        drop(cleanup);
        drop(lock);
    }
}
