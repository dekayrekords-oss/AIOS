//! Host-only regression for the two desktop blockers. The runner extracts the
//! exact definitions at the pinned revision:
//!   AIOS_BOOT_PATH    <- sed of kernel/src/desktop/session.rs
//!   AIOS_DISPOSE_PATH <- sed of kernel/src/desktop/assistant_window.rs
//!   AIOS_BATTERY_PATH <- sed of kernel/src/desktop/guest_test.rs
//! `boot`, `rollback`, `Attempt`, both constants, `dispose_window`, and the
//! battery's real `CHECKS` + `run` + `release` are the pinned source, included
//! verbatim. Only the battery's three check bodies (`body`, `assistant_body`,
//! `bridge_body`) are stand-ins; each has a switch to fail its stage. `release`
//! is deliberately NOT redefined here: the fixed source provides it in the same
//! extraction as `run` (the old source has none and never calls it). The
//! short-blit case uses the real window manager for damage and presentation.
//! Other endpoints use controlled fakes. In particular disposing a compositor
//! invalidates every window id it owned, so a retained assistant id cannot
//! survive a compositor disposal unnoticed.
//! Launch recovery additionally includes the actual main launch tail, shell run
//! prefix through its first line read, serial line reader, framebuffer begin and
//! fallible offscreen allocator. The run prefix ends at a host sentinel instead
//! of dispatching commands. Serial, geometry, rendering and device endpoints are
//! controlled seams; this does not emulate interrupt delivery or test commands.
#![allow(dead_code)]
extern crate alloc;
use std::cell::{RefCell, UnsafeCell};
use std::collections::VecDeque;

// Built as an xtask integration test so the actual compositor can use the
// same keyboard and text crates as in the existing window manager tests.
#[path = "../../kernel/src/desktop/wm.rs"]
mod transfer_wm;
// The shell run prefix samples the boot-drop counters before its first
// prompt. Use the real formatter; the two counters are host doubles that
// report no loss, so the prefix writes no summary line on this host.
#[path = "../../kernel/src/boot_drop.rs"]
mod boot_drop;
mod logger {
    pub(crate) fn console_drops() -> u64 { 0 }
}

// `$crate::` is required: a bare function name in a macro_rules! body resolves
// where the macro is *used* (inside guest_test/desktop), not where it is defined.
#[macro_export]
macro_rules! kprintln { ($($arg:tt)*) => {{
    let msg = ::std::format!($($arg)*);
    $crate::machine(|m| m.messages.push(msg.clone()));
    if msg == "[DESKTOP:READY]" { $crate::record("ready"); }
    if msg.starts_with("[TEST:") { $crate::record_test_line(msg); }
}} }

#[derive(Default)]
struct Machine {
    log: Vec<&'static str>,
    messages: Vec<String>,
    serial_rx: VecDeque<Option<u8>>,
    serial_tx: Vec<u8>,
    accepted: usize,
    serial_idle: usize,
    fb_bad_words: bool,
    fb_allocation_overflow: bool,
    test_lines: Vec<String>,
    destroyed: Vec<u32>,
    // Who installed the compositor that boot/battery see. None = nobody yet,
    // so init_from_graphics really installs one; Battery = the self-test's;
    // Foreign = an unrelated owner. Both latter are Startup::Existing to boot.
    owner: Owner,
    no_gop: bool,
    no_layout: bool,
    low_heap: bool,
    no_screen: bool,
    fail_init: bool,
    fail_transport: bool,
    fail_check: u32,
    body_count: u32,
    refuse_once: Option<u32>,
    // The screen leaves no room for the assistant panel at all.
    no_assistant_room: bool,
    // The assistant client area is too small for a usable panel.
    assistant_client_small: bool,
    // Exact heap bytes in use, so a test can sit between the desktop's own
    // admission and the assistant panel's.
    heap_used: usize,
    fail_window: u32,
    fail_dispose: bool,
    creations: u32,
    fail_create: u32,
    presents: u32,
    transfer_on: u32,
    partial_on: u32,
    short_blits: Option<u32>,
    compositor_live: bool,
    // Live window ids. Disposing the compositor clears this: every id it owned
    // becomes stale, which is exactly what a retained assistant id must not be
    // allowed to survive.
    live: Vec<u32>,
}
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
enum Owner { #[default] None, Battery, Foreign }
thread_local! { static MACHINE: RefCell<Machine> = RefCell::new(Machine::default()); }
fn machine<T>(f: impl FnOnce(&mut Machine) -> T) -> T { MACHINE.with(|m| f(&mut m.borrow_mut())) }
fn record(event: &'static str) { machine(|m| m.log.push(event)); }
fn record_test_line(line: String) { machine(|m| m.test_lines.push(line)); }

/// Verdict of one named check, read from the real `run()`'s own marker lines.
/// The `(passed, failed, skipped)` total is deliberately never asserted: the
/// fix adds a fourth reported result (`desktop.compositor_release`).
fn verdict(name: &str) -> Option<&'static str> {
    machine(|m| {
        for v in ["PASS", "FAIL", "SKIP"] {
            let needle = format!("[TEST:{v}] {name}");
            if m.test_lines.iter().any(|l| l.starts_with(&needle)) { return Some(v); }
        }
        None
    })
}
fn verdict_count(v: &str) -> usize {
    let needle = format!("[TEST:{v}] ");
    machine(|m| m.test_lines.iter().filter(|l| l.starts_with(&needle)).count())
}
const CHECK_NAMES: [&str; 3] = [
    "desktop.compositor_smoke",
    "desktop.assistant_window",
    "desktop.assistant_bridge",
];

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub struct WinId(u32);
impl WinId { const INVALID: Self = Self(0); }
// `desc.width`/`desc.height` are `usize` in the real guest_test.rs signatures.
pub struct Screen { width: usize, height: usize, stride: usize, format: Format }
pub struct Format;
impl Format { fn name(&self) -> &'static str { "host" } }
pub enum WindowKind { Panel }
mod graphics {
    pub fn descriptor() -> Option<super::Screen> {
        if super::machine(|m| m.no_gop) { return None; }
        super::wm::dimensions()
    }

    /// Serial sentence for the current graphics state.
    ///
    /// The kernel names a sentence only for a mode miss. `no_gop` is absence,
    /// which is quiet. A present GOP is ready, which is quiet too. No flag on
    /// this machine is an unusable mode, so a session refusal keeps the
    /// neutral summary.
    pub fn fallback_reason() -> Option<&'static str> {
        enum State { Absent, Ready }
        let state = super::machine(|m| if m.no_gop { State::Absent } else { State::Ready });
        match state {
            State::Absent | State::Ready => None,
        }
    }
}
mod mm { pub mod heap {
    pub fn size_bytes() -> usize { 8 << 20 }
    pub fn peak_used_bytes() -> usize { 0 }
    pub fn used_bytes() -> usize {
        if super::super::machine(|m| m.low_heap) {
            size_bytes()
        } else {
            super::super::machine(|m| m.heap_used)
        }
    }
} }
mod layout {
    pub const BAR_TITLE: &str = "bar";
    pub const TERM_TITLE: &str = "term";
    pub const INFO_TITLE: &str = "info";
    pub struct Layout { pub bar: (), pub terminal: (), pub info: (), pub cell: usize }
    pub fn compute(_:usize,_:usize) -> Option<Layout> {
        if super::machine(|m| m.no_layout) { return None; }
        Some(Layout { bar: (), terminal: (), info: (), cell: 8 })
    }
}
mod info { pub fn read() {} }
pub mod wm {
    use super::*;
    #[derive(Clone, Copy, PartialEq, Eq)]
    pub enum Startup { New, Existing }
    /// The outer frame a window is created with. The shipped kernel type is
    /// richer; this is the geometry the extracted paths actually read.
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    pub struct Rect { pub x: i32, pub y: i32, pub w: u32, pub h: u32 }
    impl Rect {
        pub fn new(x: i32, y: i32, w: u32, h: u32) -> Self { Self { x, y, w, h } }
        pub const fn is_empty(&self) -> bool {
            self.w == 0 || self.h == 0
        }
    }
    pub fn dimensions() -> Option<Screen> { Some(Screen { width: 1024, height: 768, stride: 1024, format: Format }) }
    pub fn screen() -> Option<Screen> { record("screen"); if machine(|m| m.no_screen) { None } else { dimensions() } }
    pub fn set_theme(_: ()) { record("theme"); }
    pub fn set_wallpaper(_: ()) { record("wallpaper"); }
    pub fn create_window_with(t: &str, r: Rect, _: WindowKind) -> Result<WinId,()> { create_window(t,r) }
    pub fn create_window(_: &str, _: Rect) -> Result<WinId,()> {
        record("create");
        machine(|m| {
            m.creations += 1;
            if m.fail_create == m.creations { Err(()) }
            else { m.live.push(m.creations); Ok(WinId(m.creations)) }
        })
    }
    pub use super::transfer_wm::WmError;
    pub fn create_window_initialized<T>(
        _: &str,
        _: Rect,
        initialize: impl FnOnce(&mut aios_text_render::Surface<'_>) -> Result<T, WmError>,
    ) -> Result<(WinId, T), WmError> {
        record("create");
        let candidate = machine(|m| {
            m.creations += 1;
            if m.fail_create == m.creations { Err(WmError::OutOfMemory) }
            else { Ok(WinId(m.creations)) }
        })?;
        let (width, height) = if machine(|m| m.assistant_client_small) {
            (8, 8)
        } else {
            (240, 160)
        };
        let mut pixels = vec![0u32; width * height];
        let mut surface = aios_text_render::Surface::new(
            &mut pixels, width, height, width, aios_text_render::PixelFormat::GOP_BGR,
        ).map_err(|_| WmError::InvalidRect)?;
        let value = initialize(&mut surface)?;
        machine(|m| m.live.push(candidate.0));
        Ok((candidate, value))
    }
    /// The client area a frame will get: the machine's switch decides whether
    /// the assistant's panel fits, so the extracted open path can be driven
    /// into its own refusals rather than past them.
    pub fn client_rect(r: Rect) -> Rect {
        record("client_rect");
        if machine(|m| m.assistant_client_small) {
            Rect::new(r.x, r.y, 8, 8)
        } else {
            r
        }
    }
    pub fn window_client_rect(_: WinId) -> Option<Rect> {
        Some(if machine(|m| m.assistant_client_small) {
            Rect::new(0, 0, 8, 8)
        } else {
            Rect::new(0, 0, 240, 160)
        })
    }
    pub fn focus(_: WinId) { record("focus"); }
    pub fn set_cursor_visible(_: bool) { record("cursor"); }
    pub fn set_pointer(_: i32, _: i32) { record("pointer"); }
    pub fn damage_all() {
        record("damage");
        if machine(|m| m.short_blits.is_some()) {
            transfer_wm::damage_all();
        }
    }
    pub fn destroy_window(id: WinId) -> bool {
        record("destroy");
        machine(|m| {
            if m.refuse_once == Some(id.0) {
                // Refuse this id exactly once: the window stays live, so a
                // later teardown could still destroy it (no retry is allowed).
                m.refuse_once = None;
                return false;
            }
            if id.0 == m.fail_window { return false; }
            if let Some(pos) = m.live.iter().position(|v| *v == id.0) { m.live.remove(pos); }
            m.destroyed.push(id.0);
            true
        })
    }
    pub fn dispose_owned() -> Result<(),()> {
        record("dispose");
        machine(|m| {
            if m.fail_dispose { return Err(()); }
            // The compositor leaves the global and frees every surface it
            // owned. Any id another module still holds is stale from here on.
            m.compositor_live = false;
            m.owner = Owner::None;
            m.live.clear();
            Ok(())
        })
    }
    pub fn is_live(id: WinId) -> bool { machine(|m| m.live.contains(&id.0)) }
    pub fn compositor_live() -> bool { machine(|m| m.compositor_live) }
    /// The exact ownership predicate the production `wm` maintains from inside
    /// its borrow-protected transitions. It records no event, because the
    /// boot path asks it before anything else can refuse: a pre-existing
    /// compositor owns the screen even when the boot never reaches it.
    pub fn compositor_installed() -> bool {
        machine(|m| m.compositor_live)
    }
}
pub mod compositor {
    use super::*;
    pub fn init_from_graphics() -> Result<wm::Startup, &'static str> {
        record("init");
        machine(|m| {
            if m.fail_init { return Err("compositor refused to initialise"); }
            Ok(match m.owner {
                Owner::None => {
                    // Nobody has a compositor yet: this call really installs
                    // one, owned by the battery, exactly as on the boot path.
                    m.compositor_live = true;
                    m.owner = Owner::Battery;
                    wm::Startup::New
                }
                Owner::Battery | Owner::Foreign => wm::Startup::Existing,
            })
        })
    }
    pub fn present() -> usize {
        record("present");
        machine(|m| {
            m.presents += 1;
            if let Some(short) = m.short_blits {
                // The device alone reports a short write. Let the production
                // compositor decide what boot observes and what to repaint.
                return transfer_wm::compose_and_present(|report, back, screen| {
                    assert!(report.full, "each retry must repaint the whole screen");
                    assert_eq!(report.pixels, screen.width * screen.height);
                    assert_eq!(report.pixels, back.len());
                    if m.presents <= short {
                        m.log.push("short");
                        report.pixels - 1
                    } else {
                        m.log.push("complete");
                        report.pixels
                    }
                });
            }
            if m.partial_on != 0 && m.presents == m.partial_on {
                // Inject a positive return directly at the session boundary.
                // This bypasses the compositor's transfer-completion check.
                1024 * 768 - 1
            } else if m.presents == m.transfer_on {
                1024 * 768
            } else {
                0
            }
        })
    }
}
pub mod llm_bridge_glue {
    use super::*;
    pub fn start_transport() -> bool {
        let refused = machine(|m| m.fail_transport);
        record(if refused { "transport_refused" } else { "transport" });
        !refused
    }
    pub fn stop() { record("transport_stop"); }
}

/// The framebuffer console, reduced to what these tests can observe: `begin`
/// is the one call that starts it, and every later entry point is a no-op
/// until it runs (see the production `input::fb`). A fallback that must stay
/// serial never reaches it, so the console writes nothing.
pub mod input {
    pub fn arm_shell() { crate::shell_wiring::arm_shell(); }
    pub mod mirror {
        pub(crate) fn truncation_pending() -> bool { false }
    }
    pub fn poll_shell_byte() -> Option<u8> { None }
    pub fn fb_prompt() { crate::record("prompt"); }
    pub fn fb_service() { crate::machine(|m| m.serial_idle += 1); }
    pub fn telemetry_accepted(keyboard: bool) {
        assert!(!keyboard);
        crate::machine(|m| m.accepted += 1);
    }
    pub fn telemetry_rejected() { panic!("unexpected full line"); }
    pub fn fb_newline() {}
    pub fn fb_backspace() {}
    pub fn fb_insert(_: u8) {}
    // Mirror the private console and the crate-visible stop wrapper.
    mod fb {
        pub fn stop() {
            crate::record("fb_stop");
        }
    }
    pub(crate) fn stop_console() {
        fb::stop();
    }
    pub fn begin() {
        super::record("fb_begin");
    }
    /// The production `input::arm_shell` rule: the full-screen console starts
    /// only when the session is not running AND its record says the screen has
    /// no owner. `xtask`'s source guard pins the kernel branch to this shape.
    /// Older label-only assertions use this helper; new launch tests below instead
    /// include the real arm_shell, framebuffer startup and serial reader.
    pub fn fallback_label(running: bool, takeover_allowed: bool) -> &'static str {
        if running {
            "desktop"
        } else if takeover_allowed {
            begin();
            "fb"
        } else {
            "serial"
        }
    }
}

// The real battery's `const CHECKS`, `pub fn run` and (on the fixed source)
// `fn release`, extracted verbatim. Both revisions' `run()` call the three
// bodies below; only the fixed revision also calls `release()`, which comes
// from this same extraction — no stand-in is defined here.
mod guest_test {
    use crate::{compositor, graphics, wm};
    include!(env!("AIOS_BATTERY_PATH"));

    // Only the three check bodies are faked. Each counts itself as "ran" (so a
    // foreign-owner test can prove none ran) and fails its own stage on switch.
    // A failed body creates nothing; a passing one creates the window/stores
    // the assistant state that the compositor owns and release must return.
    fn body(name: &str, _width: usize, _height: usize) -> Result<&'static str, &'static str> {
        crate::machine(|m| m.body_count += 1);
        if crate::machine(|m| m.fail_check) == 1 { return Err("the smoke check refused"); }
        wm::create_window(name, wm::Rect::new(0, 0, 240, 160)).map_err(|_| "the smoke window refused")?;
        Ok("smoke=ok")
    }
    fn assistant_body(name: &str, _width: usize, _height: usize) -> Result<&'static str, &'static str> {
        crate::machine(|m| m.body_count += 1);
        if crate::machine(|m| m.fail_check) == 2 { return Err("the assistant check refused"); }
        let _ = name;
        crate::assistant_window::open_deferred(wm::Rect::new(0, 0, 240, 160))
            .ok_or("the assistant window refused")?;
        Ok("assistant=ok")
    }
    fn bridge_body(name: &str, _width: usize, _height: usize) -> Result<&'static str, &'static str> {
        crate::machine(|m| m.body_count += 1);
        if crate::machine(|m| m.fail_check) == 3 { return Err("the bridge check refused"); }
        wm::create_window(name, wm::Rect::new(0, 0, 240, 160)).map_err(|_| "the bridge window refused")?;
        Ok("bridge=ok")
    }
    // No `release` here. The fixed source's real `fn release` is extracted into
    // this same module and resolves `crate::desktop::assistant_window`,
    // `crate::desktop::llm_bridge_glue` and `wm` through the re-exports in
    // `mod desktop` and the `use` above. The old `run` never names `release`.
}

// Access the cells only on the single test thread (`--test-threads=1`).
struct Slot<T>(UnsafeCell<T>);
unsafe impl<T: Send> Sync for Slot<T> {}
/// The panel, stubbed: the extracted open path's decisions are about
/// windows, heap and geometry, so the panel itself only needs a size. It sits
/// at the crate root, a sibling of `assistant_window` exactly as the kernel's
/// `desktop::assistant` is its sibling, because the extracted
/// `super::assistant::MAX_TRANSCRIPT_BYTES` resolves that way.
mod assistant {
    pub const MAX_TRANSCRIPT_BYTES: usize = 64 * 1024;
    #[derive(Default)]
    pub struct Assistant {
        pub cols: usize,
        pub rows: usize,
    }
    pub struct RenderDamage { pub full: bool }
    impl Assistant {
        pub fn new(cols: usize, rows: usize) -> Self {
            Self { cols, rows }
        }
        pub fn try_new(cols: usize, rows: usize) -> Option<Self> {
            Some(Self::new(cols, rows))
        }
        pub fn render(
            &mut self,
            surface: &mut aios_text_render::Surface<'_>,
            cell_w: usize,
            cell_h: usize,
        ) -> RenderDamage {
            RenderDamage {
                full: cell_w != 0 && cell_h != 0
                    && self.cols <= surface.width() / cell_w
                    && self.rows <= surface.height() / cell_h,
            }
        }
    }
}

pub mod assistant_window {
    // The kernel file's own `use` is not extracted, so the names its extracted
    // text needs are imported here: the window manager's surface types and the
    // atomic the created-by-last-open flag lives in. `WinId` comes from the
    // crate root: `wm` only glob-imports it privately, so `super::wm::WinId`
    // is not a path that resolves from here.
    use super::assistant::Assistant;
    use super::wm::{self, Rect};
    use super::WinId;
    use super::*;
    use core::sync::atomic::{AtomicBool, Ordering};

    struct State {
        win: WinId,
        panel: Assistant,
        cell: usize,
        pending: Vec<u64>,
    }
    static STATE: Slot<Option<State>> = Slot(UnsafeCell::new(None));
    fn state() -> Option<&'static mut State> {
        unsafe { (*STATE.0.get()).as_mut() }
    }
    pub fn reset() {
        unsafe {
            *STATE.0.get() = None;
        }
        CREATED_BY_LAST_OPEN.store(false, Ordering::Relaxed);
    }
    pub fn win() -> Option<WinId> { state().map(|s| s.win) }
    pub fn retained() -> bool { state().is_some() }
    pub fn retained_id() -> Option<WinId> { state().map(|s| s.win) }
    // `start_transport`, `open_without_transport`, `open_deferred`,
    // `created_by_last_open` and `dispose_window` are the real extracted
    // ones: the workflow's sed pulls them out of the kernel file. Only the
    // paint step stays stubbed — the first paint draws no pixels this
    // fixture can observe, and every refusal under test happens before it.
    fn render(s: &mut State, _win: WinId) {
        let _ = &s.panel;
    }
    include!(env!("AIOS_DISPOSE_PATH"));
}
mod desktop {
    use super::*;
    // The real `release()` resolves these as `crate::desktop::X`. Re-export the
    // crate-root stand-ins so that path works, while the `super::X` paths used
    // by the extracted boot/rollback still resolve to these same modules.
    pub use super::{assistant_window, compositor, llm_bridge_glue, wm};

    #[derive(Default)]
    struct Model;
    impl Model {
        fn wm_theme(&self) {}
        fn wm_wallpaper(&self) {}
        fn reset(&mut self) {}
    }
    #[derive(Default)]
    struct Session {
        running: bool, rollback_incomplete: bool, bar: WinId, term: WinId, info: WinId,
        look: Model, win: Model, last_refresh: u64, last_data: (), fb_takeover: bool,
    }
    static SESSION: Slot<Option<Session>> = Slot(UnsafeCell::new(None));
    fn session() -> &'static mut Session { unsafe { (*SESSION.0.get()).as_mut().unwrap() } }
    pub fn reset() {
        // `fb_takeover` defaults to true because a machine with no owner yet
        // may take the framebuffer over; `Default` alone would say false.
        unsafe {
            *SESSION.0.get() = Some(Session {
                fb_takeover: true,
                ..Session::default()
            });
        }
    }
    pub fn running() -> bool { session().running }
    /// The record the production `session::fb_takeover_allowed` reads back.
    pub fn fb_takeover_allowed() -> bool { session().fb_takeover }
    pub fn check_failed(expected_incomplete: bool) {
        let s = session();
        assert!(!s.running);
        assert_eq!(s.rollback_incomplete, expected_incomplete);
        for id in [s.bar, s.term, s.info] {
            // A rollback may either clear an id or leave it live; a set-but-dead
            // id is the one outcome that is never safe.
            assert!(id == WinId::INVALID || wm::is_live(id),
                "session still names window {id:?} after rollback but it is not live");
        }
    }
    const HEAP_SLACK: usize = 1 << 18;
    fn heap_need() -> usize { 1 << 16 }
    fn rect(_: ()) -> wm::Rect {
        wm::Rect::new(0, 0, 240, 160)
    }
    /// The assistant's outer frame. The machine's switch decides whether the
    /// screen leaves room at all, which is the session's own branch.
    fn assistant_rect(_: &layout::Layout) -> Option<wm::Rect> {
        if machine(|m| m.no_assistant_room) {
            None
        } else {
            Some(wm::Rect::new(700, 40, 300, 700))
        }
    }
    fn bar_data(_: &()) {}
    fn paint_bar(_: &Session, _: &()) {}
    fn paint_term(_: &mut Session) {}
    fn paint_info(_: &Session, _: &()) {}
    fn now_tsc() -> u64 { 1 }
    include!(env!("AIOS_BOOT_PATH"));

    // Exercise the two actual accessors against the same session that boot updated.
    pub mod session {
        use super::wm;
        fn session() -> &'static mut super::Session { super::session() }
        pub fn boot() -> bool { super::boot() }
        include!(env!("AIOS_FB_STATE_PATH"));
    }
}

// The runner extracts the kernel's arm_shell verbatim. Only the I/O endpoints
// here are stand-ins. Record every call, including duplicate console starts.
mod shell_wiring {
    mod i8042 { pub fn arm_shell() { crate::record("kbd"); } }
    pub mod fb {
        use crate::Slot;
        const COLS: usize = 80;
        const ROWS: usize = 24;
        #[derive(Default)]
        struct Terminal;
        impl Terminal {
            fn reset(&mut self) {}
            fn set_colors(&mut self, _: u8, _: u8) {}
            fn write_str(&mut self, _: &str) {}
        }
        #[derive(Default)]
        struct Edit;
        impl Edit { fn clear(&mut self) {} }
        #[derive(Default)]
        struct Cons {
            term: Terminal,
            edit: Edit,
            off: Option<Vec<u32>>,
            vp: Option<Viewport>,
            on: bool,
            bordered: bool,
        }
        static CONS: Slot<Option<Cons>> = Slot(std::cell::UnsafeCell::new(None));
        fn cons() -> &'static mut Cons { unsafe { (*CONS.0.get()).as_mut().unwrap() } }
        pub fn reset() { unsafe { *CONS.0.get() = Some(Cons::default()); } }
        pub fn active() -> bool { cons().on }
        pub fn cleared() -> bool { let c = cons(); !c.on && c.vp.is_none() && !c.bordered }
        pub fn buffer() -> Option<Vec<u32>> { cons().off.clone() }
        pub fn seed_buffer() {
            let c = cons();
            c.off = Some(vec![9]); c.on = true; c.bordered = true;
            c.vp = Some(Viewport { scale: 2, offset_x: 0, offset_y: 0 });
        }
        struct GridMargins { x: usize, y: usize }
        #[derive(Clone, Copy)]
        struct Viewport { scale: usize, offset_x: usize, offset_y: usize }
        impl Viewport {
            fn compute(_: usize, _: usize, _: usize, _: usize, _: usize,
                       _: GridMargins, _: usize) -> Result<Self, &'static str> {
                if crate::machine(|m| m.no_layout) { return Err("layout"); }
                Ok(Self { scale: 2, offset_x: 0, offset_y: 0 })
            }
            fn required_buffer_words(&self) -> Result<usize, ()> {
                crate::machine(|m| {
                    if m.fb_bad_words { Err(()) }
                    else if m.fb_allocation_overflow { Ok(usize::MAX) }
                    else { Ok(16) }
                })
            }
        }
        struct Damage;
        impl Damage { fn full(_: usize, _: usize) -> Self { Self } }
        fn present(c: &mut Cons, _: Damage) {
            assert!(c.on && c.vp.is_some());
            assert!(c.off.as_ref().is_some_and(|buf| buf.len() == 16));
            crate::record("framebuffer");
        }
        // The production allocation and startup bodies, not a copied fallback rule.
        include!(env!("AIOS_FB_BEGIN_PATH"));
    }
    mod mirror { pub fn arm() { crate::record("mirror"); } }
    include!(env!("AIOS_ARM_PATH"));
}

// The display gate uses the same input module as the startup fixture.
// The runner extracts the shell's display gate and its post-selftest reconcile
// verbatim. The paint closure records its call; the session and wm answers are
// the real extracted/fake ones above. The extracted functions keep the kernel's
// private visibility, so the two entry points below are the public face.
mod display_gate {
    fn paint() {
        crate::record("paint");
    }
    include!(env!("AIOS_DIAG_PATH"));

    /// Run the real gate for `name`; true when the paint ran.
    pub fn draws(name: &str) -> bool {
        let before = crate::log().len();
        gated_display_command(name, paint);
        crate::log()[before..].contains(&"paint")
    }

    /// Run the real post-selftest reconcile with the pre-selftest snapshot.
    pub fn reconcile(installed_before: bool) {
        reconcile_display_after_selftest(installed_before);
    }
}

#[test]
fn kernel_shell_route_follows_display_ownership() {
    fn check(expected: &[&str]) {
        let before = log().len();
        shell_wiring::arm_shell();
        assert_eq!(&log()[before..], expected);
    }
    let no_fallback = &["kbd", "mirror"];
    let fallback = &["kbd", "framebuffer", "mirror"];

    // A foreign owner can predate even the layout and heap checks.
    for fault in 0..3 {
        reset();
        machine(|m| {
            m.owner = Owner::Foreign;
            m.compositor_live = true;
            m.no_layout = fault == 1;
            m.low_heap = fault == 2;
        });
        assert!(!desktop::boot());
        assert!(wm::compositor_live());
        check(no_fallback);
    }
    // Refuse each ordinary window, the assistant and compositor disposal.
    for fault in 1..=5 {
        reset();
        machine(|m| match fault {
            1..=3 => m.fail_window = fault,
            4 => m.refuse_once = Some(4),
            _ => m.fail_dispose = true,
        });
        assert!(!desktop::boot());
        desktop::check_failed(true);
        assert!(wm::compositor_live());
        check(no_fallback);
        assert!(!desktop::boot());
        check(no_fallback);
    }

    // Clean rollback permits a fallback. The successful retry must not add one.
    reset();
    machine(|m| m.fail_create = 2);
    assert!(!desktop::boot());
    desktop::check_failed(false);
    assert!(!wm::compositor_live());
    check(fallback);
    machine(|m| { m.fail_create = 0; m.transfer_on = 1; });
    assert!(desktop::boot());
    assert!(desktop::running());
    check(no_fallback);
}

fn reset() {
    machine(|m| *m = Machine::default());
    desktop::reset();
    assistant_window::reset();
    shell_wiring::fb::reset();
}
fn log() -> Vec<&'static str> { machine(|m| m.log.clone()) }

#[test]
fn pre_ownership_refusals_leave_no_trace() {
    for fault in 0..4 {
        reset();
        machine(|m| match fault {
            0 => m.no_gop = true,
            1 => m.no_layout = true,
            2 => m.low_heap = true,
            _ => m.fail_init = true,
        });
        assert!(!desktop::boot(), "pre-ownership fault {fault} unexpectedly booted");
        desktop::check_failed(false);
        assert!(!wm::compositor_live());
        assert!(machine(|m| m.live.is_empty()));
        assert!(!assistant_window::retained());
        let events = log();
        if fault == 3 {
            assert_eq!(events, ["init"], "init refusal is the only owned call");
        } else {
            assert!(events.is_empty(), "fault {fault} mutated or released state: {events:?}");
        }
    }
}

#[test]
fn post_install_construction_refusals_release_and_allow_retry() {
    // Fault 0 removes the screen after a new compositor. Faults 1..=3 refuse
    // the bar, terminal and info window respectively.
    for fault in 0..=3 {
        reset();
        machine(|m| {
            if fault == 0 { m.no_screen = true; } else { m.fail_create = fault; }
        });
        assert!(!desktop::boot(), "construction fault {fault} unexpectedly booted");
        desktop::check_failed(false);
        assert_eq!(machine(|m| m.creations), if fault == 0 { 0 } else { fault });
        assert!(!wm::compositor_live(), "fault {fault} retained the compositor");
        assert!(machine(|m| m.live.is_empty()), "fault {fault} retained a window");
        assert!(!assistant_window::retained());
        let events = log();
        assert_eq!(events.iter().filter(|event| **event == "dispose").count(), 1);
        assert!(!events.contains(&"ready"));
        assert!(!events.contains(&"transport"));

        machine(|m| {
            m.no_screen = false;
            m.fail_create = 0;
            m.transfer_on = 1;
        });
        assert!(desktop::boot(), "clean rollback after fault {fault} blocked retry");
        assert!(desktop::running());
        assert!(log().contains(&"ready"));
        assert!(log().contains(&"transport"));
    }
}

#[test]
fn first_present_retry_and_exhaustion_commit_or_roll_back() {
    reset();
    machine(|m| { m.transfer_on = 3; });
    assert!(desktop::boot(), "the last allowed first-present try must commit");
    assert!(desktop::running());
    assert_eq!(machine(|m| m.presents), 3);
    let events = log();
    assert_eq!(events.iter().filter(|event| **event == "ready").count(), 1);
    assert_eq!(events.iter().filter(|event| **event == "transport").count(), 1);
    let ready = events.iter().position(|event| *event == "ready").unwrap();
    let transport = events.iter().position(|event| *event == "transport").unwrap();
    assert!(ready < transport, "READY must precede bridge start: {events:?}");

    reset();
    assert!(!desktop::boot(), "three zero transfers must refuse the boot");
    desktop::check_failed(false);
    assert_eq!(machine(|m| m.presents), 3);
    assert!(!wm::compositor_live());
    assert!(machine(|m| m.live.is_empty()));
    assert!(!assistant_window::retained());
    let events = log();
    assert_eq!(events.iter().filter(|event| **event == "dispose").count(), 1);
    assert!(!events.contains(&"ready"));
    assert!(!events.contains(&"transport"));

    machine(|m| { m.presents = 0; m.transfer_on = 1; });
    assert!(desktop::boot(), "exhaustion with clean rollback must allow retry");
    assert!(desktop::running());
    assert!(log().contains(&"ready"));
    assert!(log().contains(&"transport"));
}

#[test]
fn assistant_and_bridge_start_refusals_do_not_block_desktop() {
    // The fourth creation is the assistant. Its refusal is non-fatal, and the
    // real start_transport has no state through which to start a bridge.
    reset();
    machine(|m| { m.fail_create = 4; m.transfer_on = 1; });
    assert!(desktop::boot());
    assert!(desktop::running());
    assert_eq!(machine(|m| m.creations), 4);
    assert_eq!(machine(|m| m.live.len()), 3);
    assert!(!assistant_window::retained());
    assert!(log().contains(&"ready"));
    assert!(!log().contains(&"transport"));
    assert!(!log().contains(&"transport_refused"));

    // With an assistant present, a refused bridge start is likewise not a
    // framebuffer/session failure: READY stays committed and the window lives.
    reset();
    machine(|m| { m.fail_transport = true; m.transfer_on = 1; });
    assert!(desktop::boot());
    assert!(desktop::running());
    assert!(assistant_window::retained());
    assert!(log().contains(&"ready"));
    assert!(log().contains(&"transport_refused"));
    assert!(!log().contains(&"transport"));
}

/// Blocker 1: the real battery must return what it created, so that a boot
/// which still refuses every existing compositor can reach the first frame.
/// On `1c3aed67` `run()` has no release epilogue, so the compositor it installed
/// is still there and `boot()` returns false.
#[test]
fn battery_releases_its_own_compositor_before_first_frame() {
    // No owner at the start: init_from_graphics() really installs a compositor
    // (Startup::New), as it does on the default self-test-then-desktop path.
    reset();
    machine(|m| { m.transfer_on = 1; });
    guest_test::run();
    for name in CHECK_NAMES {
        assert_eq!(verdict(name), Some("PASS"), "check {name} must pass on a usable framebuffer");
    }
    assert_eq!(verdict_count("FAIL"), 0, "no battery check may fail");
    // The intended base failure: the composed desktop never reaches a frame.
    assert!(desktop::boot(), "battery -> first desktop must reach the first frame");
    assert!(desktop::running());
    assert_eq!(log().iter().filter(|e| **e == "present").count(), 1);
    assert!(log().contains(&"ready"));
    assert!(log().contains(&"transport"));

    // A failed stage is still released: the fix's single epilogue runs even
    // when a body reports a refusal, so the first frame is not blocked. The
    // three named verdicts are checked; the total is not.
    for (stage, failed_name) in CHECK_NAMES.iter().enumerate() {
        reset();
        machine(|m| { m.fail_check = stage as u32 + 1; m.transfer_on = 1; });
        guest_test::run();
        for name in CHECK_NAMES {
            let expected = if name == *failed_name { Some("FAIL") } else { Some("PASS") };
            assert_eq!(verdict(name), expected, "verdict for {name} at stage {}", stage + 1);
        }
        assert_eq!(verdict_count("FAIL"), 1, "exactly one named check fails");
        assert!(desktop::boot(), "a failed battery stage must not block the first desktop");
        assert!(desktop::running());
        assert!(log().contains(&"ready"));
    }
}

/// Blocker 2: after a refused assistant destroy, rollback must not dispose the
/// compositor under the retained window. On `1c3aed67` it still calls
/// `wm::dispose_owned()`, which invalidates the retained id.
#[test]
fn rollback_keeps_compositor_after_refused_assistant_destroy() {
    reset();
    // First boot creates bar=1, term=2, info=3 and assistant=4; refuse exactly
    // the assistant's destroy once, so the first frame never transfers.
    machine(|m| { m.refuse_once = Some(4); });
    assert!(!desktop::boot());
    desktop::check_failed(true);
    let retained = assistant_window::retained_id().expect("a refused destroy keeps the assistant state");
    assert_eq!(retained, WinId(4));
    // Intended base failure: disposal left the retained id dead.
    assert!(wm::is_live(retained), "compositor disposal must not invalidate a retained assistant id");
    assert!(wm::compositor_live(), "the compositor must survive a refused assistant destroy");
    assert!(!log().contains(&"dispose"), "no disposal under a retained assistant window");
    let before = log();
    assert!(!desktop::boot(), "no retry after incomplete cleanup");
    assert_eq!(log(), before, "the refused assistant destroy leaves no retry");
}

/// A compositor owned by someone else is never used, changed or freed by the
/// battery. On `1c3aed67` `run()` ignores ownership and runs all three bodies
/// against it, so this test is red there too; the fix's ownership check skips
/// them. Only non-effects are asserted: the skip text is never pinned.
#[test]
fn foreign_compositor_is_never_touched_by_the_battery() {
    reset();
    machine(|m| { m.owner = Owner::Foreign; m.compositor_live = true; });
    let creations_before = machine(|m| m.creations);
    guest_test::run();
    assert_eq!(machine(|m| m.body_count), 0,
        "a foreign compositor must not be used by any battery check body");
    assert_eq!(machine(|m| m.creations), creations_before,
        "the battery must create nothing on a foreign compositor");
    assert!(machine(|m| m.destroyed.is_empty()), "nothing of the owner's is destroyed");
    assert!(!log().contains(&"dispose"), "a foreign compositor is never disposed");
    assert_eq!(machine(|m| m.presents), 0, "the battery does not draw on a foreign compositor");
    assert!(wm::compositor_live(), "a foreign compositor stays live");
    assert_eq!(machine(|m| m.owner), Owner::Foreign, "the battery does not change ownership");
}

/// The cases that already pass on `1c3aed67`: forward guards that must stay
/// green after the fix (no over-adoption, no over-disposal, honest retry).
#[test]
fn first_frame_ownership_and_rollback_faults() {
    // A foreign compositor is refused by boot before anything is mutated.
    reset();
    machine(|m| { m.owner = Owner::Foreign; m.compositor_live = true; });
    assert!(!desktop::boot());
    assert_eq!(log(), ["init"], "an adopted compositor is refused before any mutation");
    assert!(wm::compositor_live());
    assert!(!log().contains(&"dispose"));
    assert!(!log().contains(&"theme"));

    // A clean rollback releases only this attempt's resources and a later
    // retry still succeeds, including the idempotent second boot.
    reset();
    machine(|m| { m.fail_create = 1; m.transfer_on = 1; });
    assert!(!desktop::boot());
    desktop::check_failed(false);
    assert!(!wm::compositor_live(), "a clean rollback disposes the attempt-owned compositor");
    assert!(machine(|m| m.live.is_empty()), "a clean rollback leaves no live window id");
    assert!(!assistant_window::retained());
    machine(|m| { m.fail_create = 0; m.presents = 0; m.transfer_on = 1; });
    assert!(desktop::boot(), "a clean rollback must allow a retry");
    assert!(desktop::running());
    assert!(log().contains(&"ready"));
    assert!(log().contains(&"transport"));
    let committed = log();
    assert!(desktop::boot());
    assert_eq!(log(), committed, "a committed desktop is idempotent");

    // Every other destroy/compositor refusal is reported as incomplete and is
    // non-retryable. Guards both revisions.
    for fault in 1..=3 {
        reset();
        machine(|m| { m.fail_window = fault; });
        assert!(!desktop::boot());
        desktop::check_failed(true);
        let before = log();
        assert!(!desktop::boot(), "no retry after window refusal {fault}");
        assert_eq!(log(), before);
    }
    reset();
    machine(|m| { m.fail_dispose = true; });
    assert!(!desktop::boot());
    desktop::check_failed(true);

    // Battery-time guard for the real `release`: with the battery's assistant
    // destroy refused, nothing may be freed under the surviving window. Body
    // creation order is smoke=1, assistant=2, bridge=3, so id 2 is the one the
    // real release tries to dispose. The old `run()` has no epilogue and keeps
    // the id live; the fixed one's `dispose_window` refusal returns before
    // `dispose_owned`, so the id is still live there too. A release that freed
    // the compositor under a refused window would fail this.
    reset();
    machine(|m| { m.refuse_once = Some(2); });
    guest_test::run();
    if let Some(id) = assistant_window::retained_id() {
        assert!(wm::is_live(id),
            "a refused assistant destroy must leave its window live, not disposed under it");
    }
    assert!(
        wm::compositor_live(),
        "a refused assistant destroy must keep the compositor"
    );
    assert!(
        log().contains(&"transport_stop"),
        "a refused release must still stop the transport"
    );
}

/// The fallback console never paints over a compositor this session did not
/// install. A foreign owner is one an earlier boot stage left behind — the
/// self-test battery whose release refused — and the boot path's first record
/// must already say the screen is taken, even for a refusal below ownership.
#[test]
fn a_foreign_compositor_keeps_the_fallback_on_serial() {
    // Refused at the ownership phase, the case the boot log names.
    reset();
    machine(|m| {
        m.owner = Owner::Foreign;
        m.compositor_live = true;
    });
    assert!(!desktop::boot());
    assert_eq!(
        log(),
        ["init"],
        "an adopted compositor is refused before any mutation"
    );
    assert!(
        !desktop::fb_takeover_allowed(),
        "a foreign owner takes the screen"
    );

    // Refused below ownership too: a screen too small for the layout, or a
    // heap that cannot hold the desktop, must not start the framebuffer
    // console over a compositor that is still live.
    for fault in 1..=2 {
        reset();
        machine(|m| {
            m.owner = Owner::Foreign;
            m.compositor_live = true;
            if fault == 1 {
                m.no_layout = true;
            } else {
                m.low_heap = true;
            }
        });
        assert!(!desktop::boot());
        assert!(
            !desktop::fb_takeover_allowed(),
            "pre-ownership fault {fault} over a live foreign compositor must stay serial"
        );
    }

    // Nothing of the owner's was touched, and the fallback would start no
    // console: the framebuffer console's only observable effect here is its
    // `begin`, which never happens.
    assert!(!log().contains(&"dispose"));
    assert_eq!(
        input::fallback_label(desktop::running(), desktop::fb_takeover_allowed()),
        "serial"
    );
    assert!(
        !log().contains(&"fb_begin"),
        "no framebuffer write on a foreign owner's screen"
    );
}

/// Every rollback that could not return what it took keeps the fallback on
/// serial: the retained compositor, window or assistant still owns pixels, so
/// the framebuffer console must not start over them.
#[test]
fn an_incomplete_rollback_keeps_the_fallback_on_serial() {
    // The assistant destroy refused: the assistant window and the compositor
    // that hosts it both survive.
    reset();
    machine(|m| {
        m.refuse_once = Some(4);
    });
    assert!(!desktop::boot());
    desktop::check_failed(true);
    assert!(
        !desktop::fb_takeover_allowed(),
        "a surviving assistant keeps the screen"
    );
    assert!(wm::compositor_live());
    assert_eq!(
        input::fallback_label(desktop::running(), desktop::fb_takeover_allowed()),
        "serial"
    );
    assert!(
        !log().contains(&"fb_begin"),
        "no framebuffer write over a retained window"
    );

    // A window destroy refused: the survivor's surface is still inside the
    // compositor, so the compositor stays too.
    for fault in 1..=3 {
        reset();
        machine(|m| {
            m.fail_window = fault;
        });
        assert!(!desktop::boot());
        desktop::check_failed(true);
        assert!(
            !desktop::fb_takeover_allowed(),
            "a surviving window (fault {fault}) keeps the screen"
        );
        assert!(wm::compositor_live());
    }

    // The compositor disposal itself refused.
    reset();
    machine(|m| {
        m.fail_dispose = true;
    });
    assert!(!desktop::boot());
    desktop::check_failed(true);
    assert!(
        !desktop::fb_takeover_allowed(),
        "a refused disposal keeps the screen"
    );
    assert!(wm::compositor_live());
    assert_eq!(
        input::fallback_label(desktop::running(), desktop::fb_takeover_allowed()),
        "serial"
    );
    assert!(
        !log().contains(&"fb_begin"),
        "no framebuffer write over a retained compositor"
    );
}

/// A clean release hands the screen back, so the framebuffer console may take
/// it: the pre-ownership refusals with no owner ever installed (a refused
/// install excepted — it cannot prove nobody owns the screen), a construction
/// refusal rolled back completely, and an exhausted first present.
#[test]
fn a_clean_release_allows_the_framebuffer_fallback() {
    // Pre-ownership refusals, one fault per iteration.
    for fault in 0..4 {
        reset();
        machine(|m| match fault {
            0 => m.no_gop = true,
            1 => m.no_layout = true,
            2 => m.low_heap = true,
            _ => m.fail_init = true,
        });
        assert!(
            !desktop::boot(),
            "pre-ownership fault {fault} unexpectedly booted"
        );
        desktop::check_failed(false);
        // A refused install is the exception: it cannot prove that nobody owns
        // the screen — the same refusal covers "a compositor for another
        // screen is installed" — so it stays serial, exactly as its diagnostic
        // says. The other three had no owner and hand the screen over.
        if fault == 3 {
            assert!(
                !desktop::fb_takeover_allowed(),
                "a refused install leaves ownership unanswerable: serial only"
            );
            assert_eq!(
                input::fallback_label(desktop::running(), desktop::fb_takeover_allowed()),
                "serial"
            );
        } else {
            assert!(
                desktop::fb_takeover_allowed(),
                "no owner ever existed: fault {fault} may hand the screen to the console"
            );
            assert_eq!(
                input::fallback_label(desktop::running(), desktop::fb_takeover_allowed()),
                "fb"
            );
        }
        assert!(
            log().iter().filter(|e| **e == "fb_begin").count() <= 1,
            "the fallback starts the console at most once per fault"
        );
    }

    // A construction refusal rolled back completely, then a retry that commits:
    // the frame is a desktop window, not the fallback console.
    reset();
    machine(|m| {
        m.fail_create = 2;
    });
    assert!(!desktop::boot());
    desktop::check_failed(false);
    assert!(
        !wm::compositor_live(),
        "the clean rollback disposed the attempt's compositor"
    );
    assert!(
        desktop::fb_takeover_allowed(),
        "a clean rollback hands the screen back"
    );
    assert_eq!(
        input::fallback_label(false, desktop::fb_takeover_allowed()),
        "fb"
    );
    machine(|m| {
        m.fail_create = 0;
        m.transfer_on = 1;
    });
    assert!(desktop::boot());
    assert!(desktop::running());
    // The console writes are counted across this boundary rather than assumed
    // empty: the fallback already started the console once above, and a
    // running session must add none of its own.
    let writes_before = log().iter().filter(|e| **e == "fb_begin").count();
    assert_eq!(
        input::fallback_label(desktop::running(), desktop::fb_takeover_allowed()),
        "desktop",
        "a running session never starts the fallback console"
    );
    assert_eq!(
        log().iter().filter(|e| **e == "fb_begin").count(),
        writes_before,
        "the desktop owns the console, not the fallback"
    );
}

/// The real gate refuses every live owner — a foreign compositor the boot never
/// reached, a compositor an incomplete rollback retained, and a committed
/// desktop whose record still says the screen is free — and opens only when
/// nobody owns the screen.
#[test]
fn the_display_gate_refuses_every_owner_and_allows_a_free_screen() {
    // A foreign compositor, even at a refusal below the ownership phase.
    for fault in 0..3 {
        reset();
        machine(|m| {
            m.owner = Owner::Foreign;
            m.compositor_live = true;
            if fault == 1 {
                m.no_layout = true;
            } else if fault == 2 {
                m.low_heap = true;
            }
        });
        assert!(!desktop::boot());
        assert!(
            !display_gate::draws("diag"),
            "a foreign compositor keeps the gate shut"
        );
        assert!(!display_gate::draws("demo"));
    }

    // Every incomplete-rollback refusal leaves a live compositor installed.
    reset();
    machine(|m| {
        m.refuse_once = Some(4);
    });
    assert!(!desktop::boot());
    desktop::check_failed(true);
    assert!(
        !display_gate::draws("diag"),
        "a retained assistant keeps the gate shut"
    );
    for fault in 1..=3 {
        reset();
        machine(|m| {
            m.fail_window = fault;
        });
        assert!(!desktop::boot());
        assert!(
            !display_gate::draws("diag"),
            "a surviving window keeps the gate shut"
        );
    }
    reset();
    machine(|m| {
        m.fail_dispose = true;
    });
    assert!(!desktop::boot());
    assert!(
        !display_gate::draws("diag"),
        "a refused disposal keeps the gate shut"
    );

    // A committed desktop: the boot record is still true, the screen is not
    // free — this is the live-owner case a boot-time record alone misses.
    reset();
    machine(|m| {
        m.transfer_on = 1;
    });
    assert!(desktop::boot());
    assert!(desktop::running());
    assert!(
        desktop::fb_takeover_allowed(),
        "a committed boot keeps its record"
    );
    assert!(
        !display_gate::draws("diag"),
        "a running desktop owns the screen"
    );

    // Nobody owns the screen: a clean refusal on an unowned machine.
    reset();
    machine(|m| {
        m.fail_create = 2;
    });
    assert!(!desktop::boot());
    desktop::check_failed(false);
    assert!(!wm::compositor_live());
    assert!(display_gate::draws("diag"), "a free screen opens the gate");
    assert!(display_gate::draws("demo"));
}

/// The battery's refused release leaves a compositor installed: the reconcile
/// stops the console the earlier fallback started, and the gate stays shut for
/// as long as that compositor lives. A clean release changes nothing.
#[test]
fn a_refused_battery_release_stops_the_console_and_keeps_the_gate_shut() {
    reset();
    machine(|m| {
        m.refuse_once = Some(2);
        m.transfer_on = 1;
    });
    guest_test::run();
    assert!(
        wm::compositor_live(),
        "the refused release left the compositor installed"
    );
    // The gate is already shut on current ownership, without any record help.
    assert!(
        !display_gate::draws("diag"),
        "an installed compositor shuts the gate"
    );
    display_gate::reconcile(false);
    assert!(
        log().contains(&"fb_stop"),
        "the console stopped painting over it"
    );
    assert!(
        !log().contains(&"paint"),
        "nothing drew after the console stopped"
    );

    // A clean release: the console stays as it was and the gate answers the
    // screen's own state.
    reset();
    machine(|m| {
        m.transfer_on = 1;
    });
    guest_test::run();
    assert!(
        !wm::compositor_live(),
        "a clean release disposed the compositor"
    );
    display_gate::reconcile(false);
    assert!(
        !log().contains(&"fb_stop"),
        "a clean release leaves the console alone"
    );
    assert!(display_gate::draws("diag"), "a free screen opens the gate");

    // A committed desktop: the battery it runs skips its bodies on the
    // compositor that is already installed and releases nothing of it, so the
    // reconcile must not report the battery for a compositor that was there
    // before it started.
    reset();
    machine(|m| {
        m.transfer_on = 1;
    });
    assert!(desktop::boot());
    assert!(desktop::running());
    assert!(wm::compositor_live(), "the desktop owns the compositor");
    guest_test::run();
    assert!(
        wm::compositor_live(),
        "the battery released nothing of the desktop's compositor"
    );
    let before = log().len();
    display_gate::reconcile(true);
    assert_eq!(
        log()[before..].iter().filter(|e| **e == "fb_stop").count(),
        0,
        "a compositor installed before the battery ran is not the battery's to report"
    );
    assert!(
        !log().contains(&"paint"),
        "a running desktop still owns the screen: nothing painted"
    );
}


mod memory { pub struct MemoryDb; }
mod arch {
    pub fn serial_write(text: &str) {
        crate::machine(|m| m.serial_tx.extend_from_slice(text.as_bytes()));
    }
    pub fn serial_write_byte(byte: u8) { crate::machine(|m| m.serial_tx.push(byte)); }
    pub fn serial_read_byte() -> Option<u8> {
        crate::machine(|m| m.serial_rx.pop_front().expect("serial script exhausted"))
    }
}
mod shell {
    use crate::{arch, boot_drop, memory::MemoryDb};
    include!(env!("AIOS_SHELL_LINE_PATH"));
    include!(env!("AIOS_SHELL_RUN_PATH"));
}
mod launch {
    use crate::{desktop, graphics, shell};
    include!(env!("AIOS_LAUNCH_PATH"));
}
#[derive(Debug)]
struct ShellReached(Vec<u8>);
fn shell_reached(_: &memory::MemoryDb, line: &[u8]) -> ! { std::panic::panic_any(ShellReached(line.to_vec())) }

// Stop only after the real shell prefix and reader deliver a full serial line.
// Exhausting the input script panics separately, so a broken serial handoff fails
// promptly in the host fixture rather than spinning forever.
fn reach_serial_shell() {
    machine(|m| {
        m.serial_rx = [None, Some(b'h'), Some(b'e'), Some(b'l'), Some(b'p'), Some(b'\n')]
            .into_iter().collect();
        m.serial_tx.clear();
        m.accepted = 0;
        m.serial_idle = 0;
    });
    let result: Result<(), _> = std::panic::catch_unwind(|| launch::launch(&memory::MemoryDb));
    let error = result.expect_err("the production launch tail must enter the shell");
    let reached = match error.downcast::<ShellReached>() {
        Ok(reached) => reached,
        Err(other) => std::panic::resume_unwind(other),
    };
    assert_eq!(reached.0, b"help");
    machine(|m| {
        assert!(m.serial_rx.is_empty());
        assert_eq!(m.serial_tx, b"aios> help\n\r\n");
        assert_eq!(m.accepted, 5);
        assert_eq!(m.serial_idle, 1);
    });
    let events = log();
    let kbd = events.iter().rposition(|e| *e == "kbd").unwrap();
    let mirror = events.iter().rposition(|e| *e == "mirror").unwrap();
    let prompt = events.iter().rposition(|e| *e == "prompt").unwrap();
    assert!(kbd < mirror && mirror < prompt);
}

#[test]
fn launch_refusals_reach_the_real_serial_line_reader() {
    for fault in 0..10 {
        reset();
        machine(|m| match fault {
            0 => m.no_gop = true,
            1 => m.no_layout = true,
            2 => m.low_heap = true,
            3 => m.fail_init = true,
            4 => { m.owner = Owner::Foreign; m.compositor_live = true; }
            5 => m.no_screen = true,
            6..=8 => m.fail_create = fault - 5,
            _ => {} // Every first-present attempt transfers zero pixels.
        });
        reach_serial_shell();
        desktop::check_failed(false);
        assert!(!desktop::running());
        assert_eq!(wm::compositor_live(), fault == 4);
        assert_eq!(machine(|m| m.live.len()), 0);
        assert!(!assistant_window::retained());
        let messages = machine(|m| m.messages.clone());
        assert_eq!(messages.iter().filter(|s| s.as_str() ==
            "[DESKTOP] no desktop session this boot; serial console only").count(),
            if fault == 0 { 0 } else { 1 });
        if fault == 9 {
            assert_eq!(machine(|m| m.presents), desktop::FIRST_PRESENT_ATTEMPTS);
            assert!(messages.iter().any(|s| s.contains("first frame was not presented")));
        }
        // Failed install and existing ownership cannot start a framebuffer console.
        if fault == 3 || fault == 4 { assert!(!log().contains(&"framebuffer")); }
        assert!(!log().contains(&"transport"));
    }
}

#[test]
fn incomplete_launch_rollback_keeps_serial_input_and_the_owner() {
    for fault in 1..=5 {
        reset();
        machine(|m| match fault {
            1..=3 => m.fail_window = fault,
            4 => m.refuse_once = Some(4),
            _ => m.fail_dispose = true,
        });
        reach_serial_shell();
        desktop::check_failed(true);
        assert!(wm::compositor_live());
        assert!(!log().contains(&"framebuffer"));
        let attempts = machine(|m| (m.creations, m.presents));
        // A second launch remains serial; it must not discard a retained owner
        // or retry a latched incomplete transaction.
        reach_serial_shell();
        assert_eq!(machine(|m| (m.creations, m.presents)), attempts);
        desktop::check_failed(true);
        assert!(wm::compositor_live());
        assert!(!log().contains(&"framebuffer"));
    }
}

#[test]
fn transport_start_refusal_preserves_desktop_and_serial_input() {
    for missing_assistant in [false, true] {
        reset();
        machine(|m| {
            m.transfer_on = 1;
            m.fail_transport = true;
            if missing_assistant { m.fail_create = 4; }
        });
        reach_serial_shell();
        assert!(desktop::running());
        assert!(wm::compositor_live());
        assert_eq!(machine(|m| m.live.len()), if missing_assistant { 3 } else { 4 });
        assert_eq!(log().iter().filter(|e| **e == "ready").count(), 1);
        assert_eq!(log().contains(&"transport_refused"), !missing_assistant);
        assert_eq!(assistant_window::retained(), !missing_assistant);
        assert!(!log().contains(&"framebuffer"));
        let attempts = machine(|m| (m.creations, m.presents));
        reach_serial_shell();
        assert_eq!(machine(|m| (m.creations, m.presents)), attempts);
        assert_eq!(log().iter().filter(|e| **e == "ready").count(), 1);
    }
}

#[test]
fn display_gate_refusal_leaves_the_serial_reader_usable() {
    reset();
    machine(|m| { m.owner = Owner::Foreign; m.compositor_live = true; });
    reach_serial_shell();
    let before = log().len();
    for command in ["diag", "demo"] {
        assert!(!display_gate::draws(command));
        assert!(machine(|m| m.messages.iter().any(|s| s == &format!(
            "{command}: another owner holds the screen; serial console only"))));
    }
    assert!(!log()[before..].contains(&"paint"));
    reach_serial_shell();
    assert!(wm::compositor_live());
    assert!(!log().contains(&"framebuffer"));
}

#[test]
fn framebuffer_startup_refusals_keep_shell_arming_and_serial_input() {
    for fault in 0..5 {
        reset();
        shell_wiring::fb::seed_buffer();
        machine(|m| {
            // Force desktop refusal before allocation, but allow fallback startup.
            m.low_heap = true;
            m.no_gop = fault == 0;
            m.no_layout = fault == 1;
            m.fb_bad_words = fault == 2;
            m.fb_allocation_overflow = fault == 3;
        });
        reach_serial_shell();
        assert!(!wm::compositor_live());
        assert!(!desktop::running());
        if fault < 4 {
            assert!(shell_wiring::fb::cleared());
            assert_eq!(shell_wiring::fb::buffer(), Some(vec![9]));
            assert!(!log().contains(&"framebuffer"));
        } else {
            assert!(shell_wiring::fb::active());
            assert_eq!(shell_wiring::fb::buffer(), Some(vec![0; 16]));
            assert_eq!(log().iter().filter(|e| **e == "framebuffer").count(), 1);
        }
        if fault == 3 {
            assert!(machine(|m| m.messages.iter().any(|s| s ==
                "[KBD] fb buffer allocation refused; serial console only")));
        }
    }
}

/// The assistant window's open path is the real extracted one, so its own
/// refusals are covered: a client too small for a usable panel leaves no
/// window and no state, and the desktop still commits without it.
#[test]
fn the_assistant_window_refuses_a_client_too_small_for_a_panel() {
    reset();
    machine(|m| {
        m.assistant_client_small = true;
        m.transfer_on = 1;
    });
    assert!(
        desktop::boot(),
        "a refused assistant is not a refused desktop"
    );
    assert!(desktop::running());
    assert!(
        !assistant_window::retained(),
        "a client too small for the panel leaves no assistant state"
    );
    assert_eq!(
        machine(|m| m.creations),
        3,
        "no assistant window was created for a client that cannot hold one"
    );
    assert!(
        !machine(|m| m.live.contains(&4)),
        "the assistant took no window id the compositor owns"
    );
    assert!(log().contains(&"ready"));
    assert!(!log().contains(&"transport"), "no window, no bridge start");
}

/// A heap that holds the desktop but not the assistant's panel keeps the
/// desktop and drops the fourth window, rather than starting one it cannot
/// finish.
#[test]
fn the_assistant_window_refuses_when_the_heap_cannot_hold_the_panel() {
    reset();
    // Free bytes sit above the desktop's own admission and below the panel's
    // need, so the desktop commits and the assistant declines.
    machine(|m| {
        m.heap_used = (8 << 20) - 340_000;
        m.transfer_on = 1;
    });
    assert!(
        desktop::boot(),
        "the desktop's own budget admits this machine"
    );
    assert!(desktop::running());
    assert!(
        !assistant_window::retained(),
        "a heap that cannot hold the panel leaves no assistant state"
    );
    assert_eq!(
        machine(|m| m.creations),
        3,
        "no assistant window was created"
    );
    assert!(log().contains(&"ready"));
}

/// The open records whether the window is this call's to roll back: the first
/// open creates and claims it; a second open adopts the live window and claims
/// nothing.
#[test]
fn the_assistant_window_records_whether_it_created_the_window() {
    reset();
    machine(|m| {
        m.transfer_on = 1;
    });
    assert!(desktop::boot());
    assert!(assistant_window::retained());
    let created = assistant_window::retained_id().expect("the boot's assistant");
    assert!(
        assistant_window::created_by_last_open(),
        "the boot's own open created the window"
    );
    let creations = machine(|m| m.creations);
    // A second open adopts the window that already exists.
    let adopted = assistant_window::open_deferred(wm::Rect::new(700, 40, 300, 700))
        .expect("a preexisting window is returned");
    assert_eq!(adopted, created, "the same window is adopted, not rebuilt");
    assert!(
        !assistant_window::created_by_last_open(),
        "an adopted window is not this call's to roll back"
    );
    assert_eq!(
        machine(|m| m.creations),
        creations,
        "adopting created no window"
    );
}

/// A screen with no room for the assistant at all keeps the three windows and
/// still reaches the first frame.
#[test]
fn a_screen_with_no_room_for_the_assistant_keeps_three_windows() {
    reset();
    machine(|m| {
        m.no_assistant_room = true;
        m.transfer_on = 1;
    });
    assert!(desktop::boot());
    assert!(desktop::running());
    assert!(!assistant_window::retained(), "no room, no assistant");
    assert_eq!(
        machine(|m| m.creations),
        3,
        "exactly the three session windows"
    );
    assert!(log().contains(&"ready"));
}

/// Feed the real compositor's result to the real session boot loop. The
/// transfer callback reports one missing pixel on each requested short blit.
#[test]
fn short_first_blits_retry_before_ready_or_roll_back() {
    use aios_text_render::PixelFormat;
    for short in 0..=3u32 {
        reset();
        let screen = transfer_wm::ScreenInfo::new(1024, 768, PixelFormat::GOP_BGR);
        assert!(matches!(
            transfer_wm::init_with_ownership(screen, &transfer_wm::HEAP_PIXELS),
            Ok(transfer_wm::Startup::New)
        ));
        // Consume the initial damage. Only boot's explicit damage_all and the
        // compositor's own failed-transfer recovery can re-arm the callback.
        assert_eq!(transfer_wm::compose_and_present(|r, _, _| r.pixels), 1024 * 768);
        machine(|m| m.short_blits = Some(short));
        let started = desktop::boot();
        let events = log();
        transfer_wm::dispose_owned().expect("release the test compositor");
        let phases: Vec<_> = events.iter().copied().filter(|e| {
            matches!(*e, "short" | "complete" | "ready" | "transport" | "dispose")
        }).collect();
        let mut expected = vec!["short"; short as usize];
        if short < 3 {
            expected.extend(["complete", "ready", "transport"]);
            assert!(started && desktop::running());
            assert_eq!(machine(|m| m.presents), short + 1);
            assert!(wm::compositor_live() && assistant_window::retained());
        } else {
            expected.push("dispose");
            assert!(!started);
            desktop::check_failed(false);
            assert_eq!(machine(|m| m.presents), 3);
            assert!(!wm::compositor_live() && !assistant_window::retained());
            assert!(machine(|m| m.live.is_empty()));
        }
        assert_eq!(phases, expected, "short transfers: {short}, log: {events:?}");
    }
}

/// A synthetic positive result tests the session decision in isolation.
/// A short device blit goes through the real compositor in the test above.
#[test]
fn a_partial_first_frame_commits_without_a_second_try() {
    reset();
    machine(|m| {
        m.partial_on = 1;
    });
    assert!(desktop::boot(), "an injected nonzero result must commit the desktop");
    assert!(desktop::running());
    assert_eq!(machine(|m| m.presents), 1, "a nonzero transfer ends the retry loop");
    let events = log();
    assert_eq!(
        events.iter().filter(|event| **event == "ready").count(),
        1,
        "one committed frame"
    );
    assert!(
        events.contains(&"transport"),
        "the transport starts after the injected positive result"
    );
    assert!(
        !events.contains(&"dispose"),
        "a committed desktop rolls nothing back"
    );
    assert!(wm::compositor_live());
    assert_eq!(machine(|m| m.live.len()), 4, "the four windows survive");
    assert!(assistant_window::retained());
    assert_eq!(
        assistant_window::retained_id(),
        Some(WinId(4)),
        "the assistant window this attempt created is the one that stays"
    );
}
